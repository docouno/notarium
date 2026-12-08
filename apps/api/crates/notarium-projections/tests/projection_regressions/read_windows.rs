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

    // Seed 600 ranked cards + 25 genuinely unranked cards in the same "todo" column:
    // 1. Create and rank all 600 cards in `todo` FIRST (so `move_board_card` never
    //    materializes ranks onto the later unranked cards).
    // 2. Create 25 unranked cards in `todo` AFTER ranking completes (0 rows in `board_ranks`).
    // 3. Edit the 600 ranked cards' bodies (`edit_note`, preserving `status: todo`) so every
    //    ranked card has a NEWER `updated_at` than every unranked card.
    // Paginating at `limit = 20` hits Page 31 (`after = ranked #600`, `candidates = 625`),
    // exiting `while scanned < remaining` after `21+42+126+200 = 389` ranks with `236 > 200`
    // candidates (211 ranked + 25 unranked), exercising 2 fallback `UNRANKED_BATCH = 200`
    // chunks AND ordinary-cursor continuation; paginating at `limit = 200` hits Page 4
    // (`after = ranked #600`, `capacity = 201`), exercising BOTH `verified_ordinary_window`
    // at exact `preview_limit = 402` AND 2 fallback chunks (`225 > 200`).
    const RANKED_COUNT: usize = 600;
    const UNRANKED_COUNT: usize = 25;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        projection_ctx(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    let engine = runtime.engine();

    let mut ranked_after_move = Vec::with_capacity(RANKED_COUNT);
    let mut prev_ranked: Option<(NoteId, RevisionId)> = None;
    for idx in 0..RANKED_COUNT {
        let old_carrier = format!("---\nkind: task\nstatus: todo\n---\nRanked card {idx}.\n");
        let card = create_note(
            &store,
            &owner,
            None,
            &format!("ranked-{idx:03}"),
            DocClass::UserDoc,
            old_carrier.clone(),
        )
        .await;
        sync(&store, &runtime, &scope).await;
        let after = prev_ranked.as_ref().map(|(n, r)| RankNeighbor {
            note: n.clone(),
            expected_rank: RankExpectation::Existing(r.clone()),
        });
        let moved = engine
            .move_board_card(
                owner.clone(),
                mutation(
                    &owner,
                    MoveBoardCard {
                        view: view.clone(),
                        note: card.note.clone(),
                        group: GroupKey::Value(ScalarValue::String("todo".into())),
                        after,
                        before: None,
                        fields: BTreeMap::new(),
                        expected_note: card.revision,
                        expected_view: board.revision.clone(),
                        expected_rank: RankExpectation::Absent,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        prev_ranked = Some((card.note.clone(), moved.rank_revision));
        ranked_after_move.push((card.note, old_carrier));
    }
    sync(&store, &runtime, &scope).await;

    // Create 25 unranked cards strictly AFTER ranking so none receive a `view_rank_overlays` row.
    let mut unranked_ids = BTreeSet::new();
    for idx in 0..UNRANKED_COUNT {
        let card = create_note(
            &store,
            &owner,
            None,
            &format!("unranked-{idx:03}"),
            DocClass::UserDoc,
            format!("---\nkind: task\nstatus: todo\n---\nUnranked card {idx}.\n"),
        )
        .await;
        unranked_ids.insert(card.note);
    }

    // Touch the 600 ranked cards' bodies (never calling `move_board_card`) so all 600
    // ranked cards sort ahead of the 25 unranked cards in `header_window` (`updated_at DESC`),
    // forcing `continued_unranked_window` into its multi-batch (`> 200`) fallback loop.
    for (idx, (note_id, old_carrier)) in ranked_after_move.into_iter().enumerate() {
        let body = notarium_syntax::frontmatter::analyze(&old_carrier, DocClass::UserDoc)
            .unwrap()
            .carrier
            .body;
        let plan = notarium_syntax::patch::plan(
            &old_carrier,
            body,
            vec![(
                notarium_core::patch::CarrierEditOrigin::Body,
                body,
                format!("Ranked card {idx} touched.\n"),
            )],
        )
        .unwrap();
        let _ = store
            .edit_note(
                owner.clone(),
                mutation(
                    &owner,
                    EditNote {
                        note: note_id,
                        plan,
                    },
                ),
            )
            .await
            .unwrap();
    }
    sync(&store, &runtime, &scope).await;

    // Verify all 25 unranked cards genuinely have zero rows in `view_rank_overlays` (not materialized).
    let ranked_row_count: i64 = store
        .execute_diagnostic_read_sql_for_test(None, "SELECT COUNT(*) FROM view_rank_overlays")
        .await
        .unwrap();
    assert_eq!(
        ranked_row_count, RANKED_COUNT as i64,
        "only the 600 explicitly moved cards may have view_rank_overlays rows; unranked cards must stay unranked"
    );

    // Paginate at `limit = 20` (hits multi-batch >200 fallback + ordinary-cursor continuation)
    // and at `limit = 200` (hits `verified_ordinary_window` with `preview_limit = 402`).
    for page_size in [20u16, 200u16] {
        let mut page = engine
            .query_view(
                owner.clone(),
                ReadRequest::Open {
                    query: ViewQuery {
                        view: view.clone(),
                        filter: empty_filter(),
                        sort: None,
                        group_by: None,
                        limit: PageLimit::new(page_size).unwrap(),
                    },
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await
            .expect("page 1 must succeed");
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        for item in &page.rows.items {
            let id = item.card.document.provenance().reference().note_id.clone();
            assert!(seen.insert(id.clone()));
            ordered.push(id);
        }
        while let Some(cursor) = page.rows.next {
            page = engine
                .query_view(owner.clone(), ReadRequest::Continue { cursor })
                .await
                .expect("board continuation across >200 candidates must never fail InvalidLimit");
            for item in &page.rows.items {
                let id = item.card.document.provenance().reference().note_id.clone();
                assert!(
                    seen.insert(id.clone()),
                    "continuation at limit {page_size} must not return duplicate cards"
                );
                ordered.push(id);
            }
        }
        assert_eq!(
            seen.len(),
            RANKED_COUNT + UNRANKED_COUNT,
            "paginating at limit {page_size} must return every ranked + unranked card exactly once"
        );
        // All 450 ranked cards must precede all 25 unranked cards.
        assert!(
            ordered[RANKED_COUNT..]
                .iter()
                .all(|id| unranked_ids.contains(id)),
            "all 25 genuinely unranked cards must appear in the unranked tail at limit {page_size}"
        );
    }
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}
