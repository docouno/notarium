use super::*;

const SQLITE_QUERY: &str = include_str!("../../src/domain/folder_subtree.sqlite.sql");
const PG_QUERY: &str = include_str!("../../src/domain/folder_subtree.postgres.sql");

fn folder(index: u32) -> FolderId {
    FolderId::from_bytes(u128::from(index + 10_000).to_be_bytes())
}

#[tokio::test]
async fn skewed_parent_buckets_keep_recursive_folder_probes_indexed_on_pg16() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(77), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, root) = seed_default_space(
        &store,
        sample_space_id(77),
        sample_incarnation(77),
        sample_principal_id(77),
    )
    .await;
    let mut conn = fixtures.open_raw_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET search_path TO {schema}; SET plan_cache_mode = force_generic_plan;
         SET seq_page_cost = 0.2; SET random_page_cost = 0.2"
    )))
    .execute(&mut conn)
    .await
    .unwrap();
    // Exactly two non-null parent keys. A leaf must not scan the Space
    // because the generic plan estimates half its rows under every parent.
    for (parent, prefix, count) in [(root.as_str(), "flat", 8192), ("flat1", "leaf", 512)] {
        sqlx::query(
            "INSERT INTO folder_heads
             (space_id, folder_id, parent_folder_id, is_root, slug, slug_fold,
              display_name, is_project, lifecycle_state, rev_seq, head_rev_id,
              created_seq, updated_seq, updated_at_sec, updated_at_nsec)
             SELECT $1, id, $2, 0, id, id, id, 0, 'active', 1, 'rev', 1, 1, 0, 0
             FROM (SELECT $3::text || i AS id FROM generate_series(1, $4::int) i) AS children",
        )
        .bind(scope.space_id.as_str())
        .bind(parent)
        .bind(prefix)
        .bind(count)
        .execute(&mut conn)
        .await
        .unwrap();
    }
    sqlx::query("ANALYZE folder_heads")
        .execute(&mut conn)
        .await
        .unwrap();
    const LOCKS: &str = include_str!("../../src/domain/folder_locks.postgres.sql");
    const OWN: &str = include_str!("../../src/domain/own_folder_cut_changed.postgres.sql");
    const CLASSES: &str = include_str!("../../src/domain/folder_classes.postgres.sql");
    for (parent, rows) in [(root.as_str(), 8705), ("flat1", 513)] {
        for sql in [LOCKS, OWN, CLASSES, PG_QUERY] {
            let explain =
                format!("EXPLAIN (ANALYZE, FORMAT TEXT, COSTS OFF, TIMING OFF, SUMMARY OFF) {sql}");
            let query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(explain))
                .bind(scope.space_id.as_str());
            let query = match sql {
                LOCKS => query.bind(parent).bind(1_i32),
                OWN => query
                    .bind(1_i64)
                    .bind(parent)
                    .bind(false)
                    .bind(".abilities"),
                CLASSES => query.bind(parent).bind(false),
                _ => query.bind(parent).bind(257_i64),
            };
            let plan = query.fetch_all(&mut conn).await.unwrap().join("\n");
            let mut lines = plan.lines();
            let union = lines.find(|line| line.contains("Recursive Union")).unwrap();
            assert!(union.contains(&format!("actual rows={rows} ")), "{plan}");
            let indent = |line: &str| line.len() - line.trim_start().len();
            let recursive = lines
                .take_while(|line| indent(line) > indent(union))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(recursive.contains("WorkTable Scan"), "{plan}");
            assert!(
                recursive
                    .lines()
                    .any(|line| line.contains("Index Cond:") && line.contains("parent_folder_id")),
                "{plan}"
            );
            assert!(!recursive.contains("Seq Scan on folder_heads"), "{plan}");
        }
    }
    drop(conn);
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

async fn wide_tree(store: &CanonicalStore) -> (HistoryScope, FolderId) {
    let owner = sample_principal_id(76);
    let (scope, root) = seed_default_space(
        store,
        sample_space_id(76),
        sample_incarnation(76),
        owner.clone(),
    )
    .await;
    // Source at depth 1, 1,000 direct children, and a separate branch 254 levels deep.
    let mut rows = vec![
        (folder(0), root.clone()),
        (folder(1), root.clone()),
        (folder(2), root.clone()),
        (folder(3), folder(1)),
    ];
    rows.extend((4..1004).map(|i| (folder(i), folder(0))));
    for depth in 0..254 {
        rows.push((
            folder(1004 + depth),
            if depth == 0 {
                folder(0)
            } else {
                folder(1003 + depth)
            },
        ));
    }
    for chunk in rows.chunks(100) {
        let values: Vec<_> = chunk
            .iter()
            .map(|(id, parent)| {
                let id = id.as_str();
                format!(
                    "('{}','{id}','{}',0,'{id}','{id}','{id}',0,'active',1,'{rev}',1,1,0,0)",
                    scope.space_id.as_str(),
                    parent.as_str(),
                    rev = notarium_core::ids::RevisionId::from_bytes([71; 16]).as_str()
                )
            })
            .collect();
        store.execute_diagnostic_write_sql_for_test(&format!("INSERT INTO folder_heads (space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec) VALUES {}",values.join(","))).await.unwrap();
    }
    let ctx = owner_ctx(&scope, owner.clone(), true, true);
    let move_to = |parent: FolderId| {
        store.move_folder(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                MoveFolder {
                    folder: folder(0),
                    new_parent: Some(parent),
                },
            ),
        )
    };
    move_to(folder(1))
        .await
        .expect("deepest descendant at depth 256");
    let seq = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert_validation_err(&move_to(folder(3)).await, ValidationReason::InvalidState);
    assert_validation_err(&move_to(folder(4)).await, ValidationReason::InvalidState);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        seq
    );
    move_to(folder(2)).await.expect("same depth");
    move_to(root).await.expect("shallower destination");
    (scope, folder(0))
}

async fn seed_wide_real_parent(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    count: u32,
) -> FolderId {
    let active_epoch = store
        .read_space(&scope.space_id)
        .await
        .unwrap()
        .active_epoch;
    let parent = FolderId::from_bytes([0xE8; 16]);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch,
            folder_id: parent.clone(),
            parent: None,
            slug: "wide-real-parent".into(),
            display_name: "wide-real-parent".into(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    for i in 0..count {
        let mut bytes = [0u8; 16];
        bytes[0] = 0xE7;
        bytes[12..16].copy_from_slice(&i.to_be_bytes());
        let child = FolderId::from_bytes(bytes);
        let slug = format!("wc-{i:03}");
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch,
                folder_id: child,
                parent: Some(parent.clone()),
                slug: slug.clone(),
                display_name: slug,
                is_project: false,
                project_slug: None,
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    parent
}

#[tokio::test]
async fn wide_subtree_probes_children_by_parent_before_analyze() {
    let local = TempDataRoot::new("l5-folder-depth");
    let cfg = CanonicalConfig::local_default(sample_installation_id(1), local.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, source) = wide_tree(&store).await;
    // Exercise paged projection_read folder children (> 200 real children -> HEADS_SQLITE)
    // and verify rename_folder rejects project folders and empty batches enforce write auth.
    let owner = sample_principal_id(76);
    let sqlite_wide_parent = seed_wide_real_parent(&store, &scope, &owner, 205).await;
    let sqlite_space_rec = store.read_space(&scope.space_id).await.unwrap();
    let sqlite_cut = sqlite_space_rec.last_seq;
    let sqlite_maint = notarium_core::ports::MaintenanceContext {
        authority: notarium_core::ports::ServiceAuthority::admit(
            notarium_core::ports::ServicePurpose::Projection,
        ),
        budget: make_budget(),
    };
    let sqlite_wide_children = store
        .read_projection_folder_children_at_cut(
            &sqlite_maint,
            &scope,
            sqlite_cut,
            std::slice::from_ref(&sqlite_wide_parent),
            None,
        )
        .await
        .expect(
            "SQLite paged read_projection_folder_children_at_cut must succeed for > 200 children",
        );
    assert_eq!(
        sqlite_wide_children.len(),
        205,
        "expected 205 direct children under wide parent to exercise paged HEADS_SQLITE"
    );

    // Reject rename_folder on project folder (`is_project = 1`), and verify empty
    // accept_batch / link_many enforce Space write/read authority.
    let owner_space_ctx = owner_ctx(&scope, owner.clone(), true, true);
    let proj_id = FolderId::from_bytes([0xE9; 16]);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: sqlite_space_rec.active_epoch,
            folder_id: proj_id.clone(),
            parent: None,
            slug: "proj-no-rename".into(),
            display_name: "proj-no-rename".into(),
            is_project: true,
            project_slug: Some("proj-no-rename".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let rename_proj_err = store
        .rename_folder(
            owner_space_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                RenameFolder {
                    folder: proj_id,
                    name: "renamed-proj".into(),
                },
            ),
        )
        .await;
    assert_validation_err(&rename_proj_err, ValidationReason::InvalidState);

    let viewer_grants = std::collections::BTreeMap::from([(
        scope.space_id.clone(),
        notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Viewer,
            read_classes: notarium_core::classes::DocClass::all(),
            write_classes: std::collections::BTreeSet::new(),
            project_root: None,
        },
    )]);
    let viewer_ctx = notarium_core::ports::SpaceContext::new(
        notarium_core::auth::EngineAuthContext::for_human(
            notarium_core::auth::VerifiedHuman::attest(
                owner.clone(),
                notarium_core::ids::GrantId::from_bytes([0xEE; 16]),
                viewer_grants,
                false,
            ),
        ),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let empty_batch_viewer = store
        .accept_batch(viewer_ctx.clone(), AcceptBatch { items: Vec::new() })
        .await;
    assert!(
        matches!(
            empty_batch_viewer,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "empty accept_batch by Viewer must fail SpaceReadOnly, got {empty_batch_viewer:?}"
    );
    let empty_links_viewer = store
        .link_many(viewer_ctx, LinkBatch { items: Vec::new() })
        .await;
    assert!(
        matches!(
            empty_links_viewer,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "empty link_many by Viewer must fail SpaceReadOnly, got {empty_links_viewer:?}"
    );
    let write_only_grants = std::collections::BTreeMap::from([(
        scope.space_id.clone(),
        notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Editor,
            read_classes: std::collections::BTreeSet::new(),
            write_classes: notarium_core::classes::DocClass::all(),
            project_root: None,
        },
    )]);
    let write_only_auth = notarium_core::auth::EngineAuthContext::for_human(
        notarium_core::auth::VerifiedHuman::attest(
            owner.clone(),
            notarium_core::ids::GrantId::from_bytes([0xEF; 16]),
            write_only_grants,
            false,
        ),
    );
    assert!(
        write_only_auth.spaces().is_empty(),
        "empty read_classes Space grant must be dropped by auth normalization"
    );
    assert!(
        matches!(
            notarium_core::ports::SpaceContext::new(write_only_auth, scope.clone(), make_budget()),
            Err(DomainError::ResourceNotFound)
        ),
        "empty read_classes grant must be rejected at SpaceContext construction"
    );
    let _ = sqlite_cut;

    // Hard-purged EncryptedNote must NOT leak pre-purge Create/Update rows in recent_activity
    // even for a full-Space caller (`all_notes_visible == true`).
    let purged_enc_id = NoteId::from_bytes([0xE6; 16]);
    store
        .create_note(
            owner_space_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: purged_enc_id.clone(),
                    parent: None,
                    slug: "enc-purge-activity-check".into(),
                    class: DocClass::EncryptedNote,
                    carrier: super::valid_encrypted_carrier("Purged Secret"),
                },
            ),
        )
        .await
        .unwrap();
    store
        .delete_note(
            owner_space_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                DeleteNote {
                    note: purged_enc_id.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    let after_purge_cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let notarium_core::ports::ChangeReadResult::Log(act_page) = store
        .recent_activity(
            owner_space_ctx,
            notarium_core::ports::ChangeRead::Log {
                after: notarium_core::receipt::ChangeCursor {
                    scope: scope.clone(),
                    after: sqlite_cut,
                },
                through: after_purge_cut,
                limit: notarium_core::ports::PageLimit::new(64).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected ChangeReadResult::Log from recent_activity");
    };
    assert!(
        !act_page.changes.iter().any(|ch| {
            ch.entity == notarium_core::ports::EntityId::Note(purged_enc_id.clone())
                && ch.lifecycle != notarium_core::model::Lifecycle::Purged
        }),
        "recent_activity must not leak pre-purge history of hard-purged EncryptedNote: {:?}",
        act_page.changes
    );
    {
        let conn = rusqlite::Connection::open(local.data_root().canonical()).unwrap();
        let mut plan = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {SQLITE_QUERY}"))
            .unwrap();
        let details = plan
            .query_map(
                rusqlite::params![scope.space_id.as_str(), source.as_str(), 255],
                |r| r.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("\n");
        assert!(details.contains("idx_folder_heads_parent_lifecycle (space_id=? AND parent_folder_id=? AND lifecycle_state=?)"),"{details}");
        let mut query = conn.prepare(SQLITE_QUERY).unwrap();
        assert!(
            !query
                .query_row(
                    rusqlite::params![scope.space_id.as_str(), source.as_str(), 255],
                    |r| r.get::<_, bool>(0)
                )
                .unwrap()
        );
        assert!(
            query.get_status(rusqlite::StatementStatus::VmStep) < 100_000,
            "1,254 descendants must not trigger repeated Space scans"
        );
        // Also verify compaction candidate and rollback queries
        // use their exact indexes without scans, skip-scans (ANY(...)), or temp B-trees
        // both pre- and post-ANALYZE with realistic cardinality statistics.
        const COMPACTION_CANDIDATES_SQL: &str =
            include_str!("../../src/chats/latest_compaction_candidates.sqlite.sql");
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        {
            let mut nstmt = conn
                .prepare(
                    "INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,head_rev_id,content_blake3,byte_size,lifecycle_state,visibility_mask,settlement_successor_id,created_seq,updated_seq,created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
                     VALUES (?1,?2,?3,?4,?4,?4,?4,'user-doc',?5,?6,10,'active',0,NULL,?7,?7,1,0,1,0,'act_1')",
                )
                .unwrap();
            let digest_bytes = [0xABu8; 32];
            for i in 1..=500i64 {
                nstmt
                    .execute(rusqlite::params![
                        scope.space_id.as_str(),
                        format!("nt_ab_{i:04}"),
                        source.as_str(),
                        format!("ab-note-{i:04}"),
                        format!("rev_ab_{i:04}"),
                        digest_bytes.as_slice(),
                        1000 + i,
                    ])
                    .unwrap();
            }
            for i in 1..=200i64 {
                nstmt
                    .execute(rusqlite::params![
                        scope.space_id.as_str(),
                        format!("nt_sib_ab_{i:04}"),
                        folder(1).as_str(),
                        format!("sib-ab-note-{i:04}"),
                        format!("rev_sib_ab_{i:04}"),
                        digest_bytes.as_slice(),
                        2000 + i,
                    ])
                    .unwrap();
            }
            let mut stmt = conn
                .prepare(
                    "INSERT INTO revisions(space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,parent_rev_id,content_blake3,metadata_msgpack,actor_id,agent_run_id,created_at_sec,created_at_nsec)
                     VALUES (?1,?2,?3,'rank',?4,?5,?5,NULL,NULL,X'80','act_1',?6,1,0)",
                )
                .unwrap();
            for i in 1..=1000i64 {
                let rev = format!("rev_rk_{i:04}");
                let key = format!("vn_{}:vk_{}:tn_{}", i % 50, i % 10, i % 100);
                let run_opt = (i % 2 == 0).then_some("run_1");
                stmt.execute(rusqlite::params![
                    scope.space_id.as_str(),
                    scope.incarnation.as_bytes().as_slice(),
                    rev,
                    key,
                    100 + i,
                    run_opt,
                ])
                .unwrap();
            }
            let mut vrstmt = conn
                .prepare(
                    "INSERT INTO view_rank_overlays(space_id,view_note_id,view_key,target_note_id,group_key_msgpack,group_key_hex,sort_rank_lexo,rank_rev_id,placement_revision,placement_actor_id,placement_run_id,updated_seq)
                     VALUES (?1,?2,?3,?4,X'C0','c0','a0',?5,'rev_p','act_1',NULL,?6)",
                )
                .unwrap();
            for i in 0..100i64 {
                vrstmt
                    .execute(rusqlite::params![
                        scope.space_id.as_str(),
                        format!("vn_{i}"),
                        format!("vk_{i}"),
                        format!("tn_{i}"),
                        format!("rv_{i}"),
                        3000 + i,
                    ])
                    .unwrap();
            }
            let mut cstmt = conn
                .prepare(
                    "INSERT INTO chat_entries(space_id,thread_id,entry_seq,parent_seq,kind,tool_call_id,author_id,agent_run_id,inline_text,payload_blake3,referenced_notes_json,ext_space_tainted,human_origin,is_chain_node,branch_depth,anc_16_seq,anc_256_seq,revision_id,created_space_seq,checkpoint_stale,body_format,compacts_through)
                     VALUES (?1,'thr_1',?2,?3,?4,NULL,'act_1',NULL,'hi',NULL,'[]',0,?7,1,?2,NULL,NULL,?5,?2,0,0,?6)",
                )
                .unwrap();
            for i in 1..=1000i64 {
                let parent = (i > 1).then_some(i - 1);
                let (kind, human_origin, compacts_through) = if i == 10 || i == 250 {
                    ("compaction", 0i64, Some(i - 1))
                } else {
                    ("human", 1i64, None)
                };
                cstmt
                    .execute(rusqlite::params![
                        scope.space_id.as_str(),
                        i,
                        parent,
                        kind,
                        format!("rev_ch_{i:04}"),
                        compacts_through,
                        human_origin,
                    ])
                    .unwrap();
            }
            let mut bc_stmt = conn
                .prepare(
                    "INSERT INTO blob_catalog(space_id,content_blake3,raw_size,compressed_size,ref_count,current_publication_id,admission_state,blob_state,touched_at_ms)
                     VALUES (?1,?2,10,10,0,NULL,?4,'staging',?3)",
                )
                .unwrap();
            let mut bp_stmt = conn
                .prepare(
                    "INSERT INTO blob_publications(space_id,publication_id,content_blake3,owner_epoch,codec,state,manifest_sealed,part_count,raw_size,compressed_size,created_at_ms,updated_at_ms)
                     VALUES (?1,?2,?3,1,'local_zstd_v1',?4,1,1,10,10,?5,?5)",
                )
                .unwrap();
            let mut br_stmt = conn
                .prepare(
                    "INSERT INTO blob_retirements(space_id,retirement_id,history_incarnation,owner_epoch,reason,purge_id,status,created_at_ms,completed_at_ms)
                     VALUES (?1,?2,?3,1,'gc',NULL,?4,?5,?6)",
                )
                .unwrap();
            let mut brt_stmt = conn
                .prepare(
                    "INSERT INTO blob_retirement_targets(space_id,retirement_id,publication_id,part_index,content_blake3,codec,physical_key,marker_verified,data_version_ids_json,versions_deleted,target_completed)
                     VALUES (?1,?2,?3,0,?4,'local_zstd_v1','k',?5,NULL,?5,?5)",
                )
                .unwrap();
            for i in 1..=400i64 {
                let mut dig = [0u8; 32];
                dig[0..8].copy_from_slice(&i.to_be_bytes());
                bc_stmt
                    .execute(rusqlite::params![
                        scope.space_id.as_str(),
                        &dig[..],
                        1000 + i,
                        if i <= 200 { "open" } else { "retiring" },
                    ])
                    .unwrap();
                let pub_state = match i % 4 {
                    0 => "active",
                    1 => "staging",
                    2 => "retiring",
                    _ => "retired",
                };
                let pub_id = format!("pub_{i:04}");
                bp_stmt
                    .execute(rusqlite::params![
                        scope.space_id.as_str(),
                        &pub_id,
                        &dig[..],
                        pub_state,
                        1000 + i,
                    ])
                    .unwrap();
                let ret_id = format!("ret_{i:04}");
                let (status, done_ms) = if i <= 200 {
                    ("completed", Some(2000 + i))
                } else {
                    ("pending", None)
                };
                br_stmt
                    .execute(rusqlite::params![
                        scope.space_id.as_str(),
                        &ret_id,
                        scope.incarnation.as_bytes().as_slice(),
                        status,
                        1000 + i,
                        done_ms,
                    ])
                    .unwrap();
                // Long histories with admission open (1) and retiring (394).
                // Digest 398 has an old plan, a private discard, and a
                // pending plan with its part done.
                let target = match i {
                    1..=100 => 1,
                    101..=199 => 394,
                    200 | 201 => 398,
                    _ => i,
                };
                dig[0..8].copy_from_slice(&target.to_be_bytes());
                brt_stmt
                    .execute(rusqlite::params![
                        scope.space_id.as_str(),
                        &ret_id,
                        if i == 201 { &ret_id } else { &pub_id },
                        &dig[..],
                        i <= 200 || i == 398,
                    ])
                    .unwrap();
            }
        }
        for phase in ["pre-ANALYZE", "post-ANALYZE"] {
            if phase == "post-ANALYZE" {
                conn.execute_batch("ANALYZE").unwrap();
            }
            let guards = include_str!("../../src/domain/folder_classes.sqlite.sql");
            let plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {guards}"))
                .unwrap()
                .query_map(
                    rusqlite::params![scope.space_id.as_str(), source.as_str(), false],
                    |row| row.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                plan.contains(
                    "idx_note_heads_non_user_docs (space_id=? AND parent_folder_id=? AND doc_class=?)"
                ) && plan.contains(
                    "idx_note_heads_parent_lifecycle (space_id=? AND parent_folder_id=?"
                ) && plan.contains(
                    "idx_folder_heads_parent_lifecycle (space_id=? AND parent_folder_id=?"
                ),
                "{phase} folder class probes:\n{plan}"
            );
            let mut comp_plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {COMPACTION_CANDIDATES_SQL}"))
                .unwrap();
            let comp_details = comp_plan
                .query_map(
                    rusqlite::params![scope.space_id.as_str(), "thr_1", 1000i64, 64i64],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                comp_details.contains("idx_chat_entries_compaction"),
                "{phase} compaction candidate query must use idx_chat_entries_compaction:\n{comp_details}"
            );
            assert!(
                !comp_details.contains("SCAN ")
                    && !comp_details.contains("TEMP B-TREE")
                    && !comp_details.contains("ANY("),
                "{phase} compaction candidate query must avoid scans, skip-scans, and temp B-trees:\n{comp_details}"
            );

            let mut rb_coll_plan = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::ROLLBACK_ACTIVE_COLLISION_CHECK_SQLITE_SQL
                ))
                .unwrap();
            let rb_coll_details = rb_coll_plan
                .query_map(
                    rusqlite::params![
                        scope.space_id.as_str(),
                        format!(r#"[["{}","ab-note-0001"]]"#, source.as_str()),
                    ],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                rb_coll_details.contains("SEARCH nh USING INDEX uq_note_heads_active_sibling"),
                "{phase} rollback active collision probe must seek uq_note_heads_active_sibling:\n{rb_coll_details}"
            );
            assert!(
                !rb_coll_details.contains("SCAN nh")
                    && !rb_coll_details.contains("SCAN note_heads"),
                "{phase} rollback active collision probe must not scan note_heads:\n{rb_coll_details}"
            );

            let mut mem_plan = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::MEMORY_UNDONE_SLOT_SQL
                ))
                .unwrap();
            let mem_details = mem_plan
                .query_map(
                    rusqlite::params![scope.space_id.as_str(), "rev_rk_0001", "nt_ab_0001"],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                !mem_details.contains("SCAN r")
                    && !mem_details.contains("SCAN revisions")
                    && !mem_details.contains("SCAN child")
                    && !mem_details.contains("SCAN creator")
                    && !mem_details.contains("SCAN rr"),
                "{phase} memory undone slot query must drive from chain without scanning revisions or rollback_records:\n{mem_details}"
            );

            let mut human_branch_plan = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::OTHER_HUMAN_ON_BRANCH_SQL
                ))
                .unwrap();
            let human_branch_details = human_branch_plan
                .query_map(
                    rusqlite::params![scope.space_id.as_str(), "thr_1", 900i64, 10i64, "act_1"],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                !human_branch_details.contains("SCAN e")
                    && !human_branch_details.contains("SCAN chat_entries"),
                "{phase} other_human_on_branch recursive step must drive from path into chat_entries PK:\n{human_branch_details}"
            );

            for (label, sql, with_inc) in [
                (
                    "note_revisions_batch_with_inc",
                    notarium_canonical::NOTE_REVISIONS_BATCH_WITH_INC_SQLITE_SQL,
                    true,
                ),
                (
                    "note_revisions_batch",
                    notarium_canonical::NOTE_REVISIONS_BATCH_SQLITE_SQL,
                    false,
                ),
            ] {
                let mut rev_plan = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                let rev_details = if with_inc {
                    rev_plan
                        .query_map(
                            rusqlite::params![
                                scope.space_id.as_str(),
                                scope.incarnation.as_bytes().as_slice(),
                                r#"["rev_rk_0001","rev_rk_0002"]"#,
                            ],
                            |r| r.get::<_, String>(3),
                        )
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap()
                        .join("\n")
                } else {
                    rev_plan
                        .query_map(
                            rusqlite::params![
                                scope.space_id.as_str(),
                                r#"["rev_rk_0001","rev_rk_0002"]"#,
                            ],
                            |r| r.get::<_, String>(3),
                        )
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap()
                        .join("\n")
                };
                assert!(
                    rev_details
                        .contains("SEARCH revisions USING INDEX sqlite_autoindex_revisions_1"),
                    "{phase} {label} must seek revisions PK, got:\n{rev_details}"
                );
                assert!(
                    !rev_details.contains("idx_revisions_entity_vis_seq")
                        && !rev_details.contains("SCAN revisions"),
                    "{phase} {label} must not fall back to idx_revisions_entity_vis_seq or table scan, got:\n{rev_details}"
                );
            }

            let rank_sql = notarium_canonical::sqlite_rank_removal_delete_sql(50);
            let mut rank_plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {rank_sql}"))
                .unwrap();
            let mut rank_params: Vec<String> = Vec::with_capacity(1 + 50 * 4);
            rank_params.push(scope.space_id.as_str().to_owned());
            for i in 0..50 {
                rank_params.push(format!("vn_{i}"));
                rank_params.push(format!("vk_{i}"));
                rank_params.push(format!("tn_{i}"));
                rank_params.push(format!("rv_{i}"));
            }
            let rank_details = rank_plan
                .query_map(rusqlite::params_from_iter(rank_params.iter()), |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                rank_details.contains(
                    "SEARCH o USING INDEX sqlite_autoindex_view_rank_overlays_1 (space_id=? AND view_note_id=? AND view_key=? AND target_note_id=?)"
                ) && rank_details
                    .contains("SEARCH view_rank_overlays USING INTEGER PRIMARY KEY (rowid=?)"),
                "{phase} 50-entry rank removal delete must seek all 4 view_rank_overlays PK columns and delete by rowid, got:\n{rank_details}"
            );
            assert!(
                !rank_details.contains("SCAN view_rank_overlays")
                    && !rank_details.contains("SCAN o"),
                "{phase} 50-entry rank removal delete must not scan view_rank_overlays, got:\n{rank_details}"
            );

            // Verify batched rank lookup (`ranks_at_batch`) seeks `idx_revisions_projection_rank_key`
            // per key + PK without scanning `revisions` or sorting in a temp B-tree.
            let mut ranks_batch_plan = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::PROJECTION_RANKS_BATCH_SQLITE_SQL
                ))
                .unwrap();
            let folded_sample = serde_json::to_string(&[
                "vn_1\x1fvk_1\x1ftn_1",
                "vn_2\x1fvk_2\x1ftn_2",
                "vn_3\x1fvk_3\x1ftn_3",
            ])
            .unwrap();
            let ranks_batch_details = ranks_batch_plan
                .query_map(
                    rusqlite::params![
                        scope.space_id.as_str(),
                        scope.incarnation.as_bytes().as_slice(),
                        folded_sample,
                        10_000i64,
                    ],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                ranks_batch_details.contains("idx_revisions_projection_rank_key")
                    && ranks_batch_details
                        .contains("sqlite_autoindex_revisions_1 (space_id=? AND rev_id=?)"),
                "{phase} ranks_at_batch must seek idx_revisions_projection_rank_key and full revisions PK (space_id=?, rev_id=?), got:\n{ranks_batch_details}"
            );
            assert!(
                !ranks_batch_details.contains("SCAN revisions")
                    && !ranks_batch_details.contains("SCAN r")
                    && !ranks_batch_details.contains("AUTOMATIC")
                    && !ranks_batch_details.contains("TEMP B-TREE"),
                "{phase} ranks_at_batch must not scan revisions, build automatic indexes, or use temp B-tree, got:\n{ranks_batch_details}"
            );

            // Verify per-thread redacted & compaction queries use their thread-leading partial indexes.
            let thread_redact_p1 = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
                     FROM chat_entries
                     WHERE space_id = ?1 AND thread_id = ?2
                       AND redacted_at_seq IS NOT NULL AND redacted_at_seq > ?3
                       AND entry_seq < ?4 AND branch_depth < ?5
                     ORDER BY redacted_at_seq ASC, entry_seq ASC
                     LIMIT ?6",
                )
                .unwrap()
                .query_map(
                    rusqlite::params![
                        scope.space_id.as_str(),
                        "th_1",
                        10i64,
                        100i64,
                        50i32,
                        256i64
                    ],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                thread_redact_p1.contains("idx_chat_entries_thread_redacted")
                    && !thread_redact_p1.contains("SCAN chat_entries")
                    && !thread_redact_p1.contains("TEMP B-TREE"),
                "{phase} egress redacted page-1 must use idx_chat_entries_thread_redacted without temp B-tree, got:\n{thread_redact_p1}"
            );
            let thread_redact_p2 = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
                     FROM chat_entries
                     WHERE space_id = ?1 AND thread_id = ?2
                       AND redacted_at_seq IS NOT NULL
                       AND (redacted_at_seq, entry_seq) > (?3, ?4)
                       AND entry_seq < ?5 AND branch_depth < ?6
                     ORDER BY redacted_at_seq ASC, entry_seq ASC
                     LIMIT ?7",
                )
                .unwrap()
                .query_map(
                    rusqlite::params![
                        scope.space_id.as_str(),
                        "th_1",
                        10i64,
                        5i64,
                        100i64,
                        50i32,
                        256i64
                    ],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                thread_redact_p2.contains("idx_chat_entries_thread_redacted")
                    && !thread_redact_p2.contains("SCAN chat_entries")
                    && !thread_redact_p2.contains("TEMP B-TREE"),
                "{phase} egress redacted keyset page must use idx_chat_entries_thread_redacted without temp B-tree, got:\n{thread_redact_p2}"
            );
            let thread_redact_exists = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT EXISTS (SELECT 1 FROM chat_entries
                         WHERE space_id = ?1 AND redacted_at_seq IS NOT NULL AND redacted_at_seq > ?2 AND thread_id = ?3)",
                )
                .unwrap()
                .query_map(rusqlite::params![scope.space_id.as_str(), 10i64, "th_1"], |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                thread_redact_exists.contains("idx_chat_entries_thread_redacted")
                    && !thread_redact_exists.contains("SCAN chat_entries"),
                "{phase} delta redaction EXISTS must use idx_chat_entries_thread_redacted, got:\n{thread_redact_exists}"
            );
            let thread_compact_exists = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT EXISTS (SELECT 1 FROM chat_entries
                         WHERE space_id = ?1 AND thread_id = ?2 AND kind = 'compaction'
                           AND created_space_seq > ?3 AND created_space_seq <= ?4)",
                )
                .unwrap()
                .query_map(
                    rusqlite::params![scope.space_id.as_str(), "th_1", 10i64, 50i64],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                thread_compact_exists.contains("idx_chat_entries_thread_compaction_created")
                    && !thread_compact_exists.contains("SCAN chat_entries"),
                "{phase} delta compaction EXISTS must use idx_chat_entries_thread_compaction_created, got:\n{thread_compact_exists}"
            );

            // Verify all 4 purge rank/overlay DELETEs use their exact indexes on SQLite.
            let purge_ov_view_details = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::PURGE_DEL_OVERLAYS_VIEW_SQLITE_SQL
                ))
                .unwrap()
                .query_map(rusqlite::params![scope.space_id.as_str(), "vn_1"], |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                purge_ov_view_details.contains("SEARCH view_rank_overlays USING INDEX ")
                    && purge_ov_view_details.contains("(space_id=? AND view_note_id=?)")
                    && !purge_ov_view_details.contains("SCAN view_rank_overlays"),
                "{phase} purge view_rank_overlays(view) must seek (space_id, view_note_id) index, got:\n{purge_ov_view_details}"
            );

            let purge_ov_target_details = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::PURGE_DEL_OVERLAYS_TARGET_SQLITE_SQL
                ))
                .unwrap()
                .query_map(rusqlite::params![scope.space_id.as_str(), "tn_1"], |r| {
                    r.get::<_, String>(3)
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                purge_ov_target_details.contains(
                    "SEARCH view_rank_overlays USING INDEX idx_view_rank_overlays_target"
                ) && !purge_ov_target_details.contains("SCAN view_rank_overlays"),
                "{phase} purge view_rank_overlays(target) must seek idx_view_rank_overlays_target, got:\n{purge_ov_target_details}"
            );

            let purge_rk_view_details = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::PURGE_DEL_RANK_REVS_VIEW_SQLITE_SQL
                ))
                .unwrap()
                .query_map(
                    rusqlite::params![
                        scope.space_id.as_str(),
                        scope.incarnation.as_bytes().as_slice(),
                        "vn_1\x1f",
                        "vn_1\x20",
                    ],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                purge_rk_view_details
                    .contains("SEARCH revisions USING INDEX idx_revisions_projection_rank_key")
                    && !purge_rk_view_details.contains("SCAN revisions"),
                "{phase} purge rank revisions(view) must seek idx_revisions_projection_rank_key, got:\n{purge_rk_view_details}"
            );

            let purge_rk_target_details = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::PURGE_DEL_RANK_REVS_TARGET_SQLITE_SQL
                ))
                .unwrap()
                .query_map(
                    rusqlite::params![
                        scope.space_id.as_str(),
                        scope.incarnation.as_bytes().as_slice(),
                        "tn_1",
                    ],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                purge_rk_target_details
                    .contains("SEARCH revisions USING INDEX idx_revisions_projection_rank_target")
                    && !purge_rk_target_details.contains("SCAN revisions"),
                "{phase} purge rank revisions(target) must seek idx_revisions_projection_rank_target, got:\n{purge_rk_target_details}"
            );

            // Verify indexed retirement probes before and after ANALYZE.
            let mut sample_digest = [0u8; 32];
            sample_digest[0..8].copy_from_slice(&398i64.to_be_bytes());
            let pending_ret_details = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::blobs::PENDING_RETIREMENT_FOR_DIGEST_SQLITE_SQL
                ))
                .unwrap()
                .query_map(
                    rusqlite::params![
                        scope.space_id.as_str(),
                        scope.incarnation.as_bytes().as_slice(),
                        &sample_digest[..],
                    ],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                pending_ret_details.contains(
                    "idx_blob_retirement_targets_digest (space_id=? AND content_blake3=?)"
                ) && pending_ret_details.contains("(space_id=? AND retirement_id=?)")
                    && !pending_ret_details.contains("SCAN "),
                "{phase} expected digest and retirement key seeks, got:\n{pending_ret_details}"
            );
            let mut probe = conn
                .prepare(notarium_canonical::blobs::PENDING_RETIREMENT_FOR_DIGEST_SQLITE_SQL)
                .unwrap();
            for (id, expected) in [(398i64, Some("ret_0398")), (1, None)] {
                sample_digest[0..8].copy_from_slice(&id.to_be_bytes());
                let mut rows = probe
                    .query(rusqlite::params![
                        scope.space_id.as_str(),
                        scope.incarnation.as_bytes().as_slice(),
                        &sample_digest[..],
                    ])
                    .unwrap();
                let found = rows
                    .next()
                    .unwrap()
                    .map(|row| row.get::<_, String>(0).unwrap());
                assert_eq!(found.as_deref(), expected, "{phase} digest {id}");
            }
            assert!(probe.get_status(rusqlite::StatementStatus::VmStep) < 500);

            let mut unlink = conn
                .prepare(notarium_canonical::blobs::PENDING_LOCAL_TARGET_SQLITE_SQL)
                .unwrap();
            for (id, retirement, publication, expected) in [
                (394i64, "ret_0394", "pub_0394", true),
                (394, "ret_0101", "pub_0101", false),
                (394, "ret_0394", "pub_0101", false),
                (398, "ret_0398", "pub_0398", false),
                (398, "ret_0201", "ret_0201", false),
            ] {
                sample_digest[0..8].copy_from_slice(&id.to_be_bytes());
                let pending = unlink
                    .query_row(
                        rusqlite::params![
                            scope.space_id.as_str(),
                            scope.incarnation.as_bytes().as_slice(),
                            &sample_digest[..],
                            retirement,
                            publication,
                            0,
                        ],
                        |row| row.get::<_, bool>(0),
                    )
                    .unwrap();
                assert_eq!(
                    pending, expected,
                    "{phase} unlink {retirement} {publication}"
                );
            }
            assert!(unlink.get_status(rusqlite::StatementStatus::VmStep) < 500);

            conn.execute_batch("BEGIN").unwrap();
            let mut finalize = conn
                .prepare(notarium_canonical::blobs::FINALIZE_PUBLICATIONS_SQL)
                .unwrap();
            sample_digest[0..8].copy_from_slice(&398i64.to_be_bytes());
            let updated = finalize
                .execute(rusqlite::params![
                    9999i64,
                    scope.space_id.as_str(),
                    &sample_digest[..],
                    "ret_0398",
                ])
                .unwrap();
            assert_eq!(updated, 1);
            let steps = finalize.get_status(rusqlite::StatementStatus::VmStep);
            assert!(steps < 500, "{phase} finalization used {steps} VM steps");
            conn.execute_batch("ROLLBACK").unwrap();

            let retire_unused_details = conn
                .prepare(&format!(
                    "EXPLAIN QUERY PLAN {}",
                    notarium_canonical::blobs::RETIRE_UNUSED_DIGEST_SQL
                ))
                .unwrap()
                .query_map(
                    rusqlite::params![9999i64, scope.space_id.as_str(), &sample_digest[..]],
                    |r| r.get::<_, String>(3),
                )
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
                .join("\n");
            assert!(
                retire_unused_details.contains("uq_blob_publications_active_digest")
                    && retire_unused_details.contains("idx_blob_publications_digest_state")
                    && !retire_unused_details.contains("SCAN blob_publications"),
                "{phase} RETIRE_UNUSED_DIGEST must probe both partial blob_publications indexes, got:\n{retire_unused_details}"
            );
        }
    }
    runtime.shutdown().await.unwrap();

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(2), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, source) = wide_tree(&store).await;
    // Exercise paged projection_read folder children (> 200 real children -> HEADS_PG) on real PG16!
    let pg_wide_parent = seed_wide_real_parent(&store, &scope, &owner, 205).await;
    let pg_cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let pg_maint = notarium_core::ports::MaintenanceContext {
        authority: notarium_core::ports::ServiceAuthority::admit(
            notarium_core::ports::ServicePurpose::Projection,
        ),
        budget: make_budget(),
    };
    let pg_wide_children = store
        .read_projection_folder_children_at_cut(
            &pg_maint,
            &scope,
            pg_cut,
            std::slice::from_ref(&pg_wide_parent),
            None,
        )
        .await
        .expect("PostgreSQL 16 paged read_projection_folder_children_at_cut (HEADS_PG) must succeed for > 200 children");
    assert_eq!(
        pg_wide_children, sqlite_wide_children,
        "PostgreSQL HEADS_PG and SQLite HEADS_SQLITE must return identical >200 children"
    );
    let mut conn = fixtures.open_raw_pg().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "SET search_path TO {schema}; SET plan_cache_mode=force_generic_plan"
    )))
    .execute(&mut conn)
    .await
    .unwrap();
    let sql = format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {PG_QUERY}");
    let details = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
        .bind(scope.space_id.as_str())
        .bind(source.as_str())
        .bind(255i64)
        .fetch_all(&mut conn)
        .await
        .unwrap()
        .join("\n");
    assert!(
        details.lines().any(|line| line.contains("Index Cond:")
            && line.contains("space_id")
            && line.contains("parent_folder_id")),
        "{details}"
    );
    assert!(!details.contains("Seq Scan on folder_heads"), "{details}");

    // Both checks must stay scoped to the current parent, even with no
    // statistics. A scan of all siblings at every level is quadratic.
    for (locks, query) in [
        (
            true,
            include_str!("../../src/domain/folder_locks.postgres.sql"),
        ),
        (
            false,
            include_str!("../../src/domain/folder_classes.postgres.sql"),
        ),
    ] {
        let explain = format!("EXPLAIN (COSTS OFF) {query}");
        let query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(explain))
            .bind(scope.space_id.as_str())
            .bind(source.as_str());
        let query = if locks {
            query.bind(1_i32)
        } else {
            query.bind(false)
        };
        let plan = query.fetch_all(&mut conn).await.unwrap().join("\n");
        let seeks = |column: &str| {
            plan.lines()
                .any(|line| line.contains("Index Cond:") && line.contains(column))
        };
        assert!(seeks("parent_folder_id = parent.folder_id"), "{plan}");
        if !locks {
            assert!(seeks("parent_folder_id = s.folder_id"), "{plan}");
            assert!(!plan.contains("Seq Scan on note_heads"), "{plan}");
        }
    }

    // Seed rank revisions (with 3-part keys) and view_rank_overlays on PG16,
    // ANALYZE, and verify PG16 EXPLAIN plans for `ranks_at_batch` and all 4 purge DELETEs.
    sqlx::query(sqlx::AssertSqlSafe(
        "INSERT INTO revisions(space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,parent_rev_id,content_blake3,metadata_msgpack,actor_id,agent_run_id,created_at_sec,created_at_nsec)
         SELECT $1, $2, format('rev_rk_%04s', i), 'rank',
                format('vn_%s:vk_%s:tn_%s', i % 50, i % 10, i % 100),
                10000 + i, 10000 + i, NULL, NULL, '\\x80'::bytea, 'act_1', NULL, 1, 0
         FROM generate_series(1, 2000) AS g(i)",
    ))
    .bind(scope.space_id.as_str())
    .bind(scope.incarnation.as_bytes().as_slice())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(
        "INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,head_rev_id,content_blake3,byte_size,lifecycle_state,visibility_mask,settlement_successor_id,created_seq,updated_seq,created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
         SELECT $1, prefix || i, $2, prefix || i, prefix || i, prefix || i, prefix || i, 'user-doc', 'rev_' || prefix || i,
                decode(repeat('ab', 32), 'hex'), 10, 'active', 0, NULL, 100 + i, 100 + i, 1, 0, 1, 0, 'act_1'
         FROM unnest(ARRAY['vn_', 'tn_']) AS p(prefix)
         CROSS JOIN generate_series(1, 500) AS g(i)",
    ))
    .bind(scope.space_id.as_str())
    .bind(source.as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(
        "INSERT INTO view_rank_overlays(space_id,view_note_id,view_key,target_note_id,group_key_msgpack,group_key_hex,sort_rank_lexo,rank_rev_id,placement_revision,placement_actor_id,placement_run_id,updated_seq)
         SELECT $1, format('vn_%s', i), format('vk_%s', i), format('tn_%s', i),
                '\\xc0'::bytea, 'c0', 'a0', format('rv_%s', i), 'rev_p', 'act_1', NULL, 20000 + i
         FROM generate_series(1, 500) AS g(i)",
    ))
    .bind(scope.space_id.as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "ANALYZE revisions; ANALYZE view_rank_overlays",
    ))
    .execute(&mut conn)
    .await
    .unwrap();

    let pg_ranks_batch_sql = format!(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
        notarium_canonical::PROJECTION_RANKS_BATCH_PG_SQL
    );
    let pg_ranks_batch_plan =
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(pg_ranks_batch_sql))
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .bind(vec![
                "vn_1\x1fvk_1\x1ftn_1",
                "vn_2\x1fvk_2\x1ftn_2",
                "vn_3\x1fvk_3\x1ftn_3",
            ])
            .bind(100_000i64)
            .fetch_all(&mut conn)
            .await
            .unwrap()
            .join("\n");
    assert!(
        pg_ranks_batch_plan.contains("idx_revisions_projection_rank_key"),
        "PG16 ranks_at_batch must use idx_revisions_projection_rank_key, got:\n{pg_ranks_batch_plan}"
    );
    assert!(
        !pg_ranks_batch_plan.contains("Seq Scan") && !pg_ranks_batch_plan.contains("Sort"),
        "PG16 ranks_at_batch must avoid Seq Scan and Sort, got:\n{pg_ranks_batch_plan}"
    );

    // Seed multi-thread redacted + compaction chat_entries so PG16 ANALYZE plans
    // per-thread queries against idx_chat_entries_thread_redacted and
    // idx_chat_entries_thread_compaction_created.
    for t in 0..8u8 {
        let th_id = format!("th_plan_{t}");
        sqlx::query(
            "INSERT INTO chat_threads
                (space_id, history_incarnation, thread_id, kind, owner_id, project_folder_id,
                 title, head_leaf_seq, head_rev_id, next_entry_seq, active_run_id,
                 ext_space_tainted_mask, created_seq, updated_seq, created_at_sec,
                 created_at_nsec, updated_at_sec, updated_at_nsec)
             VALUES ($1,$2,$3,'personal','u1',NULL,'Plan',40,'rev_t',41,NULL,0,1,40,1,0,1,0)",
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(&th_id)
        .execute(&mut conn)
        .await
        .unwrap();
        for seq in 1..=40i64 {
            let (kind, inline_text, redacted_at, compacts_through) = if seq > 1 && seq % 5 == 0 {
                ("compaction", Some("summary"), None, Some(seq - 1))
            } else if seq % 4 == 0 {
                ("redacted", None, Some(seq + 100), None)
            } else {
                ("model", Some("body"), None, None)
            };
            let rev = format!("rev_{t}_{seq}");
            sqlx::query(
                "INSERT INTO chat_entries
                    (space_id, thread_id, entry_seq, parent_seq, revision_id, kind, author_id,
                     inline_text, referenced_notes_json, ext_space_tainted, human_origin,
                     is_chain_node, branch_depth, created_space_seq, redacted_at_seq,
                     checkpoint_stale, body_format, compacts_through)
                 VALUES ($1,$2,$3,NULL,$4,$5,'u1',$6,'[]',0,0,0,$7,$8,$9,0,0,$10)",
            )
            .bind(scope.space_id.as_str())
            .bind(&th_id)
            .bind(seq)
            .bind(&rev)
            .bind(kind)
            .bind(inline_text)
            .bind(seq as i32)
            .bind(seq)
            .bind(redacted_at)
            .bind(compacts_through)
            .execute(&mut conn)
            .await
            .unwrap();
        }
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe("ANALYZE chat_entries"))
        .execute(&mut conn)
        .await
        .unwrap();
    let pg_redact_p1 = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF)
         SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
         FROM chat_entries
         WHERE space_id = $1 AND thread_id = $2
           AND redacted_at_seq IS NOT NULL AND redacted_at_seq > $3
           AND entry_seq < $4 AND branch_depth < $5
         ORDER BY redacted_at_seq ASC, entry_seq ASC
         LIMIT $6",
    ))
    .bind(scope.space_id.as_str())
    .bind("th_plan_0")
    .bind(110i64)
    .bind(35i64)
    .bind(35i32)
    .bind(256i64)
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    assert!(
        pg_redact_p1.contains("idx_chat_entries_thread_redacted")
            && !pg_redact_p1.contains("Seq Scan"),
        "PG16 egress redacted page-1 must use idx_chat_entries_thread_redacted without Seq Scan, got:\n{pg_redact_p1}"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe("BEGIN"))
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe("SET LOCAL enable_bitmapscan = off"))
        .execute(&mut conn)
        .await
        .unwrap();
    let pg_redact_ordered = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF)
         SELECT entry_seq, CAST(branch_depth AS INTEGER), redacted_at_seq
         FROM chat_entries
         WHERE space_id = $1 AND thread_id = $2
           AND redacted_at_seq IS NOT NULL
           AND (redacted_at_seq, entry_seq) > ($3, $4)
           AND entry_seq < $5 AND branch_depth < $6
         ORDER BY redacted_at_seq ASC, entry_seq ASC
         LIMIT 2",
    ))
    .bind(scope.space_id.as_str())
    .bind("th_plan_0")
    .bind(110i64)
    .bind(1i64)
    .bind(35i64)
    .bind(35i32)
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    sqlx::raw_sql(sqlx::AssertSqlSafe("ROLLBACK"))
        .execute(&mut conn)
        .await
        .unwrap();
    assert!(
        pg_redact_ordered.contains("Index Scan using idx_chat_entries_thread_redacted")
            && !pg_redact_ordered.contains("Seq Scan")
            && !pg_redact_ordered.contains("Sort"),
        "PG16 ordered scan over idx_chat_entries_thread_redacted must support Sort-free Index Scan, got:\n{pg_redact_ordered}"
    );
    let pg_redact_exists = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF)
         SELECT EXISTS (SELECT 1 FROM chat_entries
             WHERE space_id = $1 AND redacted_at_seq IS NOT NULL AND redacted_at_seq > $2 AND thread_id = $3)",
    ))
    .bind(scope.space_id.as_str())
    .bind(110i64)
    .bind("th_plan_0")
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    assert!(
        pg_redact_exists.contains("idx_chat_entries_thread_redacted")
            && !pg_redact_exists.contains("Seq Scan"),
        "PG16 delta redaction EXISTS must use idx_chat_entries_thread_redacted without Seq Scan, got:\n{pg_redact_exists}"
    );
    let pg_compact_exists = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF)
         SELECT EXISTS (SELECT 1 FROM chat_entries
             WHERE space_id = $1 AND thread_id = $2 AND kind = 'compaction'
               AND created_space_seq > $3 AND created_space_seq <= $4)",
    ))
    .bind(scope.space_id.as_str())
    .bind("th_plan_0")
    .bind(5i64)
    .bind(30i64)
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    assert!(
        pg_compact_exists.contains("idx_chat_entries_thread_compaction_created")
            && !pg_compact_exists.contains("Seq Scan"),
        "PG16 delta compaction EXISTS must use idx_chat_entries_thread_compaction_created without Seq Scan, got:\n{pg_compact_exists}"
    );

    // Run all 4 PG16 purge DELETE EXPLAIN (ANALYZE) checks inside a rolled-back transaction.
    sqlx::raw_sql(sqlx::AssertSqlSafe("BEGIN"))
        .execute(&mut conn)
        .await
        .unwrap();
    let pg_purge_ov_view = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
        notarium_canonical::PURGE_DEL_OVERLAYS_VIEW_PG_SQL
    )))
    .bind(scope.space_id.as_str())
    .bind("vn_1")
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    assert!(
        !pg_purge_ov_view.contains("Seq Scan") && pg_purge_ov_view.contains("Index"),
        "PG16 purge view_rank_overlays(view) must use PK index without Seq Scan, got:\n{pg_purge_ov_view}"
    );

    let pg_purge_ov_target = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
        notarium_canonical::PURGE_DEL_OVERLAYS_TARGET_PG_SQL
    )))
    .bind(scope.space_id.as_str())
    .bind("tn_2")
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    assert!(
        !pg_purge_ov_target.contains("Seq Scan")
            && pg_purge_ov_target.contains("idx_view_rank_overlays_target"),
        "PG16 purge view_rank_overlays(target) must use idx_view_rank_overlays_target, got:\n{pg_purge_ov_target}"
    );

    let pg_purge_rk_view = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
        notarium_canonical::PURGE_DEL_RANK_REVS_VIEW_PG_SQL
    )))
    .bind(scope.space_id.as_str())
    .bind(scope.incarnation.as_bytes().as_slice())
    .bind("vn_1\x1f")
    .bind("vn_1\x20")
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    assert!(
        !pg_purge_rk_view.contains("Seq Scan")
            && pg_purge_rk_view.contains("idx_revisions_projection_rank_key"),
        "PG16 purge rank revisions(view) must use idx_revisions_projection_rank_key, got:\n{pg_purge_rk_view}"
    );

    let pg_purge_rk_target = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
        notarium_canonical::PURGE_DEL_RANK_REVS_TARGET_PG_SQL
    )))
    .bind(scope.space_id.as_str())
    .bind(scope.incarnation.as_bytes().as_slice())
    .bind("tn_2")
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    assert!(
        !pg_purge_rk_target.contains("Seq Scan")
            && pg_purge_rk_target.contains("idx_revisions_projection_rank_target"),
        "PG16 purge rank revisions(target) must use idx_revisions_projection_rank_target, got:\n{pg_purge_rk_target}"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe("ROLLBACK"))
        .execute(&mut conn)
        .await
        .unwrap();

    // Seed blob tables on PG16 and verify pending_retirement_for_digest + RETIRE_UNUSED_DIGEST plans.
    sqlx::query(sqlx::AssertSqlSafe(
        "INSERT INTO blob_catalog(space_id,content_blake3,raw_size,compressed_size,ref_count,current_publication_id,admission_state,blob_state,touched_at_ms)
         SELECT $1, decode(lpad(to_hex(i), 64, '0'), 'hex'), 10, 10, 0, NULL,
                CASE WHEN i <= 750 THEN 'open' ELSE 'retiring' END, 'staging', 1000 + i
         FROM generate_series(1, 1500) AS g(i)",
    ))
    .bind(scope.space_id.as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(
        "INSERT INTO blob_publications(space_id,publication_id,content_blake3,owner_epoch,codec,state,manifest_sealed,part_count,raw_size,compressed_size,created_at_ms,updated_at_ms)
         SELECT $1, format('pub_%04s', i), decode(lpad(to_hex(i), 64, '0'), 'hex'), 1, 'local_zstd_v1',
                CASE i % 4 WHEN 0 THEN 'active' WHEN 1 THEN 'staging' WHEN 2 THEN 'retiring' ELSE 'retired' END,
                1, 1, 10, 10, 1000 + i, 1000 + i
         FROM generate_series(1, 1500) AS g(i)",
    ))
    .bind(scope.space_id.as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(
        "INSERT INTO blob_retirements(space_id,retirement_id,history_incarnation,owner_epoch,reason,purge_id,status,created_at_ms,completed_at_ms)
         SELECT $1, format('ret_%04s', i), $2, 1, 'gc', NULL,
                CASE WHEN i <= 750 THEN 'completed' ELSE 'pending' END,
                1000 + i,
                CASE WHEN i <= 750 THEN 2000 + i ELSE NULL END
         FROM generate_series(1, 1500) AS g(i)",
    ))
    .bind(scope.space_id.as_str())
    .bind(scope.incarnation.as_bytes().as_slice())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(
        "INSERT INTO blob_retirement_targets(space_id,retirement_id,publication_id,part_index,content_blake3,codec,physical_key,marker_verified,data_version_ids_json,versions_deleted,target_completed)
         SELECT $1, format('ret_%04s', i), format(CASE WHEN i = 751 THEN 'ret_%04s' ELSE 'pub_%04s' END, i), 0,
                decode(lpad(to_hex(CASE WHEN i < 750 THEN 1 WHEN i IN (750,751) THEN 1498 ELSE i END), 64, '0'), 'hex'),
                'local_zstd_v1', 'k', done, NULL, done, done
         FROM (SELECT i, (i <= 750 OR i = 1498)::int AS done FROM generate_series(1, 1500) AS g(i)) AS targets",
    ))
    .bind(scope.space_id.as_str())
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(
        "ANALYZE blob_catalog; ANALYZE blob_publications; ANALYZE blob_retirements; ANALYZE blob_retirement_targets",
    ))
    .execute(&mut conn)
    .await
    .unwrap();

    let mut pg_sample_digest = [0u8; 32];
    pg_sample_digest[24..32].copy_from_slice(&1498i64.to_be_bytes());
    let pg_pending_ret = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
        notarium_canonical::blobs::PENDING_RETIREMENT_FOR_DIGEST_POSTGRES_SQL
    )))
    .bind(scope.space_id.as_str())
    .bind(scope.incarnation.as_bytes().as_slice())
    .bind(&pg_sample_digest[..])
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    assert!(
        pg_pending_ret.contains("idx_blob_retirement_targets_digest")
            && (pg_pending_ret.contains("blob_retirements_pkey")
                || pg_pending_ret.contains("idx_blob_retirements_recovery"))
            && pg_pending_ret.lines().any(|line| {
                line.contains("Index Cond:")
                    && line.contains("space_id")
                    && line.contains("retirement_id")
            })
            && !pg_pending_ret.contains("never executed")
            && !pg_pending_ret.contains("Seq Scan"),
        "PG16 expected digest and retirement key seeks, got:\n{pg_pending_ret}"
    );
    for (id, expected) in [(1498i64, Some("ret_1498")), (1, None)] {
        pg_sample_digest[24..32].copy_from_slice(&id.to_be_bytes());
        let found = sqlx::query_scalar::<_, String>(
            notarium_canonical::blobs::PENDING_RETIREMENT_FOR_DIGEST_POSTGRES_SQL,
        )
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind(&pg_sample_digest[..])
        .fetch_optional(&mut conn)
        .await
        .unwrap();
        assert_eq!(found.as_deref(), expected, "PG16 digest {id}");
    }

    sqlx::raw_sql(sqlx::AssertSqlSafe("BEGIN"))
        .execute(&mut conn)
        .await
        .unwrap();
    let pg_retire_unused = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
        notarium_canonical::blobs::RETIRE_UNUSED_DIGEST_SQL
    )))
    .bind(9999i64)
    .bind(scope.space_id.as_str())
    .bind(&pg_sample_digest[..])
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    pg_sample_digest[24..32].copy_from_slice(&1498i64.to_be_bytes());
    let pg_finalize = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
        notarium_canonical::blobs::FINALIZE_PUBLICATIONS_SQL
    )))
    .bind(9999i64)
    .bind(scope.space_id.as_str())
    .bind(&pg_sample_digest[..])
    .bind("ret_1498")
    .fetch_all(&mut conn)
    .await
    .unwrap()
    .join("\n");
    sqlx::raw_sql(sqlx::AssertSqlSafe("ROLLBACK"))
        .execute(&mut conn)
        .await
        .unwrap();
    assert!(
        pg_finalize.contains("idx_blob_publications_digest_state")
            && !pg_finalize.contains("never executed")
            && !pg_finalize.contains("Seq Scan"),
        "PG16 finalization must seek the retiring publication, got:\n{pg_finalize}"
    );
    assert!(
        pg_retire_unused.contains("uq_blob_publications_active_digest")
            && pg_retire_unused.contains("idx_blob_publications_digest_state")
            && !pg_retire_unused.contains("Seq Scan"),
        "PG16 RETIRE_UNUSED_DIGEST must use both partial blob_publications indexes without Seq Scan, got:\n{pg_retire_unused}"
    );

    // Keep just the last retirement pending. Probe the generic plan with
    // the previous distribution's statistics and again after ANALYZE.
    sqlx::query(
        "UPDATE blob_retirements SET status='completed', completed_at_ms=5000
         WHERE status='pending' AND retirement_id <> 'ret_1500'",
    )
    .execute(&mut conn)
    .await
    .unwrap();
    for analyzed in [false, true] {
        if analyzed {
            sqlx::query("ANALYZE blob_retirements")
                .execute(&mut conn)
                .await
                .unwrap();
        }
        let plan = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {}",
            notarium_canonical::domain::purge::PG_RETIREMENT_PAGE
        )))
        .bind(scope.space_id.as_str())
        .bind(scope.incarnation.as_bytes().as_slice())
        .bind("")
        .bind(2_i64)
        .bind(false)
        .fetch_all(&mut conn)
        .await
        .unwrap()
        .join("\n");
        assert!(
            plan.contains("idx_blob_retirements_recovery")
                && plan.lines().any(|line| line.contains("Index Cond:")
                    && line.contains("space_id =")
                    && line.contains("retirement_id >")),
            "PG16 retirement recovery, analyzed={analyzed}:\n{plan}"
        );
    }

    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}
