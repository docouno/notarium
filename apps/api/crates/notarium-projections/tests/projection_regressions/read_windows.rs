use super::*;

#[tokio::test]
async fn listings_hydrate_both_deepest_supported_folder_levels() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .expect("open local SQLite");
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;

    let mut parent = None;
    let mut test_folders = Vec::new();
    for depth in 1..=256 {
        let (folder, _) = create_folder(&store, &owner, parent.take(), "d", false).await;
        if depth >= 255 {
            let card = create_note(
                &store,
                &owner,
                Some(folder.clone()),
                "card",
                DocClass::UserDoc,
                format!("# Card at depth {depth}\n"),
            )
            .await;
            store
                .get_note(
                    owner.clone(),
                    notarium_core::ports::GetNote {
                        note: card.note.clone(),
                        revision: Some(card.revision.clone()),
                        causal: CausalBasis::Await(AwaitWatermarks::default()),
                    },
                )
                .await
                .expect("canonical point read of the committed revision");
            test_folders.push((depth, folder.clone(), card.note));
        }
        parent = Some(folder);
    }
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .expect("start local projection");
    let head = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let settle = CallBudget {
        remaining: Duration::from_secs(90),
        ..budget()
    };
    runtime
        .engine()
        .wait_for_projected(&scope, head, &settle)
        .await
        .unwrap();

    let port = ProjectedNoteReadPort::new(runtime.engine());
    for (depth, folder, expected) in test_folders {
        let result = port
            .list_notes(
                owner.clone(),
                ReadRequest::Open {
                    query: NoteQuery {
                        tag: None,
                        folder: Some(folder),
                        recursive: false,
                        classes: BTreeSet::from([DocClass::UserDoc]),
                        lifecycle: LifecycleMask::Active,
                        filter: empty_filter(),
                        sort: SortSpec::default(),
                        limit: PageLimit::new(1).unwrap(),
                    },
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await;
        let page =
            result.unwrap_or_else(|err| panic!("list direct child at depth {depth}: {err:?}"));
        assert_eq!(page.children.items.len(), 1);
        assert_eq!(
            page.children.items[0].document.reference().note_id,
            expected
        );
    }
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn retained_large_board_filter_evicts_the_oldest_cursor_by_bytes() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let key = ViewKey::from_bytes(rand16());
    let payload = "x".repeat(960 * 1024);
    // The first disjunct accepts every row, but the executable descriptor still
    // owns the second predicate on every retained cut.
    let body = format!(
        "```nota\nid: {key}\ntype: list\nfilter:\n  any:\n    - all: []\n    - eq: {{key: label, value: {payload}}}\n```\n"
    );
    let board = create_note(
        &store,
        &owner,
        None,
        "large-filter",
        DocClass::UserDoc,
        body,
    )
    .await;
    create_note(
        &store,
        &owner,
        None,
        "second",
        DocClass::UserDoc,
        "Body".into(),
    )
    .await;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig {
            retained_read_lifetime: Duration::from_secs(600),
            ..ProjectionConfig::default()
        },
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();
    let request = ReadRequest::Open {
        query: ViewQuery {
            view: ViewRef {
                note: board.note,
                key,
            },
            filter: empty_filter(),
            sort: None,
            group_by: None,
            limit: PageLimit::new(1).unwrap(),
        },
        causal: CausalBasis::Await(AwaitWatermarks::default()),
    };
    let first = engine
        .query_view(owner.clone(), request.clone())
        .await
        .unwrap()
        .rows
        .next
        .unwrap();
    let mut newest = first.clone();
    for _ in 1..69 {
        newest = engine
            .query_view(owner.clone(), request.clone())
            .await
            .unwrap()
            .rows
            .next
            .unwrap();
    }
    assert!(matches!(
        engine.query_view(owner.clone(), ReadRequest::Continue { cursor: first }).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale
    ));
    assert!(
        engine
            .query_view(owner, ReadRequest::Continue { cursor: newest })
            .await
            .is_ok()
    );
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

#[tokio::test]
async fn board_continuation_handles_more_than_200_unranked_candidates_without_invalid_limit() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(rand16()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store, SpaceKind::Personal).await;
    let key = ViewKey::from_bytes(rand16());
    let board_body = format!(
        "```nota\nid: {key}\ntype: board\ngroup_by: status\nfilter:\n  eq: {{key: kind, value: task}}\n```\n"
    );
    let board = create_note(
        &store,
        &owner,
        None,
        "large-board",
        DocClass::UserDoc,
        board_body,
    )
    .await;
    let view = ViewRef {
        note: board.note.clone(),
        key,
    };

    // Seed 405 unranked cards + 225 ranked cards in the same "todo" column:
    // - 220 older unranked cards (`status: todo`),
    // - 1 `mid_ranked` card (`status: todo`, placed at the top of the column with empty
    //   `fields` so its `updated_at` stays right between the older and newer unranked cards),
    // - 185 newer unranked cards (`status: todo`),
    // - 224 newest cards created in `status: staging` and moved into `todo` right after
    //   `mid_ranked` (never materializing any of the 405 unranked cards).
    // Paginating at `PageLimit::new(200)` hits BOTH `verified_ordinary_window`
    // (`preview_limit = 201 > 200`) AND `continued_unranked_window`'s chunked
    // `unranked_candidates` batch loop (`220 > 200` remaining candidates).
    let mut ranked_cards = Vec::with_capacity(225);
    for idx in 0..220u16 {
        create_note(
            &store,
            &owner,
            None,
            &format!("unranked-old-{idx:03}"),
            DocClass::UserDoc,
            format!("---\nkind: task\nstatus: todo\n---\nOlder unranked card {idx}.\n"),
        )
        .await;
    }
    let mid_ranked = create_note(
        &store,
        &owner,
        None,
        "ranked-mid",
        DocClass::UserDoc,
        "---\nkind: task\nstatus: todo\n---\nMid ranked card.\n".into(),
    )
    .await;
    ranked_cards.push((mid_ranked.note, mid_ranked.revision, false));
    let mut newest_unranked = None;
    for idx in 0..185u16 {
        let card = create_note(
            &store,
            &owner,
            None,
            &format!("unranked-new-{idx:03}"),
            DocClass::UserDoc,
            format!("---\nkind: task\nstatus: todo\n---\nNewer unranked card {idx}.\n"),
        )
        .await;
        newest_unranked = Some(card.note);
    }
    let newest_unranked = newest_unranked.unwrap();
    for idx in 0..224u16 {
        let card = create_note(
            &store,
            &owner,
            None,
            &format!("ranked-new-{idx:03}"),
            DocClass::UserDoc,
            format!("---\nkind: task\nstatus: staging\n---\nRanked card {idx}.\n"),
        )
        .await;
        ranked_cards.push((card.note, card.revision, true));
    }
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();

    let mut prev_ranked: Option<(NoteId, RevisionId)> = None;
    for (note_id, note_rev, needs_status_field) in ranked_cards {
        let (after, before) = match &prev_ranked {
            None => (
                None,
                Some(RankNeighbor {
                    note: newest_unranked.clone(),
                    expected_rank: RankExpectation::Absent,
                }),
            ),
            Some((n, r)) => (
                Some(RankNeighbor {
                    note: n.clone(),
                    expected_rank: RankExpectation::Existing(r.clone()),
                }),
                None,
            ),
        };
        let fields = if needs_status_field {
            BTreeMap::from([("status".into(), Some(YamlValue::String("todo".into())))])
        } else {
            BTreeMap::new()
        };
        let moved = engine
            .move_board_card(
                owner.clone(),
                mutation(
                    &owner,
                    MoveBoardCard {
                        view: view.clone(),
                        note: note_id.clone(),
                        group: GroupKey::Value(ScalarValue::String("todo".into())),
                        after,
                        before,
                        fields,
                        expected_note: note_rev,
                        expected_view: board.revision.clone(),
                        expected_rank: RankExpectation::Absent,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        prev_ranked = Some((note_id, moved.rank_revision));
        sync(&store, &runtime, &scope).await;
    }

    let mut page = engine
        .query_view(
            owner.clone(),
            ReadRequest::Open {
                query: ViewQuery {
                    view,
                    filter: empty_filter(),
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(200).unwrap(),
                },
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .expect("page 1 at limit 200 must succeed");
    let mut seen = BTreeSet::new();
    for item in &page.rows.items {
        assert!(seen.insert(item.card.document.provenance().reference().note_id.clone()));
    }
    while let Some(cursor) = page.rows.next {
        page = engine
            .query_view(owner.clone(), ReadRequest::Continue { cursor })
            .await
            .expect(
                "board continuation across >200 unranked candidates must never fail InvalidLimit",
            );
        for item in &page.rows.items {
            assert!(
                seen.insert(item.card.document.provenance().reference().note_id.clone()),
                "continuation must not return duplicate cards"
            );
        }
    }
    assert_eq!(
        seen.len(),
        630,
        "paginating all ranked + unranked cards must return every card exactly once"
    );
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}
