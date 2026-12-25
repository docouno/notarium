use super::*;

async fn check_note_only_rollback_deletes_ranks(store: &CanonicalStore, postgres: bool) {
    use notarium_core::ports::{DeleteDisposition, DeleteNote};

    let owner = sample_principal_id(61);
    let run = sample_run_id(61);
    let (scope, _) = seed_space(
        store,
        sample_space_id(61),
        sample_incarnation(61),
        owner.clone(),
    )
    .await;
    let human = owner_ctx(&scope, owner.clone());
    let agent = agent_run_ctx(&human, run.clone());
    let view = sample_note_id(61);
    let card = sample_note_id(62);
    let survivor = sample_note_id(63);
    let inactive = sample_note_id(64);
    let mut expected_entities = Vec::new();
    for (note, slug, in_run) in [
        (&view, "run-view", true),
        (&card, "run-card", true),
        (&survivor, "live-note", false),
        (&inactive, "previously-trashed", false),
    ] {
        let context = if in_run { agent.clone() } else { human.clone() };
        let committed = store
            .create_note(
                context,
                next_mutation(
                    &scope,
                    &owner,
                    CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: None,
                        slug: slug.to_owned(),
                        class: DocClass::UserDoc,
                        carrier: "Body".to_owned(),
                    },
                ),
            )
            .await
            .unwrap();
        if in_run {
            expected_entities.push(committed.value);
        }
    }
    for (context, disposition) in [
        (human.clone(), DeleteDisposition::Trash),
        (agent, DeleteDisposition::Restore),
    ] {
        let result = store
            .delete_note(
                context,
                next_mutation(
                    &scope,
                    &owner,
                    DeleteNote {
                        note: inactive.clone(),
                        disposition,
                    },
                ),
            )
            .await
            .unwrap();
        if disposition == DeleteDisposition::Restore {
            expected_entities.push(result.value);
        }
    }

    // A v6 installation may have live overlays without board-move history.
    // Two run-owned endpoints share one row. Other rows hit only one endpoint.
    let before = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let (group, group_hex) = notarium_canonical::codec::group_key_hex(&GroupKey::Absent).unwrap();
    let group_bytes = hex::encode(group);
    let binary = if postgres {
        format!("decode('{group_bytes}', 'hex')")
    } else {
        format!("X'{group_bytes}'")
    };
    let key = ViewKey::from_bytes([61; 16]);
    let mut pairs = Vec::new();
    for (ordinal, (view, target)) in [
        (&view, &card),
        (&view, &survivor),
        (&survivor, &card),
        (&survivor, &inactive),
        (&inactive, &survivor),
    ]
    .into_iter()
    .enumerate()
    {
        let prior = RevisionId::from_bytes([ordinal as u8; 16]);
        let inserted = store
            .execute_diagnostic_write_sql_for_test(&format!(
                "INSERT INTO view_rank_overlays VALUES
             ('{}', '{view}', '{key}', '{target}', {binary}, '{group_hex}', '000000000007',
              '{prior}', '{prior}', '{owner}', NULL, {})",
                scope.space_id,
                before.get(),
            ))
            .await
            .unwrap();
        assert_eq!(inserted, 1);
        pairs.push((view, target, prior));
    }
    let rollback = store
        .rollback_agent_run_by_id(human, next_mutation(&scope, &owner, run))
        .await
        .unwrap();
    let cut = rollback.receipt.seq();
    assert_eq!(rollback.value.trashed.len(), 2);
    assert_eq!(rollback.value.restored[0].note, inactive);
    assert_eq!(cut.get() - before.get(), 8);
    for (view, target, prior) in pairs {
        let view_ref = ViewRef {
            note: view.clone(),
            key: key.clone(),
        };
        assert!(
            !store
                .inspect_view_overlays_for_test(&scope.space_id, &view_ref)
                .await
                .unwrap()
                .contains_key(target)
        );
        let stored = store
            .read_entity_revision_at_cutoff(
                &scope,
                "rank",
                &format!("{view}:{key}:{target}"),
                Some(cut),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.visibility_seq, cut);
        assert!(stored.space_seq > before);
        assert!(matches!(
            stored.metadata.payload,
            notarium_canonical::codec::RevisionMetadataPayload::Rank(rank)
                if rank.removed && rank.placement_revision == prior
        ));
    }
}

#[tokio::test]
async fn l6_note_only_rollback_tombstones_both_rank_endpoints() {
    let root = TempDataRoot::new("rank-removal-sqlite");
    let config = CanonicalConfig::local_default(sample_installation_id(91), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    check_note_only_rollback_deletes_ranks(&store, false).await;
    runtime.shutdown().await.unwrap();

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(sample_installation_id(92), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    check_note_only_rollback_deletes_ranks(&store, true).await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn l6_numeric_move_canonicalizes_group_keys_and_preserves_neighbor_ranks() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for postgres in [false, true] {
        let temp = TempDataRoot::new("numeric-board-canonical");
        let installation = sample_installation_id(86);
        let config = if postgres {
            fixtures.open_pg_s3_config(installation, &schema).await
        } else {
            CanonicalConfig::local_default(installation, temp.data_root())
        };
        let (store, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
        let owner = sample_principal_id(86);
        let (scope, _) = seed_space(
            &store,
            sample_space_id(86),
            sample_incarnation(86),
            owner.clone(),
        )
        .await;
        let ctx = owner_ctx(&scope, owner.clone());
        let mut created = Vec::new();
        for (i, status) in ["1", "1.0", "1", "1"].into_iter().enumerate() {
            let note = sample_note_id(86 + i as u8);
            created.push(
                store
                    .create_note(
                        ctx.clone(),
                        next_mutation(
                            &scope,
                            &owner,
                            CreateNote {
                                folder_page: false,
                                note,
                                parent: None,
                                slug: format!("numeric-{i}"),
                                class: DocClass::UserDoc,
                                carrier: format!("---\nstatus: {status}\n---\nbody"),
                            },
                        ),
                    )
                    .await
                    .unwrap()
                    .value,
            );
        }
        let view = ViewRef {
            note: created[0].note.clone(),
            key: ViewKey::from_bytes([86; 16]),
        };
        let provider = CanonicalTestBoardPlanner::new(
            store.clone(),
            [created[1].note.clone(), created[2].note.clone()],
        );
        let binding = store.register_board_facts_provider(provider).unwrap();
        let group = GroupKey::Value(ScalarValue::Number(
            notarium_core::value::ExactNumber::from_f64(1.0).unwrap(),
        ));
        let request = next_mutation(
            &scope,
            &owner,
            MoveBoardCard {
                view: view.clone(),
                note: created[1].note.clone(),
                group: group.clone(),
                before: None,
                after: None,
                fields: BTreeMap::new(),
                expected_note: created[1].revision.clone(),
                expected_view: created[0].revision.clone(),
                expected_rank: RankExpectation::Absent,
            },
        );
        let original = store
            .move_board_card(ctx.clone(), request.clone())
            .await
            .unwrap();
        let ranks = store
            .inspect_view_overlays_for_test(&scope.space_id, &view)
            .await
            .unwrap();
        assert_eq!(ranks.len(), 2);
        assert!(store.unregister_board_facts_provider(&binding));

        // Exact replay and integer-equivalent canonical group replay both match.
        let mut int_request = request.clone();
        int_request.input.group = GroupKey::Value(ScalarValue::Number(1u64.into()));
        let replay = store
            .move_board_card(ctx.clone(), int_request)
            .await
            .unwrap();
        assert_eq!(replay.receipt, original.receipt);
        assert_eq!(replay.value.rank_revision, original.value.rank_revision);
        let mut changed = request.clone();
        changed.preconditions.revision = Some(created[0].revision.clone());
        assert!(matches!(
            store.move_board_card(ctx.clone(), changed).await,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ));
        let binding = store
            .register_board_facts_provider(CanonicalTestBoardPlanner::new(
                store.clone(),
                created[1..].iter().map(|note| note.note.clone()),
            ))
            .unwrap();
        let mut next = request.input;
        next.note = created[3].note.clone();
        next.expected_note = created[3].revision.clone();
        next.group = GroupKey::Value(ScalarValue::Number(1u64.into()));
        store
            .move_board_card(ctx, next_mutation(&scope, &owner, next))
            .await
            .unwrap();
        let latest = store
            .inspect_view_overlays_for_test(&scope.space_id, &view)
            .await
            .unwrap();
        for neighbor in &created[1..3] {
            let before = &ranks[&neighbor.note];
            let after = &latest[&neighbor.note];
            assert_eq!(after.rank_rev_id, before.rank_rev_id);
            assert_eq!(after.sort_rank_lexo, before.sort_rank_lexo);
        }
        assert!(store.unregister_board_facts_provider(&binding));
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn sqlite_rollback_rank_metadata_budget() {
    use notarium_canonical::codec::group_key_hex;
    use notarium_core::document::MAX_BATCH_METADATA_BYTES;

    let root = TempDataRoot::new("rank-metadata-budget");
    let config = CanonicalConfig::local_default(sample_installation_id(65), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let owner = sample_principal_id(65);
    let (scope, _) = seed_space(
        &store,
        sample_space_id(65),
        sample_incarnation(65),
        owner.clone(),
    )
    .await;
    let human = owner_ctx(&scope, owner.clone());
    let run = sample_run_id(65);
    let agent = agent_run_ctx(&human, run.clone());
    let view = sample_note_id(65);
    let card = sample_note_id(66);
    for (ctx, note, slug) in [(agent, &view, "board"), (human.clone(), &card, "card")] {
        store
            .create_note(
                ctx,
                next_mutation(
                    &scope,
                    &owner,
                    CreateNote {
                        note: note.clone(),
                        slug: slug.into(),
                        parent: None,
                        class: DocClass::UserDoc,
                        carrier: "Body".into(),
                        folder_page: false,
                    },
                ),
            )
            .await
            .unwrap();
    }

    // The group keys fit with the small note snapshot. Adding the view, card
    // and placement identities to each rank revision exceeds the output budget.
    let before = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let (group, digest) = group_key_hex(&GroupKey::Value(ScalarValue::String(
        "x".repeat(MAX_BATCH_METADATA_BYTES / 128 - 128),
    )))
    .unwrap();
    assert!(group.len() * 128 + 4096 < MAX_BATCH_METADATA_BYTES);
    let mut db = root.open_raw_sqlite().await;
    sqlx::query(
        "WITH RECURSIVE keys(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM keys WHERE n < 128)
         INSERT INTO view_rank_overlays
         SELECT ?1, ?2, printf('v_%032x', n), ?3, ?4, ?5, '000000000007',
                printf('rev_%032x', n), printf('rev_%032x', n), ?6, NULL, ?7 FROM keys",
    )
    .bind(scope.space_id.as_str())
    .bind(view.as_str())
    .bind(card.as_str())
    .bind(group)
    .bind(digest)
    .bind(owner.as_str())
    .bind(before.get() as i64)
    .execute(&mut db)
    .await
    .unwrap();

    let command = next_mutation(&scope, &owner, run);
    let rejected = store
        .rollback_agent_run_by_id(human.clone(), command.clone())
        .await;
    assert_validation_err(&rejected, ValidationReason::BudgetExceeded);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        before
    );
    let removed =
        sqlx::query("DELETE FROM view_rank_overlays WHERE view_key <> printf('v_%032x', 1)")
            .execute(&mut db)
            .await
            .unwrap();
    assert_eq!(removed.rows_affected(), 127);
    drop(db);
    let committed = store
        .rollback_agent_run_by_id(human, command)
        .await
        .unwrap();
    assert_eq!(committed.value.trashed[0].note, view);
    assert_eq!(committed.receipt.seq().get(), before.get() + 2);
    runtime.shutdown().await.unwrap();
}
