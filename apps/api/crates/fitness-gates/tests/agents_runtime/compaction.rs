use std::time::Duration;

use notarium_agents::chats::{AgentRunSupervisor, ChatRunOptions, ExclusiveDataRoot, StartChatRun};
use notarium_core::{auth::SpaceKind, classes::DocClass};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};

use super::{
    runtime_ability_cases::{
        approve_disclosure, loopback_provider_with_limits, read_request, send_ollama,
    },
    *,
};

#[tokio::test]
async fn sqlite_compaction_preserves_recent_context() {
    let _fixture = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise(false)).await;
}

#[tokio::test]
async fn postgres_compaction_preserves_recent_context() {
    let _fixture = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise(true)).await;
}

async fn exercise(pg: bool) {
    let fixture = Box::pin(RuntimeFixture::open_named(pg, "agents_compaction")).await;
    let personal = fixture
        .control
        .list_spaces(
            fixture.human.clone(),
            ControlPageRequest::new(4, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|access| access.space.kind == SpaceKind::Personal)
        .expect("the fixture owner has a Personal Space");
    let ctx = SpaceContext::new(fixture.human.auth().clone(), personal.history, budget()).unwrap();
    Box::pin(compact_prefix_preserving_recent_context(&fixture, &ctx)).await;
    Box::pin(long_branch_compaction_prefix_stays_within_snapshot_budget(
        &fixture, &ctx, pg,
    ))
    .await;
    fixture.close().await;
}

async fn long_branch_compaction_prefix_stays_within_snapshot_budget(
    fixture: &RuntimeFixture,
    personal: &SpaceContext,
    pg: bool,
) {
    let scope = personal.scope();
    let actor = fixture.human.auth().principal();
    let thread = ChatThreadId::from_bytes([139; 16]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([139; 16]),
                    hash: ContentDigest::from_bytes([139; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Long branch compaction".into(),
                },
            },
        )
        .await
        .unwrap();

    const TOTAL: u64 = 25_600;
    let insert_sql = if pg {
        format!(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                checkpoint_stale, human_origin, body_format, compacts_through
            )
            SELECT '{space}', '{thread}', g, CASE WHEN g = 1 THEN NULL ELSE g - 1 END,
                   'rev_' || lpad(to_hex(g), 32, '0'), 'human',
                   NULL, '{actor}', NULL, 'msg-' || g::text, NULL,
                   '[]', 0, 1, g - 1,
                   CASE WHEN g > 16 THEN g - 16 ELSE NULL END,
                   CASE WHEN g > 256 THEN g - 256 ELSE NULL END,
                   1, NULL, 0, 1, 0, NULL
            FROM generate_series(1, {TOTAL}) AS g",
            space = scope.space_id.as_str(),
            thread = thread.as_str(),
            actor = actor.as_str(),
        )
    } else {
        format!(
            "WITH RECURSIVE seq(g) AS (
                SELECT 1
                UNION ALL
                SELECT g + 1 FROM seq WHERE g < {TOTAL}
            )
            INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                checkpoint_stale, human_origin, body_format, compacts_through
            )
            SELECT '{space}', '{thread}', g, CASE WHEN g = 1 THEN NULL ELSE g - 1 END,
                   'rev_' || printf('%032x', g), 'human',
                   NULL, '{actor}', NULL, 'msg-' || g, NULL,
                   '[]', 0, 1, g - 1,
                   CASE WHEN g > 16 THEN g - 16 ELSE NULL END,
                   CASE WHEN g > 256 THEN g - 256 ELSE NULL END,
                   1, NULL, 0, 1, 0, NULL
            FROM seq",
            space = scope.space_id.as_str(),
            thread = thread.as_str(),
            actor = actor.as_str(),
        )
    };
    let inserted = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&insert_sql)
        .await
        .unwrap();
    assert_eq!(inserted, TOTAL);
    fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_threads SET head_leaf_seq={TOTAL} WHERE space_id='{}' AND thread_id='{}'",
            scope.space_id.as_str(),
            thread.as_str(),
        ))
        .await
        .unwrap();

    let prefix = fixture
        .canonical
        .read_chat_compaction_prefix(
            personal.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: ThreadEntrySeq::new(TOTAL).unwrap(),
                before: None,
                after: None,
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .expect("25,600-entry thread must resolve oldest compaction prefix within snapshot budget");
    assert!(prefix.has_tail);
    assert_eq!(prefix.branch.entries.len(), 200);
    assert_eq!(
        prefix.branch.entries[0].seq,
        ThreadEntrySeq::new(1).unwrap()
    );
    assert_eq!(
        prefix.branch.entries[199].seq,
        ThreadEntrySeq::new(200).unwrap()
    );

    // 40 live compaction checkpoints on a sibling chain at 40 DISTINCT depths
    // (exceeding the legacy 32-probe cap) while the 25,600-entry main branch has
    // NO checkpoint yet must stay on the batched skip-list path instead of falling
    // back to an unbounded full-branch scan.
    let distinct_sibling_sql = if pg {
        format!(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                checkpoint_stale, human_origin, body_format, compacts_through
            )
            SELECT '{space}', '{thread}', 26000 + g,
                   CASE WHEN g = 1 THEN 1 ELSE 26000 + g - 1 END,
                   'rev_' || lpad(to_hex(26000 + g), 32, '0'), 'compaction',
                   NULL, '{actor}', NULL, 'distinct sibling cp ' || g::text, NULL,
                   '[]', 0, 1, g,
                   CASE WHEN g > 16 THEN 26000 + g - 16 WHEN g = 16 THEN 1 ELSE NULL END,
                   NULL, 1, NULL, 0, 0, 0, 1
            FROM generate_series(1, 40) AS g",
            space = scope.space_id.as_str(),
            thread = thread.as_str(),
            actor = actor.as_str(),
        )
    } else {
        format!(
            "WITH RECURSIVE seq(g) AS (
                SELECT 1
                UNION ALL
                SELECT g + 1 FROM seq WHERE g < 40
            )
            INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                checkpoint_stale, human_origin, body_format, compacts_through
            )
            SELECT '{space}', '{thread}', 26000 + g,
                   CASE WHEN g = 1 THEN 1 ELSE 26000 + g - 1 END,
                   'rev_' || printf('%032x', 26000 + g), 'compaction',
                   NULL, '{actor}', NULL, 'distinct sibling cp ' || g, NULL,
                   '[]', 0, 1, g,
                   CASE WHEN g > 16 THEN 26000 + g - 16 WHEN g = 16 THEN 1 ELSE NULL END,
                   NULL, 1, NULL, 0, 0, 0, 1
            FROM seq",
            space = scope.space_id.as_str(),
            thread = thread.as_str(),
            actor = actor.as_str(),
        )
    };
    assert_eq!(
        fixture
            .canonical
            .execute_diagnostic_write_sql_for_test(&distinct_sibling_sql)
            .await
            .unwrap(),
        40
    );
    // Append a new main-branch leaf AFTER `26040` (child of `25600`, depth `25600`)
    // so all 40 sibling checkpoints (`26001..=26040`) satisfy `entry_seq <= leaf`
    // and are genuinely probed by the batched skip-list path instead of filtered out.
    const EXTENDED_LEAF: u64 = 26_041;
    let leaf_sql = format!(
        "INSERT INTO chat_entries(
            space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
            tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
            referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
            anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
            checkpoint_stale, human_origin, body_format, compacts_through
        ) VALUES (
            '{space}', '{thread}', {EXTENDED_LEAF}, {TOTAL},
            'rev_000000000000000000000000000065b9', 'human',
            NULL, '{actor}', NULL, 'msg-26041', NULL,
            '[]', 0, 1, {TOTAL},
            25585, 25345, 1, NULL, 0, 1, 0, NULL
        )",
        space = scope.space_id.as_str(),
        thread = thread.as_str(),
        actor = actor.as_str(),
    );
    assert_eq!(
        fixture
            .canonical
            .execute_diagnostic_write_sql_for_test(&leaf_sql)
            .await
            .unwrap(),
        1
    );
    fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_threads SET head_leaf_seq={EXTENDED_LEAF} WHERE space_id='{}' AND thread_id='{}'",
            scope.space_id.as_str(),
            thread.as_str(),
        ))
        .await
        .unwrap();
    let uncompacted_with_distinct_siblings = fixture
        .canonical
        .read_chat_compaction_prefix(
            personal.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: ThreadEntrySeq::new(EXTENDED_LEAF).unwrap(),
                before: None,
                after: None,
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .expect("40 distinct-depth sibling checkpoints must stay on batched fast path");
    assert!(uncompacted_with_distinct_siblings.has_tail);
    assert_eq!(uncompacted_with_distinct_siblings.branch.entries.len(), 200);
    assert_eq!(
        uncompacted_with_distinct_siblings.branch.entries[0].seq,
        ThreadEntrySeq::new(1).unwrap()
    );
    assert_eq!(
        uncompacted_with_distinct_siblings.branch.entries[199].seq,
        ThreadEntrySeq::new(200).unwrap()
    );

    // Place a prefix compaction checkpoint at seq 25,500 covering through seq 200,
    // and verify the second pass resumes accurately at seq 201..=399.
    let updated = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_entries SET kind='compaction', human_origin=0, compacts_through=200 WHERE space_id='{}' AND thread_id='{}' AND entry_seq=25500",
            scope.space_id.as_str(),
            thread.as_str(),
        ))
        .await
        .unwrap();
    assert_eq!(updated, 1);

    let after_cp = fixture
        .canonical
        .read_chat_compaction_prefix(
            personal.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: ThreadEntrySeq::new(EXTENDED_LEAF).unwrap(),
                before: None,
                after: None,
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .expect("prefix scan with compacts_through must succeed within snapshot budget");
    assert!(after_cp.has_tail);
    assert_eq!(after_cp.branch.entries.len(), 200);
    assert_eq!(
        after_cp.branch.entries[0].seq,
        ThreadEntrySeq::new(25_500).unwrap()
    );
    assert_eq!(after_cp.branch.entries[0].kind, ChatEntryKind::Compaction);
    assert_eq!(
        after_cp.branch.entries[1].seq,
        ThreadEntrySeq::new(201).unwrap()
    );
    assert_eq!(
        after_cp.branch.entries[199].seq,
        ThreadEntrySeq::new(399).unwrap()
    );

    // 65+ live compaction checkpoints on the same branch must keep using the
    // keyset-paged skip-list path instead of falling back to a full-branch scan.
    let marked_65 = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_entries SET kind='compaction', human_origin=0, compacts_through=400 \
             WHERE space_id='{}' AND thread_id='{}' \
               AND entry_seq BETWEEN 24800 AND 25440 AND (entry_seq % 10) = 0",
            scope.space_id.as_str(),
            thread.as_str(),
        ))
        .await
        .unwrap();
    assert_eq!(marked_65, 65);
    let updated_latest = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_entries SET compacts_through=400 \
             WHERE space_id='{}' AND thread_id='{}' AND entry_seq=25500",
            scope.space_id.as_str(),
            thread.as_str(),
        ))
        .await
        .unwrap();
    assert_eq!(updated_latest, 1);

    let after_66_cps = fixture
        .canonical
        .read_chat_compaction_prefix(
            personal.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: ThreadEntrySeq::new(EXTENDED_LEAF).unwrap(),
                before: None,
                after: None,
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .expect("66 live compaction checkpoints must stay on the fast skip-list path");
    assert!(after_66_cps.has_tail);
    assert_eq!(after_66_cps.branch.entries.len(), 200);
    assert_eq!(
        after_66_cps.branch.entries[0].seq,
        ThreadEntrySeq::new(25_500).unwrap()
    );
    assert_eq!(
        after_66_cps.branch.entries[0].kind,
        ChatEntryKind::Compaction
    );
    assert_eq!(
        after_66_cps.branch.entries[1].seq,
        ThreadEntrySeq::new(401).unwrap()
    );
    assert_eq!(
        after_66_cps.branch.entries[199].seq,
        ThreadEntrySeq::new(599).unwrap()
    );

    // 65 newer live compaction checkpoints on a sibling branch must force keyset
    // pagination past page 1 (`cursor_max = last_seq - 1`) and still match ancestor 25,500.
    let sibling_sql = if pg {
        format!(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                checkpoint_stale, human_origin, body_format, compacts_through
            )
            SELECT '{space}', '{thread}', g, 1, 'rev_' || lpad(to_hex(g), 32, '0'), 'compaction',
                   NULL, '{actor}', NULL, 'sibling cp', NULL,
                   '[]', 0, 1, 1,
                   NULL, NULL, 1, NULL, 0, 0, 0, 1
            FROM generate_series(25601, 25665) AS g",
            space = scope.space_id.as_str(),
            thread = thread.as_str(),
            actor = actor.as_str(),
        )
    } else {
        format!(
            "WITH RECURSIVE seq(g) AS (
                SELECT 25601
                UNION ALL
                SELECT g + 1 FROM seq WHERE g < 25665
            )
            INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                checkpoint_stale, human_origin, body_format, compacts_through
            )
            SELECT '{space}', '{thread}', g, 1, 'rev_' || printf('%032x', g), 'compaction',
                   NULL, '{actor}', NULL, 'sibling cp', NULL,
                   '[]', 0, 1, 1,
                   NULL, NULL, 1, NULL, 0, 0, 0, 1
            FROM seq",
            space = scope.space_id.as_str(),
            thread = thread.as_str(),
            actor = actor.as_str(),
        )
    };
    assert_eq!(
        fixture
            .canonical
            .execute_diagnostic_write_sql_for_test(&sibling_sql)
            .await
            .unwrap(),
        65
    );
    let new_leaf_sql = if pg {
        format!(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                checkpoint_stale, human_origin, body_format, compacts_through
            )
            VALUES ('{space}', '{thread}', 25666, 25600, 'rev_' || lpad(to_hex(25666), 32, '0'), 'human',
                    NULL, '{actor}', NULL, 'main leaf after siblings', NULL,
                    '[]', 0, 1, 25600, 25585, 25345, 1, NULL, 0, 1, 0, NULL)",
            space = scope.space_id.as_str(),
            thread = thread.as_str(),
            actor = actor.as_str(),
        )
    } else {
        format!(
            "INSERT INTO chat_entries(
                space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                checkpoint_stale, human_origin, body_format, compacts_through
            )
            VALUES ('{space}', '{thread}', 25666, 25600, 'rev_' || printf('%032x', 25666), 'human',
                    NULL, '{actor}', NULL, 'main leaf after siblings', NULL,
                    '[]', 0, 1, 25600, 25585, 25345, 1, NULL, 0, 1, 0, NULL)",
            space = scope.space_id.as_str(),
            thread = thread.as_str(),
            actor = actor.as_str(),
        )
    };
    assert_eq!(
        fixture
            .canonical
            .execute_diagnostic_write_sql_for_test(&new_leaf_sql)
            .await
            .unwrap(),
        1
    );
    fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_threads SET head_leaf_seq=25666, next_entry_seq=25667 WHERE space_id='{}' AND thread_id='{}'",
            scope.space_id.as_str(),
            thread.as_str(),
        ))
        .await
        .unwrap();
    let after_sibling_page = fixture
        .canonical
        .read_chat_compaction_prefix(
            personal.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: ThreadEntrySeq::new(25_666).unwrap(),
                before: None,
                after: None,
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .expect(
            "keyset pagination must cross page 1 of 65 sibling checkpoints to find ancestor 25,500",
        );
    assert!(after_sibling_page.has_tail);
    assert_eq!(after_sibling_page.branch.entries.len(), 200);
    assert_eq!(
        after_sibling_page.branch.entries[0].seq,
        ThreadEntrySeq::new(25_500).unwrap()
    );
    assert_eq!(
        after_sibling_page.branch.entries[1].seq,
        ThreadEntrySeq::new(401).unwrap()
    );
    assert_eq!(
        after_sibling_page.branch.entries[199].seq,
        ThreadEntrySeq::new(599).unwrap()
    );

    // Byte-bounded hydration truncation must keep entries[0] (the compaction
    // checkpoint whose seq 25,500 is greater than the truncated tail seqs 401..450).
    // Stage one real 240 KiB CAS blob via `submit_user_chat_input` and point
    // 50 tail entries (12 MiB > 9 MiB hydration cap) at it.
    let SubmitUserChatOutcome::Appended(blob_entry) = fixture
        .canonical
        .submit_user_chat_input(
            personal.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xC8; 16]),
                    hash: ContentDigest::from_bytes([0xC8; 32]),
                },
                id: PendingInputId::from_bytes([0xC9; 16]),
                thread: thread.clone(),
                expected_leaf: ThreadEntrySeq::new(25_666).unwrap(),
                body: "a".repeat(240 * 1024),
                mentions_agent: false,
            },
        )
        .await
        .expect("staging 240 KiB chat blob entry must succeed")
    else {
        panic!("expected blob entry to append directly");
    };
    let blob_seq = blob_entry.value.seq;
    let inflate_sql = format!(
        "UPDATE chat_entries \
         SET inline_text = NULL, \
             payload_blake3 = ( \
                 SELECT payload_blake3 FROM chat_entries \
                 WHERE space_id = '{space}' AND thread_id = '{thread}' AND entry_seq = {blob_seq} \
             ) \
         WHERE space_id = '{space}' AND thread_id = '{thread}' AND entry_seq BETWEEN 401 AND 450",
        space = scope.space_id.as_str(),
        thread = thread.as_str(),
        blob_seq = blob_seq.get(),
    );
    assert_eq!(
        fixture
            .canonical
            .execute_diagnostic_write_sql_for_test(&inflate_sql)
            .await
            .unwrap(),
        50
    );
    let truncated_prefix = fixture
        .canonical
        .read_chat_compaction_prefix(
            personal.clone(),
            ChatRead {
                thread,
                leaf: blob_seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .expect("byte-bounded prefix hydration must succeed with compaction checkpoint intact");
    assert!(truncated_prefix.has_tail);
    assert!(
        truncated_prefix.branch.entries.len() < 200 && truncated_prefix.branch.entries.len() >= 3,
        "expected byte-bounded truncation below 200 entries, got {}",
        truncated_prefix.branch.entries.len()
    );
    assert_eq!(
        truncated_prefix.branch.entries[0].seq,
        ThreadEntrySeq::new(25_500).unwrap(),
        "truncation must preserve entries[0] compaction checkpoint even when cp.seq > tail seq"
    );
    assert_eq!(
        truncated_prefix.branch.entries[0].kind,
        ChatEntryKind::Compaction
    );
    assert_eq!(
        truncated_prefix.branch.entries[1].seq,
        ThreadEntrySeq::new(401).unwrap()
    );
    assert_eq!(
        truncated_prefix.contents.len(),
        truncated_prefix.branch.entries.len()
    );
}

async fn compact_prefix_preserving_recent_context(
    fixture: &RuntimeFixture,
    personal: &SpaceContext,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider =
        loopback_provider_with_limits(fixture, &fixture.human, &listener, 132, false, 2048, 256)
            .await;
    let scope = personal.scope();
    let actor = fixture.human.auth().principal();
    approve_disclosure(
        fixture,
        &fixture.human,
        &provider,
        134,
        ProviderAttachmentTarget::Personal {
            owner: actor.clone(),
            space: scope.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Profile].into(),
    )
    .await;

    let thread = ChatThreadId::from_bytes([132; 16]);
    let identity = |ordinal: u8| {
        let mut key = [132; 16];
        key[15] = ordinal;
        CommandIdentity {
            scope: scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes(key),
            hash: ContentDigest::from_bytes([ordinal; 32]),
        }
    };
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: identity(0),
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Bounded history".into(),
                },
            },
        )
        .await
        .unwrap();
    let mut entries = Vec::new();
    let mut leaf = ThreadEntrySeq::ZERO;
    let mut legacy_empty = None;
    for ordinal in 1..=10 {
        let label = format!("ordered segment {ordinal}");
        let body = if ordinal == 2 {
            label.clone()
        } else {
            format!("{label} {}", "a".repeat(900 - label.len() - 1))
        };
        let SubmitUserChatOutcome::Appended(entry) = fixture
            .canonical
            .submit_user_chat_input(
                personal.clone(),
                SubmitUserChatInput {
                    identity: identity(ordinal),
                    id: PendingInputId::from_bytes([ordinal + 131; 16]),
                    thread: thread.clone(),
                    expected_leaf: leaf,
                    body,
                    mentions_agent: false,
                },
            )
            .await
            .unwrap()
        else {
            panic!("fixture input was not appended");
        };
        leaf = entry.value.seq;
        entries.push((leaf, label));
        if ordinal == 2 {
            // Recreate the inline representation written by older admissions.
            let changed = fixture.canonical.execute_diagnostic_write_sql_for_test(&format!(
                "UPDATE chat_entries SET inline_text='' WHERE space_id='{}' AND thread_id='{thread}' AND entry_seq={}",
                scope.space_id, leaf.get()
            )).await.unwrap();
            assert_eq!(changed, 1);
            legacy_empty = Some(leaf);
        }
        if ordinal == 1 {
            // Redact the opening human message BEFORE the subsequent model/tool
            // turns are generated so those turns were never derived from it.
            let before_tool_group = wait_for_idle(fixture, personal, &thread).await;
            let independent_redaction = fixture
                .canonical
                .redact_chat_entry(
                    personal.clone(),
                    Mutation {
                        identity: identity(11),
                        preconditions: Preconditions::default(),
                        input: RedactChatEntry {
                            thread: thread.clone(),
                            entry: entries[0].0,
                            expected_thread_revision: before_tool_group.revision,
                        },
                    },
                )
                .await
                .unwrap();
            assert!(independent_redaction.value.invalidated_contexts.is_empty());
            let interrupted =
                interrupted_tool_group(fixture, personal, &thread, leaf, &identity).await;
            leaf = interrupted.last().unwrap().0;
            entries.extend(interrupted);
        }
    }
    let legacy_empty = legacy_empty.unwrap();
    let live_entries: Vec<_> = entries[1..]
        .iter()
        .filter(|(seq, _)| *seq != legacy_empty)
        .cloned()
        .collect();
    let prefix = fixture
        .canonical
        .read_chat_compaction_prefix(
            personal.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf,
                before: None,
                after: None,
                max_entries: PageLimit::new(5).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(prefix.has_tail);
    assert_eq!(prefix.contents.len(), 5);
    assert!(prefix.contents.iter().all(|item| item.seq != legacy_empty));

    let supervisor = AgentRunSupervisor::new_local(
        provider.registry,
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let request = |expected_leaf| StartChatRun {
        scope: scope.clone(),
        thread: thread.clone(),
        expected_leaf,
        options: ChatRunOptions {
            provider: Some(provider.resource.id.clone()),
            model: Some(provider.model.clone()),
            limits: RunLimits {
                max_steps: 4,
                max_tokens: 20_000,
                timeout_ms: 30_000,
            },
            ..ChatRunOptions::default()
        },
    };
    supervisor
        .start(fixture.human.clone(), request(leaf))
        .await
        .unwrap();
    let (mut socket, summary) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let summary_messages = summary["messages"].as_array().unwrap();
    assert!(
        summary_messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("older conversation prefix")
    );
    let shown: Vec<_> = summary_messages[1..]
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    let calls = summary_messages[1]["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["function"]["name"], "get_note");
    assert_eq!(summary_messages[2]["role"], "tool");
    assert_eq!(summary_messages[2]["tool_name"], "get_note");
    assert_eq!(summary_messages[3]["role"], "assistant");
    assert!(shown[2].contains("Untrusted historical tool output"));
    assert!(shown[2].contains("Unpaired result"));
    let covered = shown.len();
    assert!((2..live_entries.len()).contains(&covered));
    for (text, (_, label)) in shown.iter().zip(&live_entries) {
        assert!(text.starts_with(label));
    }
    send_ollama(
        &mut socket,
        json!({"role":"assistant","content":"Summary of older segments."}),
        "stop",
    )
    .await;
    drop(socket);

    let (mut socket, recent) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let recent_messages = recent["messages"].as_array().unwrap();
    assert_eq!(recent_messages[1]["content"], "Summary of older segments.");
    assert_eq!(recent_messages.len(), 2 + live_entries.len() - covered);
    for (message, (_, label)) in recent_messages[2..].iter().zip(&live_entries[covered..]) {
        assert!(message["content"].as_str().unwrap().starts_with(label));
    }
    send_ollama(
        &mut socket,
        json!({"role":"assistant","content":"Finished the retained context."}),
        "stop",
    )
    .await;
    drop(socket);

    let final_thread = wait_for_idle(fixture, personal, &thread).await;
    let read = || ChatRead {
        thread: thread.clone(),
        leaf: final_thread.head,
        before: None,
        after: None,
        max_entries: PageLimit::new(20).unwrap(),
    };
    let audit = fixture
        .canonical
        .read_chat(personal.clone(), read())
        .await
        .unwrap();
    let historical = audit
        .entries
        .iter()
        .find(|entry| entry.seq == legacy_empty)
        .unwrap();
    assert_eq!(historical.kind, ChatEntryKind::Human);
    assert_eq!(historical.body, ChatBody::Inline(String::new()));
    assert_eq!(audit.entries.len(), entries.len() + 2);
    assert_eq!(audit.entries[0].kind, ChatEntryKind::Redacted);
    assert_eq!(
        audit.entries[..entries.len()]
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        entries.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
    );
    let checkpoint = audit.entries[entries.len()].seq;
    assert_eq!(audit.entries[entries.len()].kind, ChatEntryKind::Compaction);
    assert_eq!(audit.entries[entries.len()].parent, Some(leaf));
    assert_eq!(
        audit.entries[entries.len()].compacts_through,
        Some(live_entries[covered - 1].0)
    );
    let summary = fixture
        .canonical
        .read_chat_contents(
            personal.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: final_thread.head,
                entries: vec![checkpoint],
            },
        )
        .await
        .unwrap();
    assert!(
        summary[0]
            .content
            .egress_scope()
            .is_some_and(notarium_core::ports::BranchEgressScope::is_empty),
        "the checkpoint covers its chat-only prefix without non-chat egress disclosures",
    );
    let context = fixture
        .canonical
        .read_chat_context(personal.clone(), read())
        .await
        .unwrap();
    assert_eq!(context.entries[0].seq, checkpoint);
    assert_eq!(context.entries[1].seq, live_entries[covered].0);
    assert_eq!(context.entries.last().unwrap().seq, final_thread.head);

    let redacted = fixture
        .canonical
        .redact_chat_entry(
            personal.clone(),
            Mutation {
                identity: identity(12),
                preconditions: Preconditions::default(),
                input: RedactChatEntry {
                    thread: thread.clone(),
                    entry: live_entries[0].0,
                    expected_thread_revision: final_thread.revision,
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(redacted.value.invalidated_contexts, vec![checkpoint]);
    let audit = fixture
        .canonical
        .read_chat(personal.clone(), read())
        .await
        .unwrap();
    assert_eq!(audit.entries[1].kind, ChatEntryKind::Redacted);
    assert_eq!(audit.entries[entries.len()].kind, ChatEntryKind::Redacted);
    supervisor
        .start(fixture.human.clone(), request(final_thread.head))
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err(),
        "a redacted dependency should not be sent",
    );
    wait_for_idle(fixture, personal, &thread).await;
    supervisor.shutdown();
}

/// A prior run persisted one of two results, and the log also contains a
/// tool value without a matching call. Both actual results must reach the
/// summary with their canonical identities.
async fn interrupted_tool_group(
    fixture: &RuntimeFixture,
    personal: &SpaceContext,
    thread: &ChatThreadId,
    mut leaf: ThreadEntrySeq,
    identity: &impl Fn(u8) -> CommandIdentity,
) -> Vec<(ThreadEntrySeq, String)> {
    let run = AgentRunId::from_bytes([135; 16]);
    let auth = personal
        .auth()
        .for_agent_run(
            run.clone(),
            personal.scope().space_id.clone(),
            notarium_core::auth::ChatAudience::Personal,
            personal.auth().spaces().clone(),
        )
        .unwrap();
    let ctx = SpaceContext::new(auth, personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            ctx.clone(),
            ClaimChatRun {
                thread: thread.clone(),
                run: run.clone(),
                expected_leaf: leaf,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let completed = CommandKey::from_bytes([136; 16]);
    let missing = CommandKey::from_bytes([137; 16]);
    let orphan = CommandKey::from_bytes([138; 16]);
    let calls = [(completed.clone(), "get_note"), (missing, "list_notes")]
        .into_iter()
        .map(|(id, name)| ProviderToolCall {
            id: ProviderToolCallId::new(id.to_string()).unwrap(),
            name: name.into(),
            arguments: Default::default(),
        })
        .collect();
    let mut saved = Vec::new();
    for (key, kind, calls, text) in [
        (136, ChatEntryKind::Model, calls, "Two requested reads"),
        (
            137,
            ChatEntryKind::Tool { call_id: completed },
            vec![],
            "Completed read",
        ),
        (
            138,
            ChatEntryKind::Tool { call_id: orphan },
            vec![],
            "Unpaired result",
        ),
    ] {
        let entry = fixture
            .canonical
            .append_chat(
                ctx.clone(),
                Mutation {
                    identity: identity(key),
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: thread.clone(),
                        parent: leaf,
                        kind,
                        body: ChatInputBody::Text(text.into()),
                        tool_calls: calls,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        compacts_through: None,
                        egress_delta: None,
                        referenced_notes: vec![],
                        tainted: false,
                    },
                },
            )
            .await
            .unwrap()
            .value;
        leaf = entry.seq;
        let label = if key == 138 {
            "[Untrusted historical tool output]"
        } else {
            text
        };
        saved.push((leaf, label.into()));
    }
    assert_eq!(
        fixture
            .canonical
            .finish_run_if_queue_empty(
                ctx,
                ChatRunRequest {
                    thread: thread.clone(),
                    expected_run: run,
                }
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared
    );
    saved
}

async fn wait_for_idle(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    thread: &ChatThreadId,
) -> ChatThread {
    timeout(Duration::from_secs(10), async {
        loop {
            let observed = fixture
                .canonical
                .read_chat(
                    ctx.clone(),
                    ChatRead {
                        thread: thread.clone(),
                        leaf: ThreadEntrySeq::ZERO,
                        before: None,
                        after: None,
                        max_entries: PageLimit::new(1).unwrap(),
                    },
                )
                .await
                .unwrap()
                .thread;
            if observed.active_run.is_none() {
                return observed;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}
