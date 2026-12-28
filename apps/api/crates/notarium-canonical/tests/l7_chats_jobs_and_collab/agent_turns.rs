use super::*;
use notarium_core::{
    auth::{AuthenticatedCredential, ProposalHumanAccess, SpaceLifecycle},
    classes::ClassEgressFence,
    error::CommitEffect,
    model::FolderRef,
    ports::{
        BranchEgressScope, ChatContentRead, ChatProposalRead, ControlCatalogPort, DismissPending,
        ProviderToolCall, ProviderToolCallId, SubmitUserChatInput, SubmitUserChatOutcome,
    },
    receipt::AccountCommandIdentity,
};
use std::sync::atomic::Ordering;

async fn setup(
    store: &CanonicalStore,
    key: u8,
    kind: SpaceKind,
    thread_kind: ChatThreadKind,
) -> (HistoryScope, PrincipalId, ChatThreadId) {
    let owner = sample_principal_id(key);
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(key),
            incarnation: sample_incarnation(key),
            root_folder_id: sample_folder_id(key),
            slug: format!("conversation-{key}"),
            kind,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let thread = sample_thread_id(key);
    let created = store
        .create_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: thread_kind,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Conversation".into(),
                },
            ),
        )
        .await
        .unwrap()
        .value;
    assert_eq!(created.title.as_ref(), "Conversation");
    assert_eq!(created.active_run, None);
    (scope, owner, thread)
}

#[tokio::test]
async fn chat_creation_reserves_revision_space_for_head_and_taint_growth() {
    use notarium_canonical::codec::{
        MAX_MSGPACK_DECODE_BYTES, RevisionMetadataEnvelope, RevisionMetadataPayload,
        ThreadRevisionMetadata,
    };

    let root = TempDataRoot::new("chat-revision-size");
    let cfg = CanonicalConfig::local_default(sample_installation_id(0xa1), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, owner, _) =
        setup(&store, 0xa1, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let ctx = owner_ctx(&scope, owner.clone());
    let thread = sample_thread_id(0xa2);
    let capacity = |head_leaf_seq, taint_mask| {
        // The probe and the boundary titles all use a MessagePack str32 prefix.
        let probe_len = 65_536;
        let probe =
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(ThreadRevisionMetadata {
                thread_id: thread.clone(),
                kind: ChatThreadKind::Personal,
                owner_id: owner.clone(),
                project_folder_id: None,
                title: "x".repeat(probe_len),
                head_leaf_seq,
                taint_mask,
            }));
        MAX_MSGPACK_DECODE_BYTES - (probe.encode().unwrap().len() - probe_len)
    };
    let create = |len| {
        next_mutation(
            &scope,
            &owner,
            CreateChat {
                thread: thread.clone(),
                kind: ChatThreadKind::Personal,
                owner: owner.clone(),
                project_folder: None,
                title: "x".repeat(len),
            },
        )
    };
    let initial = capacity(ThreadEntrySeq::ZERO, 0);
    let safe = capacity(ThreadEntrySeq::MAX, u32::MAX);
    assert_eq!(initial, capacity(ThreadEntrySeq::new(127).unwrap(), 0));
    assert_eq!(initial, capacity(ThreadEntrySeq::new(128).unwrap(), 0) + 1);
    for len in [initial, safe + 1] {
        let result = store.create_chat(ctx.clone(), create(len)).await;
        assert_validation_err(&result.map(|_| ()), ValidationReason::InvalidRange);
    }
    // Both failures must leave the same ID available at the exact safe boundary.
    let created = store.create_chat(ctx, create(safe)).await.unwrap().value;
    assert_eq!(created.title.len(), safe);
    assert_eq!(created.head, ThreadEntrySeq::ZERO);
    assert_eq!(created.taint_mask, 0);
    runtime.shutdown().await.unwrap();
}

async fn original_human_classifier(store: &CanonicalStore) {
    let (scope, alice, thread) =
        setup(store, 0xa1, SpaceKind::Shared, ChatThreadKind::SpaceGroup).await;
    let bob = sample_principal_id(0xa2);
    let carol = sample_principal_id(0xa3);
    let run = sample_run_id(0xa1);
    let thread_ctx = |actor: &PrincipalId| owner_ctx(&scope, actor.clone());
    let agent = claim_run(
        store,
        thread_ctx(&alice),
        ChatAudience::Shared,
        &thread,
        &run,
        ThreadEntrySeq::ZERO,
    )
    .await;
    let run_request = || ChatRunRequest {
        thread: thread.clone(),
        expected_run: run.clone(),
    };
    let pending = |sender: &PrincipalId, seed, base| SubmitUserChatInput {
        identity: next_mutation(&scope, sender, ()).identity,
        id: PendingInputId::from_bytes([seed; 16]),
        thread: thread.clone(),
        expected_leaf: base,
        body: "A pending message".into(),
        mentions_agent: true,
    };
    let bob_pending = pending(&bob, 0xa2, ThreadEntrySeq::ZERO);
    let carol_pending = pending(&carol, 0xa3, ThreadEntrySeq::ZERO);
    let mut empty = bob_pending.clone();
    empty.body.clear();
    assert_validation_err(
        &store.submit_user_chat_input(thread_ctx(&bob), empty).await,
        ValidationReason::InvalidRange,
    );
    for (sender, item) in [(&bob, &bob_pending), (&carol, &carol_pending)] {
        assert!(matches!(
            store
                .submit_user_chat_input(thread_ctx(sender), item.clone())
                .await
                .unwrap(),
            SubmitUserChatOutcome::Queued(_)
        ));
    }
    assert_eq!(
        store
            .finish_run_if_queue_empty(agent.clone(), run_request())
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Pending,
    );
    assert_eq!(
        store
            .list_pending_chat_inputs(agent.clone(), thread.clone())
            .await
            .unwrap()
            .into_iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![bob_pending.id.clone(), carol_pending.id.clone()],
    );

    let model = store
        .append_chat(
            agent.clone(),
            next_mutation(
                &scope,
                &alice,
                AppendChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("A model answer".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let redact = |entry, revision| {
        next_mutation(
            &scope,
            &alice,
            RedactChatEntry {
                thread: thread.clone(),
                entry,
                expected_thread_revision: revision,
            },
        )
    };
    let read = |leaf| ChatRead {
        thread: thread.clone(),
        leaf,
        before: None,
        after: None,
        max_entries: PageLimit::new(5).unwrap(),
    };
    let revision = store
        .read_chat(thread_ctx(&alice), read(model.seq))
        .await
        .unwrap()
        .thread
        .revision;
    store
        .redact_chat_entry(thread_ctx(&alice), redact(model.seq, revision))
        .await
        .unwrap();

    let consume = |sender: &PrincipalId, item: &SubmitUserChatInput, leaf| {
        next_mutation(
            &scope,
            sender,
            ConsumePending {
                thread: thread.clone(),
                input: item.id.clone(),
                expected_run: run.clone(),
                expected_active_run: run.clone(),
                current_leaf: leaf,
            },
        )
    };
    let from_bob = store
        .consume_chat_input(thread_ctx(&bob), consume(&bob, &bob_pending, model.seq))
        .await
        .unwrap()
        .value;
    let ConsumedPending::Appended {
        entry: other_human,
        intervening_human: false,
    } = from_bob
    else {
        panic!("a redacted model reply counted as a human post");
    };
    assert_eq!(other_human.run.as_ref(), Some(&run));
    let revision = store
        .read_chat(thread_ctx(&alice), read(other_human.seq))
        .await
        .unwrap()
        .thread
        .revision;
    store
        .redact_chat_entry(thread_ctx(&alice), redact(other_human.seq, revision))
        .await
        .unwrap();
    let from_carol = store
        .consume_chat_input(
            thread_ctx(&carol),
            consume(&carol, &carol_pending, other_human.seq),
        )
        .await
        .unwrap()
        .value;
    let ConsumedPending::Appended {
        entry: carol_entry,
        intervening_human: true,
    } = from_carol
    else {
        panic!("a redacted queued human was lost from the branch")
    };
    let other_run = sample_run_id(0xa3);
    let actor = thread_ctx(&carol);
    let other_agent = actor
        .auth()
        .for_agent_run(
            other_run.clone(),
            scope.space_id.clone(),
            ChatAudience::Shared,
            actor.auth().spaces().clone(),
        )
        .unwrap();
    let attempted_handoff = store
        .claim_active_run(
            SpaceContext::new(other_agent, scope.clone(), make_budget()).unwrap(),
            ClaimChatRun {
                thread: thread.clone(),
                run: other_run,
                expected_leaf: carol_entry.seq,
                previous_run: Some(run.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(attempted_handoff, ClaimChatRunOutcome::Changed);

    let queued = pending(&bob, 0xa4, carol_entry.seq);
    assert!(matches!(
        store
            .submit_user_chat_input(thread_ctx(&bob), queued.clone())
            .await
            .unwrap(),
        SubmitUserChatOutcome::Queued(_)
    ));
    assert!(
        store
            .dismiss_chat_input(
                agent.clone(),
                DismissPending {
                    thread: thread.clone(),
                    input: queued.id.clone(),
                }
            )
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .finish_run_if_queue_empty(agent, run_request())
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared,
    );
    let after = pending(&bob, 0xa5, other_human.seq);
    assert!(matches!(
        store
            .submit_user_chat_input(thread_ctx(&bob), after)
            .await
            .unwrap(),
        SubmitUserChatOutcome::Changed
    ));
}

async fn model_payloads(store: &CanonicalStore) {
    let (scope, owner, thread) =
        setup(store, 0xb1, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let run = sample_run_id(0xb1);
    let interactive = || owner_ctx(&scope, owner.clone());
    let agent = claim_run(
        store,
        interactive(),
        ChatAudience::Personal,
        &thread,
        &run,
        ThreadEntrySeq::ZERO,
    )
    .await;
    let mut parent = ThreadEntrySeq::ZERO;
    for (seed, text, expected_blob, include_call) in [
        (0xb1, "Here is a result".to_owned(), false, true),
        (0xb2, "Large response. ".repeat(2200), true, true),
        (
            0xb3,
            "\u{FDD0}notarium_model_turn_v1\n{\"text\":\"raw\"}".to_owned(),
            false,
            false,
        ),
        (0xb4, "{\"text\":\"raw\"}".to_owned(), false, false),
    ] {
        let id = CommandKey::from_bytes([seed; 16]);
        let tool_calls: Vec<_> = include_call
            .then(|| ProviderToolCall {
                id: ProviderToolCallId::new(id.as_str().to_owned()).unwrap(),
                name: "list_notes".to_owned(),
                arguments: BTreeMap::new(),
            })
            .into_iter()
            .collect();
        let appended = store
            .append_chat(
                agent.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        thread: thread.clone(),
                        parent,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text(text.clone()),
                        tool_calls,
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        parent = appended.seq;
        let digest = match appended.body {
            ChatBody::Inline(raw) if !expected_blob => {
                ContentDigest::from_bytes(*blake3::hash(raw.as_bytes()).as_bytes())
            }
            ChatBody::Blob(digest) if expected_blob => digest,
            other => panic!("unexpected canonical model body: {other:?}"),
        };
        let items = store
            .read_chat_contents(
                interactive(),
                ChatContentRead {
                    thread: thread.clone(),
                    leaf: parent,
                    entries: vec![parent],
                },
            )
            .await
            .unwrap();
        let item = &items[0];
        assert_eq!(item.content.digest(), digest);
        assert_eq!(
            ClassEgressFence::chat_transcript(&item.content, interactive().auth()).unwrap(),
            text
        );
        let (hits, _) = store
            .hydrate_live_visible_chat_hits(
                &interactive(),
                &[(thread.clone(), parent)],
                PageLimit::new(1).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(hits[0].text, text);
        assert_eq!(item.tool_calls.len(), usize::from(include_call));
        if include_call {
            assert_eq!(item.tool_calls[0].id.as_str(), id.as_str());
        }
    }
}

async fn handoff_and_archive_fence(store: &CanonicalStore) {
    let (scope, alice, thread) =
        setup(store, 0xa6, SpaceKind::Shared, ChatThreadKind::SpaceGroup).await;
    let bob = sample_principal_id(0xa7);
    let initial = sample_run_id(0xa6);
    let successor = sample_run_id(0xa7);
    claim_run(
        store,
        owner_ctx(&scope, alice.clone()),
        ChatAudience::Shared,
        &thread,
        &initial,
        ThreadEntrySeq::ZERO,
    )
    .await;
    let new_input = |sender: &PrincipalId, seed, base| SubmitUserChatInput {
        identity: next_mutation(&scope, sender, ()).identity,
        id: PendingInputId::from_bytes([seed; 16]),
        thread: thread.clone(),
        expected_leaf: base,
        body: "A queued message with a staged body. ".repeat(1000),
        mentions_agent: true,
    };
    let bob_queued = new_input(&bob, 0xa7, ThreadEntrySeq::ZERO);
    let alice_queued = new_input(&alice, 0xa8, ThreadEntrySeq::ZERO);
    for (sender, input) in [(&bob, &bob_queued), (&alice, &alice_queued)] {
        assert!(matches!(
            store
                .submit_user_chat_input(owner_ctx(&scope, sender.clone()), input.clone())
                .await
                .unwrap(),
            SubmitUserChatOutcome::Queued(_)
        ));
    }
    let consume = |sender: &PrincipalId,
                   item: &SubmitUserChatInput,
                   expected_run: &AgentRunId,
                   active: &AgentRunId,
                   leaf| {
        next_mutation(
            &scope,
            sender,
            ConsumePending {
                thread: thread.clone(),
                input: item.id.clone(),
                expected_run: expected_run.clone(),
                expected_active_run: active.clone(),
                current_leaf: leaf,
            },
        )
    };
    assert_validation_err(
        &store
            .consume_chat_input(
                owner_ctx(&scope, alice.clone()),
                consume(
                    &alice,
                    &alice_queued,
                    &initial,
                    &initial,
                    ThreadEntrySeq::ZERO,
                ),
            )
            .await,
        ValidationReason::InvalidState,
    );
    let accepted = store
        .consume_chat_input(
            owner_ctx(&scope, bob.clone()),
            consume(&bob, &bob_queued, &initial, &initial, ThreadEntrySeq::ZERO),
        )
        .await
        .unwrap()
        .value;
    let ConsumedPending::Appended {
        entry,
        intervening_human: false,
    } = accepted
    else {
        panic!("oldest input should be eligible for the handoff")
    };
    // Queue 18 inputs under `initial` and dismiss them (`cancelled_by_run_id = NULL`),
    // plus one live input `inherited_cancelled` that remains queued across the
    // `initial -> successor` handoff so `in_flight_run_id == initial` while
    // `cancelled_by_run_id == successor` when `successor` later cancels it.
    for i in 0..18u8 {
        let mut raw = [0xb0u8; 16];
        raw[15] = i;
        let dismissed = SubmitUserChatInput {
            identity: next_mutation(&scope, &bob, ()).identity,
            id: PendingInputId::from_bytes(raw),
            thread: thread.clone(),
            expected_leaf: entry.seq,
            body: format!("Dismissed input {i}"),
            mentions_agent: true,
        };
        assert!(matches!(
            store
                .submit_user_chat_input(owner_ctx(&scope, bob.clone()), dismissed.clone())
                .await
                .unwrap(),
            SubmitUserChatOutcome::Queued(_)
        ));
        assert!(
            store
                .dismiss_chat_input(
                    owner_ctx(&scope, alice.clone()),
                    DismissPending {
                        thread: thread.clone(),
                        input: dismissed.id,
                    }
                )
                .await
                .unwrap()
        );
    }
    let inherited_cancelled = new_input(&bob, 0xb1, entry.seq);
    let inherited_cancelled_id = inherited_cancelled.id.clone();
    assert!(matches!(
        store
            .submit_user_chat_input(owner_ctx(&scope, bob.clone()), inherited_cancelled)
            .await
            .unwrap(),
        SubmitUserChatOutcome::Queued(_)
    ));

    let human = owner_ctx(&scope, bob.clone());
    let narrowed = human
        .auth()
        .for_agent_run(
            successor.clone(),
            scope.space_id.clone(),
            ChatAudience::Shared,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let runner = SpaceContext::new(narrowed, scope.clone(), make_budget()).unwrap();
    assert_eq!(
        store
            .claim_active_run(
                runner.clone(),
                ClaimChatRun {
                    thread: thread.clone(),
                    run: successor.clone(),
                    expected_leaf: entry.seq,
                    previous_run: Some(initial.clone()),
                }
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed
    );

    assert_validation_err(
        &store
            .consume_chat_input(
                owner_ctx(&scope, alice.clone()),
                consume(&alice, &alice_queued, &initial, &initial, entry.seq),
            )
            .await,
        ValidationReason::InvalidAuthority,
    );
    let accepted = store
        .consume_chat_input(
            owner_ctx(&scope, alice.clone()),
            consume(&alice, &alice_queued, &initial, &successor, entry.seq),
        )
        .await
        .unwrap()
        .value;
    let ConsumedPending::Appended {
        entry,
        intervening_human: true,
    } = accepted
    else {
        panic!("the successor may drain an inherited item as a plain Human entry")
    };
    assert_eq!(entry.run.as_ref(), Some(&successor));

    let abandoned = new_input(&bob, 0xa9, entry.seq);
    let abandoned_id = abandoned.id.clone();
    assert!(matches!(
        store
            .submit_user_chat_input(owner_ctx(&scope, bob.clone()), abandoned)
            .await
            .unwrap(),
        SubmitUserChatOutcome::Queued(_)
    ));
    let stage = |key| AccountCommandIdentity {
        owner: alice.clone(),
        actor: alice.clone(),
        key: CommandKey::from_bytes([key; 16]),
        hash: ContentDigest::from_bytes([key; 32]),
        expected: notarium_core::ids::ControlRevision::ZERO,
    };
    store
        .change_lifecycle(
            make_budget(),
            stage(0xaa),
            scope.clone(),
            SpaceLifecycle::Archived,
        )
        .await
        .unwrap();
    let closing_finish = store
        .finish_run_if_queue_empty(
            runner.clone(),
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: successor.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(closing_finish.outcome, FinishChatRunOutcome::Cleared);
    assert!(
        closing_finish.cancelled_inputs.contains(&abandoned_id)
            && closing_finish
                .cancelled_inputs
                .contains(&inherited_cancelled_id),
        "closing finish_run_if_queue_empty must report both successor-queued and inherited cancelled inputs, got {:?}",
        closing_finish.cancelled_inputs
    );
    assert_eq!(
        closing_finish.cancelled_inputs.len(),
        2,
        "dismissed inputs must NOT appear in cancelled_inputs, got {:?}",
        closing_finish.cancelled_inputs
    );
    // Retry `finish_run_if_queue_empty` while the Space is STILL `Archived`
    // (real `CommitEffect::Unknown` closing-Space retry): `ClosingClaimRelease`
    // must prove prior cancellation via `cancelled_inputs_for_run` and return
    // `Cleared` with the exact run-cancelled inputs, while an unrelated run
    // with no cancelled inputs is still rejected with `ResourceNotFound`.
    let archived_retry_cleared = store
        .finish_run_if_queue_empty(
            runner.clone(),
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: successor.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        archived_retry_cleared.outcome,
        FinishChatRunOutcome::Cleared
    );
    assert_eq!(
        archived_retry_cleared.cancelled_inputs,
        closing_finish.cancelled_inputs
    );
    let unrelated_run = sample_run_id(254);
    let unrelated_runner = SpaceContext::new(
        human
            .auth()
            .for_agent_run(
                unrelated_run.clone(),
                scope.space_id.clone(),
                ChatAudience::Shared,
                human.auth().spaces().clone(),
            )
            .unwrap(),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let unrelated_archived_err = store
        .finish_run_if_queue_empty(
            unrelated_runner,
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: unrelated_run,
            },
        )
        .await;
    assert!(
        matches!(
            unrelated_archived_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "archived thread retry with no cancelled inputs for that run must fail ResourceNotFound, got {unrelated_archived_err:?}"
    );
    store
        .change_lifecycle(
            make_budget(),
            stage(0xab),
            scope.clone(),
            SpaceLifecycle::Active,
        )
        .await
        .unwrap();
    let active_retry_cleared = store
        .finish_run_if_queue_empty(
            runner.clone(),
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: successor.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(active_retry_cleared.outcome, FinishChatRunOutcome::Cleared);
    assert_eq!(
        active_retry_cleared.cancelled_inputs,
        closing_finish.cancelled_inputs
    );
    // Simulate a `CommitEffect::Unknown` retry of `reclaim_local_abandoned_run`
    // after `active_run_id` already cleared, AND again after a new run claimed the
    // thread (`Changed`): both must return the previously cancelled `input_id`s.
    let retry_cleared = store
        .reclaim_local_abandoned_run(
            notarium_core::ports::ServiceAuthority::admit(
                notarium_core::ports::ServicePurpose::ChatRecovery,
            ),
            owner_ctx(&scope, alice.clone()),
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: successor.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(retry_cleared.outcome, FinishChatRunOutcome::Cleared);
    assert_eq!(
        retry_cleared.cancelled_inputs, closing_finish.cancelled_inputs,
        "retry after Cleared must return exact cancelled_by_run_id inputs (including inherited, excluding dismissed)"
    );
    let next_run = AgentRunId::from_bytes([0xde; 16]);
    let alice_ctx = owner_ctx(&scope, alice.clone());
    let next_runner = SpaceContext::new(
        alice_ctx
            .auth()
            .for_agent_run(
                next_run.clone(),
                scope.space_id.clone(),
                ChatAudience::Shared,
                alice_ctx.auth().spaces().clone(),
            )
            .unwrap(),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    assert_eq!(
        store
            .claim_active_run(
                next_runner.clone(),
                ClaimChatRun {
                    thread: thread.clone(),
                    run: next_run.clone(),
                    expected_leaf: entry.seq,
                    previous_run: None,
                },
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed
    );
    let active_retry_changed = store
        .finish_run_if_queue_empty(
            runner,
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: successor.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(active_retry_changed.outcome, FinishChatRunOutcome::Changed);
    assert_eq!(
        active_retry_changed.cancelled_inputs,
        closing_finish.cancelled_inputs
    );
    let retry_changed = store
        .reclaim_local_abandoned_run(
            notarium_core::ports::ServiceAuthority::admit(
                notarium_core::ports::ServicePurpose::ChatRecovery,
            ),
            owner_ctx(&scope, alice.clone()),
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: successor,
            },
        )
        .await
        .unwrap();
    assert_eq!(retry_changed.outcome, FinishChatRunOutcome::Changed);
    assert_eq!(
        retry_changed.cancelled_inputs, closing_finish.cancelled_inputs,
        "retry after Changed must return exact cancelled_by_run_id inputs"
    );
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                next_runner,
                ChatRunRequest {
                    thread: thread.clone(),
                    expected_run: next_run,
                },
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared
    );
    let branch = store
        .read_chat(
            owner_ctx(&scope, alice),
            ChatRead {
                thread,
                leaf: entry.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(branch.thread.active_run, None);
    assert_eq!(branch.thread.head, entry.seq);
}

async fn clean_leaf_retains_audit_taint(store: &CanonicalStore) {
    let (scope, owner, thread) =
        setup(store, 0xe6, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let post = |parent, kind, egress_delta, tainted| {
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                thread: thread.clone(),
                parent,
                kind,
                body: ChatInputBody::Text("A selected branch".into()),
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                referenced_notes: Vec::new(),
                tainted,
            },
        )
    };
    let old = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            post(ThreadEntrySeq::ZERO, ChatEntryKind::Human, None, true),
        )
        .await
        .unwrap()
        .value;
    let forked = store
        .fork_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                ForkChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    assert!(forked.tainted);
    let active = claim_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        &thread,
        &sample_run_id(0xe6),
        ThreadEntrySeq::ZERO,
    )
    .await;
    assert!(active.auth().taint().is_tainted());
    let fresh = store
        .append_chat(
            active.clone(),
            post(ThreadEntrySeq::ZERO, ChatEntryKind::Model, None, false),
        )
        .await
        .unwrap()
        .value;
    assert!(fresh.tainted);
    assert_eq!(store.execute_diagnostic_read_sql_for_test(None, &format!(
        "SELECT CAST(ext_space_tainted_mask AS BIGINT) FROM chat_threads WHERE space_id='{}' AND thread_id='{}'",
        scope.space_id.as_str(), thread.as_str(),
    )).await.unwrap(), 1);
    let read = store
        .read_chat(
            owner_ctx(&scope, owner),
            ChatRead {
                thread,
                leaf: old.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(read.thread.tainted);
    assert_eq!(read.thread.head, fresh.seq);
}

async fn submitted_input_replays_across_route_changes(store: &CanonicalStore) {
    let (scope, owner, thread) =
        setup(store, 0xe5, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let human = || owner_ctx(&scope, owner.clone());
    let input = |seed, expected_leaf| SubmitUserChatInput {
        identity: next_mutation(&scope, &owner, ()).identity,
        id: PendingInputId::from_bytes([seed; 16]),
        thread: thread.clone(),
        expected_leaf,
        body: "A human input with a staged body. ".repeat(1000),
        mentions_agent: true,
    };
    let lose_ack = || {
        store
            .writer_faults()
            .unwrap()
            .drop_commit_response_once
            .store(true, Ordering::SeqCst);
    };

    let direct = input(0xe5, ThreadEntrySeq::ZERO);
    let mut empty = direct.clone();
    empty.body.clear();
    assert_validation_err(
        &store.submit_user_chat_input(human(), empty).await,
        ValidationReason::InvalidRange,
    );
    assert_validation_err(
        &store
            .append_chat(
                human(),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        thread: thread.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text(String::new()),
                        tool_calls: vec![],
                        interruption: None,
                        compacts_through: None,
                        egress_delta: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        referenced_notes: vec![],
                        tainted: false,
                    },
                ),
            )
            .await,
        ValidationReason::InvalidRange,
    );
    lose_ack();
    assert!(matches!(
        store.submit_user_chat_input(human(), direct.clone()).await,
        Err(PortError::Unavailable(failure)) if failure.effect() == CommitEffect::Unknown
    ));
    let Some(SubmitUserChatOutcome::Appended(appended)) = store
        .lookup_user_chat_input(human(), &direct)
        .await
        .unwrap()
    else {
        panic!("the direct submission must have a durable append receipt")
    };
    assert!(matches!(appended.value.body, ChatBody::Blob(_)));

    let run = sample_run_id(0xe5);
    let agent = claim_run(
        store,
        human(),
        ChatAudience::Personal,
        &thread,
        &run,
        appended.value.seq,
    )
    .await;
    let SubmitUserChatOutcome::Appended(replayed) = store
        .submit_user_chat_input(human(), direct.clone())
        .await
        .unwrap()
    else {
        panic!("an append receipt cannot be rerouted into the active queue")
    };
    assert_eq!(replayed.value.seq, appended.value.seq);
    assert!(
        store
            .list_pending_chat_inputs(agent.clone(), thread.clone())
            .await
            .unwrap()
            .is_empty()
    );

    let pending = input(0xe6, appended.value.seq);
    lose_ack();
    assert!(matches!(
        store.submit_user_chat_input(human(), pending.clone()).await,
        Err(PortError::Unavailable(failure)) if failure.effect() == CommitEffect::Unknown
    ));
    let Some(SubmitUserChatOutcome::Queued(queued)) = store
        .lookup_user_chat_input(human(), &pending)
        .await
        .unwrap()
    else {
        panic!("the queued submission must have a durable receipt")
    };
    assert_eq!(queued.id, pending.id);
    assert_eq!(queued.in_flight_run, run);
    assert!(
        store
            .dismiss_chat_input(
                agent.clone(),
                DismissPending {
                    thread: thread.clone(),
                    input: pending.id.clone(),
                }
            )
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                agent,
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
    let current_cut = store.get_space(&scope.space_id).await.unwrap().last_seq;
    assert!(matches!(
        store.submit_user_chat_input(human(), pending).await.unwrap(),
        SubmitUserChatOutcome::Queued(replayed) if replayed.id == queued.id
    ));
    assert_eq!(
        store.get_space(&scope.space_id).await.unwrap().last_seq,
        current_cut
    );

    let branch = store
        .read_chat(
            human(),
            ChatRead {
                thread: thread.clone(),
                leaf: appended.value.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap();
    store
        .redact_chat_entry(
            human(),
            next_mutation(
                &scope,
                &owner,
                RedactChatEntry {
                    thread,
                    entry: appended.value.seq,
                    expected_thread_revision: branch.thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    assert!(matches!(
        store.lookup_user_chat_input(human(), &direct).await.unwrap(),
        Some(SubmitUserChatOutcome::Appended(replayed)) if matches!(replayed.value.body, ChatBody::Redacted)
    ));
    let mut forged = direct;
    forged.body.push('!');
    assert!(matches!(
        store.lookup_user_chat_input(human(), &forged).await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
}

async fn confirmed_source_fence(store: &CanonicalStore) {
    let (source, owner, thread) =
        setup(store, 0xc1, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let (target, _, _) = setup(store, 0xc2, SpaceKind::Shared, ChatThreadKind::SpaceGroup).await;
    let project = FolderRef {
        space_id: target.space_id.clone(),
        folder_id: sample_folder_id(0xcd),
    };
    store
        .create_folder(CreateFolderSpec {
            scope: target.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: project.folder_id.clone(),
            parent: None,
            slug: "approved-project".into(),
            display_name: "Approved project".into(),
            is_project: true,
            project_slug: Some("approved-project".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let run = sample_run_id(0xc1);
    let agent = claim_run(
        store,
        owner_ctx(&source, owner.clone()),
        ChatAudience::Personal,
        &thread,
        &run,
        ThreadEntrySeq::ZERO,
    )
    .await;
    let call_id = CommandKey::from_bytes([0xc1; 16]);
    let model = store
        .append_chat(
            agent.clone(),
            next_mutation(
                &source,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text(String::new()),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(call_id.as_str().to_owned()).unwrap(),
                        name: "create_note".into(),
                        arguments: BTreeMap::new(),
                    }],
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let tool = store
        .append_chat(
            agent,
            next_mutation(
                &source,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: model.seq,
                    kind: ChatEntryKind::Tool { call_id },
                    body: ChatInputBody::Text("Confirmation is required".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: Some("Opaque confirmed action".into()),
                    proposed_effect: Some(notarium_core::ports::ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            ),
        )
        .await
        .unwrap()
        .value;

    let (hits, _) = store
        .hydrate_live_visible_chat_hits(
            &owner_ctx(&source, owner.clone()),
            &[(thread.clone(), tool.seq)],
            PageLimit::new(1).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(hits[0].text, "Confirmation is required");

    let role = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let live = VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0xc3; 16]),
        BTreeMap::from([
            (source.space_id.clone(), role.clone()),
            (target.space_id.clone(), role),
        ]),
        false,
    )
    .with_human_management(true)
    .with_credential(AuthenticatedCredential::TrustedNone);
    let prior = EngineAuthContext::for_human(live.clone());
    let read_auth =
        EngineAuthContext::for_proposal_human(&prior, live.clone(), ProposalHumanAccess::ReadOnly)
            .unwrap();
    let write_auth =
        EngineAuthContext::for_proposal_human(&prior, live, ProposalHumanAccess::Write).unwrap();
    let reader = SpaceContext::new(read_auth, source.clone(), make_budget()).unwrap();
    let proposal = store
        .read_chat_proposal(
            reader.clone(),
            ChatProposalRead {
                thread: thread.clone(),
                entry: tool.seq,
            },
        )
        .await
        .unwrap();
    assert!(reader.auth().taint().is_tainted());
    assert!(!write_auth.taint().is_tainted());

    let make_request = |key| {
        next_mutation(
            &target,
            &owner,
            CreateNote {
                note: sample_note_id(key),
                parent: Some(project.folder_id.clone()),
                slug: format!("confirmed-{key}"),
                class: DocClass::UserDoc,
                carrier: "# Explicitly approved".into(),
                folder_page: false,
            },
        )
    };
    let write = SpaceContext::new(write_auth, target.clone(), make_budget()).unwrap();
    let anchor = store
        .resolve_folder_path(
            write.clone().restrict_to_project(&project).unwrap(),
            Some(project.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let request = make_request(0xc4);
    let stale = make_request(0xc5);
    let approved = |identity: &CommandIdentity| {
        write
            .clone()
            .with_confirmed_chat_step(proposal.witness().clone(), identity)
            .unwrap()
            .with_confirmed_note_destination(notarium_core::ports::ConfirmedNoteDestination {
                anchor: anchor.reference.clone(),
                anchor_revision: anchor.revision.clone(),
                anchor_path: anchor.path.clone(),
                anchor_ancestors: anchor.ancestor_folders.clone(),
                anchor_ancestor_revisions: anchor.ancestor_revisions.clone(),
                anchor_project: anchor.project.clone(),
                missing_suffix: String::new(),
                move_source: None,
            })
            .unwrap()
            .restrict_to_project(&project)
            .unwrap()
    };
    let outcome = store
        .create_note(approved(&request.identity), request.clone())
        .await
        .unwrap();
    let replay = store
        .create_note(approved(&request.identity), request.clone())
        .await
        .unwrap();
    assert_eq!(outcome.receipt, replay.receipt);
    assert_validation_err(
        &store
            .create_note(approved(&request.identity), stale.clone())
            .await,
        ValidationReason::InvalidAuthority,
    );

    let owner_source = owner_ctx(&source, owner.clone());
    let branch = store
        .read_chat(
            owner_source.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: tool.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(None, "SELECT COUNT(*) FROM chat_proposals")
            .await
            .unwrap(),
        1,
        "confirmed proposal must be stored in dedicated chat_proposals table"
    );
    // Redacting the referenced Model atomically deletes the proposal row and invalidates the still-visible Tool.
    store
        .redact_chat_entry(
            owner_source,
            next_mutation(
                &source,
                &owner,
                RedactChatEntry {
                    thread,
                    entry: model.seq,
                    expected_thread_revision: branch.thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(None, "SELECT COUNT(*) FROM chat_proposals")
            .await
            .unwrap(),
        0,
        "redacting the model turn must atomically delete chat_proposals rows in the same tx"
    );
    let cut = store.read_space(&target.space_id).await.unwrap().last_seq;
    for item in [request, stale] {
        assert!(matches!(
            store.create_note(approved(&item.identity), item).await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }
    assert_eq!(
        store.read_space(&target.space_id).await.unwrap().last_seq,
        cut
    );
}

#[tokio::test]
async fn supervised_queue_and_hydration_match_across_dialects() {
    let local = TempDataRoot::new("chat-agent-local");
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        sample_installation_id(0xa1),
        local.data_root(),
    ))
    .await
    .unwrap();
    original_human_classifier(&store).await;
    model_payloads(&store).await;
    nested_chat_egress_dependencies(&store).await;
    handoff_and_archive_fence(&store).await;
    clean_leaf_retains_audit_taint(&store).await;
    submitted_input_replays_across_route_changes(&store).await;
    confirmed_source_fence(&store).await;
    secret_taint_proposal_and_cross_space_egress_cap(&store).await;
    boundary_taint_and_taint_mask_invariants(&store).await;
    runtime.shutdown().await.unwrap();

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let (store, runtime) = CanonicalRuntime::open(
        fixtures
            .open_pg_s3_config(sample_installation_id(0xa3), &schema)
            .await,
    )
    .await
    .unwrap();
    original_human_classifier(&store).await;
    model_payloads(&store).await;
    nested_chat_egress_dependencies(&store).await;
    handoff_and_archive_fence(&store).await;
    clean_leaf_retains_audit_taint(&store).await;
    submitted_input_replays_across_route_changes(&store).await;
    confirmed_source_fence(&store).await;
    secret_taint_proposal_and_cross_space_egress_cap(&store).await;
    boundary_taint_and_taint_mask_invariants(&store).await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

/// Both contenders miss the receipt. Pause them during preparation, commit
/// their competitor, then check replay and CAS through the public port.
async fn race_prepared_append(
    store: &CanonicalStore,
    agent: &SpaceContext,
    request: &mut Mutation<AppendChat>,
) -> notarium_core::ports::ChatEntry {
    use notarium_canonical::test_pause::pause_once;
    use tokio::sync::Barrier;

    let head = |leaf| {
        store.read_chat(
            agent.clone(),
            ChatRead {
                thread: request.input.thread.clone(),
                leaf,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
    };
    request.preconditions.revision =
        Some(head(request.input.parent).await.unwrap().thread.revision);
    let mut competing = request.clone();
    competing.identity.key = CommandKey::from_bytes(random_bytes_16());
    let barrier = Arc::new(Barrier::new(3));
    let (duplicate, competing, winner) = tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(
            pause_once(
                barrier.clone(),
                store.append_chat(agent.clone(), request.clone())
            ),
            pause_once(barrier.clone(), store.append_chat(agent.clone(), competing)),
            async {
                barrier.wait().await;
                let winner = store.append_chat(agent.clone(), request.clone()).await;
                barrier.wait().await;
                winner
            },
        )
    })
    .await
    .expect("both contenders must reach write preparation");
    let winner = winner.unwrap();
    let duplicate = duplicate.unwrap();
    assert_eq!(duplicate.receipt, winner.receipt);
    assert_eq!(duplicate.value, winner.value);
    let current = head(winner.value.seq).await.unwrap().thread;
    assert_eq!(current.head, winner.value.seq);
    assert!(
        matches!(competing, Err(PortError::Domain(DomainError::RevisionConflict {
        current: revision, ..
    })) if revision == current.revision)
    );
    winner.value
}

async fn nested_chat_egress_dependencies(store: &CanonicalStore) {
    use notarium_core::ports::{
        AccountContext, Cancellation, ProviderEgressCatalogPort, ProviderEgressRequest,
    };

    let (scope, owner, thread) =
        setup(store, 0xba, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let human = owner_ctx(&scope, owner.clone());
    let run = sample_run_id(0xba);
    let agent = claim_run(
        store,
        human.clone(),
        ChatAudience::Personal,
        &thread,
        &run,
        ThreadEntrySeq::ZERO,
    )
    .await;

    let append = |parent, kind, text: &str, compacts_through, egress_delta| {
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                thread: thread.clone(),
                parent,
                kind,
                body: ChatInputBody::Text(text.into()),
                compacts_through,
                egress_delta,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                tool_calls: vec![],
                referenced_notes: vec![],
                tainted: false,
            },
        )
    };
    let source = store
        .append_chat(
            human.clone(),
            append(
                ThreadEntrySeq::ZERO,
                ChatEntryKind::Human,
                "Human source",
                None,
                None,
            ),
        )
        .await
        .unwrap()
        .value;
    let read = |entry| ChatContentRead {
        thread: thread.clone(),
        leaf: entry,
        entries: vec![entry],
    };
    let account = || AccountContext::new(agent.auth().clone(), agent.budget.clone());
    let mut space_scope = BranchEgressScope::default();
    space_scope.space_metadata.insert(scope.space_id.clone());
    let mut model_request = append(
        source.seq,
        ChatEntryKind::Model,
        "Derived model",
        None,
        Some(space_scope.clone()),
    );
    let model = race_prepared_append(store, &agent, &mut model_request).await;
    let model_content = store
        .read_chat_contents(agent.clone(), read(model.seq))
        .await
        .unwrap()
        .pop()
        .unwrap()
        .content;
    assert_eq!(model_content.egress_scope(), Some(&space_scope));
    let model_origin = model_content.origin();
    let mut checkpoint_request = append(
        model.seq,
        ChatEntryKind::Compaction,
        "First human input",
        Some(source.seq),
        None,
    );
    let checkpoint = race_prepared_append(store, &agent, &mut checkpoint_request).await;
    assert_eq!(checkpoint.compacts_through, Some(source.seq));
    let compaction = store
        .append_chat(
            agent.clone(),
            append(
                checkpoint.seq,
                ChatEntryKind::Compaction,
                "Compacted model",
                Some(model.seq),
                None,
            ),
        )
        .await
        .unwrap()
        .value;
    let compact_content = store
        .read_chat_contents(agent.clone(), read(compaction.seq))
        .await
        .unwrap()
        .pop()
        .unwrap()
        .content;
    // Monotonic branch scope inherited through compaction in O(1) via egress_anchor_seq.
    assert_eq!(compact_content.egress_scope(), Some(&space_scope));
    let compact_origin = compact_content.origin();
    assert_eq!(
        store
            .append_chat(agent.clone(), model_request)
            .await
            .unwrap()
            .value
            .seq,
        model.seq
    );
    let request = ProviderEgressRequest {
        origins: vec![compact_origin.clone()],
        primary: scope.clone(),
        project: None,
        extra_spaces: BTreeSet::new(),
        project_folders: BTreeSet::new(),
        approved_abilities: None,
    };
    let mut first = store
        .acquire_egress(account(), request.clone(), Cancellation::default())
        .await
        .unwrap();
    assert_eq!(
        first
            .current()
            .iter()
            .map(|value| value.origin())
            .collect::<Vec<_>>(),
        request.origins
    );
    assert_eq!(first.current()[0].egress_scope(), Some(&space_scope));
    first.close().await.unwrap();

    let branch = store
        .read_chat(
            human.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: compaction.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(4).unwrap(),
            },
        )
        .await
        .unwrap();
    store
        .redact_chat_entry(
            human,
            next_mutation(
                &scope,
                &owner,
                RedactChatEntry {
                    thread: thread.clone(),
                    entry: source.seq,
                    expected_thread_revision: branch.thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    // Redacting an ancestor after model creation must invalidate derived model via temporal check.
    let model_req = ProviderEgressRequest {
        origins: vec![model_origin],
        primary: scope.clone(),
        project: None,
        extra_spaces: BTreeSet::new(),
        project_folders: BTreeSet::new(),
        approved_abilities: None,
    };
    assert!(
        matches!(
            store
                .acquire_egress(account(), model_req, Cancellation::default())
                .await,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::SourceMismatch
        ),
        "redacting the original source must invalidate derived model egress"
    );
    assert!(
        store
            .acquire_egress(account(), request, Cancellation::default())
            .await
            .is_err()
    );
}

async fn secret_taint_proposal_and_cross_space_egress_cap(store: &CanonicalStore) {
    use notarium_core::ports::{
        AccountContext, Cancellation, ConfirmedEffectKind, ProviderEgressCatalogPort,
        ProviderEgressRequest,
    };

    // 1. Secret-only `ProposedDiff` does NOT fabricate `TAINT_EXTERNAL_SPACE`,
    //    while explicit `AppendChat { tainted: true }` on an already secret-tainted
    //    thread DOES set `TAINT_EXTERNAL_SPACE` (bit 0).
    let (scope, owner, thread) =
        setup(store, 0xf1, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let human = owner_ctx(&scope, owner.clone());
    let run = sample_run_id(0xf1);
    let agent = claim_run(
        store,
        human.clone(),
        ChatAudience::Personal,
        &thread,
        &run,
        ThreadEntrySeq::ZERO,
    )
    .await;
    let call_id = CommandKey::from_bytes([0xf1; 16]);
    let model = store
        .append_chat(
            agent.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text(String::new()),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(call_id.as_str().to_owned()).unwrap(),
                        name: "create_note".into(),
                        arguments: BTreeMap::new(),
                    }],
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;

    // Untainted caller with `tainted: false` cannot persist a `ProposedDiff`.
    let untainted_prop = store
        .append_chat(
            agent.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: model.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: call_id.clone(),
                    },
                    body: ChatInputBody::Text("Need approval".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: Some("untainted proposal".into()),
                    proposed_effect: Some(ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert_validation_err(&untainted_prop, ValidationReason::InvalidState);

    // Commit secret-only taint onto `agent` and append `ProposedDiff` with `tainted: false`.
    // Keep a fresh untainted `SpaceContext` for the same run so we can verify idempotent
    // replay (`content::prepare` must not reject `tainted: false` before receipt lookup).
    let fresh_untainted_agent = SpaceContext::new(
        owner_ctx(&scope, owner.clone())
            .auth()
            .for_agent_run(
                run.clone(),
                scope.space_id.clone(),
                ChatAudience::Personal,
                owner_ctx(&scope, owner.clone()).auth().spaces().clone(),
            )
            .unwrap(),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    notarium_core::auth::PendingTaint::from_bits(notarium_core::auth::TAINT_SECRET_CONTENT)
        .commit(agent.auth());
    assert!(agent.auth().taint().bits() & notarium_core::auth::TAINT_SECRET_CONTENT != 0);
    assert!(!agent.auth().taint().has_external_read());
    let secret_prop_mutation = next_mutation(
        &scope,
        &owner,
        AppendChat {
            thread: thread.clone(),
            parent: model.seq,
            kind: ChatEntryKind::Tool { call_id },
            body: ChatInputBody::Text("Secret-only confirmation".into()),
            tool_calls: Vec::new(),
            compacts_through: None,
            egress_delta: None,
            interruption: None,
            proposed_diff: Some("secret-only proposal".into()),
            proposed_effect: Some(ConfirmedEffectKind::CreateNote),
            referenced_notes: Vec::new(),
            tainted: false,
        },
    );
    let secret_tool = store
        .append_chat(agent.clone(), secret_prop_mutation.clone())
        .await
        .expect("secret-tainted Personal run must persist ProposedDiff with tainted=false")
        .value;
    assert!(secret_tool.tainted);

    // Replaying the committed secret-only proposal (`tainted: false`) with a fresh
    // untainted `SpaceContext` MUST replay cleanly and deliver `TAINT_SECRET_CONTENT`.
    let replayed_secret_tool = store
        .append_chat(fresh_untainted_agent.clone(), secret_prop_mutation)
        .await
        .expect("replaying secret-only proposal with clean context must succeed")
        .value;
    assert_eq!(replayed_secret_tool.seq, secret_tool.seq);
    assert!(
        fresh_untainted_agent.auth().taint().bits() & notarium_core::auth::TAINT_SECRET_CONTENT
            != 0,
        "replayed secret-only proposal must commit TAINT_SECRET_CONTENT"
    );

    // Post-admit state-disclosing `DomainError`s (`RevisionConflict` / `ResourceNotFound`)
    // on a tainted thread MUST commit `th.taint_mask()` via `PendingTaint::finish_boundary`.
    let stale_rev = notarium_core::ids::RevisionId::from_bytes([0xEE; 16]);
    let probe_append = owner_ctx(&scope, owner.clone());
    let mut bad_append = next_mutation(
        &scope,
        &owner,
        AppendChat {
            thread: thread.clone(),
            parent: secret_tool.seq,
            kind: ChatEntryKind::Human,
            body: ChatInputBody::Text("probe rev".into()),
            tool_calls: Vec::new(),
            compacts_through: None,
            egress_delta: None,
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
            referenced_notes: Vec::new(),
            tainted: false,
        },
    );
    bad_append.preconditions.revision = Some(stale_rev.clone());
    let bad_append_err = store.append_chat(probe_append.clone(), bad_append).await;
    assert!(matches!(
        bad_append_err,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    assert!(
        probe_append.auth().taint().bits() & notarium_core::auth::TAINT_SECRET_CONTENT != 0,
        "append_chat RevisionConflict on tainted thread must commit thread taint"
    );

    let probe_redact = owner_ctx(&scope, owner.clone());
    let bad_redact_err = store
        .redact_chat_entry(
            probe_redact.clone(),
            next_mutation(
                &scope,
                &owner,
                notarium_core::ports::RedactChatEntry {
                    thread: thread.clone(),
                    entry: secret_tool.seq,
                    expected_thread_revision: stale_rev.clone(),
                },
            ),
        )
        .await;
    assert!(matches!(
        bad_redact_err,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    assert!(
        probe_redact.auth().taint().bits() & notarium_core::auth::TAINT_SECRET_CONTENT != 0,
        "redact_chat_entry RevisionConflict on tainted thread must commit thread taint"
    );

    let probe_read = owner_ctx(&scope, owner.clone());
    let missing_leaf_err = store
        .read_chat(
            probe_read.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: ThreadEntrySeq::new(999).unwrap(),
                before: None,
                after: None,
                max_entries: PageLimit::new(4).unwrap(),
            },
        )
        .await;
    assert!(matches!(
        missing_leaf_err,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(
        probe_read.auth().taint().bits() & notarium_core::auth::TAINT_SECRET_CONTENT != 0,
        "read_chat missing leaf on tainted thread must commit thread taint"
    );

    // Reading the thread into a fresh context must observe ONLY `TAINT_SECRET_CONTENT` (not bit 0).
    let fresh_reader_1 = owner_ctx(&scope, owner.clone());
    let read_1 = store
        .read_chat(
            fresh_reader_1.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: secret_tool.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(4).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(read_1.thread.tainted);
    assert!(
        fresh_reader_1.auth().taint().bits() & notarium_core::auth::TAINT_SECRET_CONTENT != 0,
        "secret-only proposal thread must carry TAINT_SECRET_CONTENT"
    );
    assert!(
        !fresh_reader_1.auth().taint().has_external_read(),
        "secret-only proposal must NOT fabricate TAINT_EXTERNAL_SPACE"
    );

    // Explicit `AppendChat { tainted: true }` on that secret-tainted thread MUST set bit 0.
    let ext_entry = store
        .append_chat(
            agent,
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: secret_tool.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Explicit external read".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let fresh_reader_2 = owner_ctx(&scope, owner.clone());
    store
        .read_chat(
            fresh_reader_2.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: ext_entry.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(4).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(
        fresh_reader_2.auth().taint().bits() & notarium_core::auth::TAINT_SECRET_CONTENT != 0
            && fresh_reader_2.auth().taint().has_external_read(),
        "explicit AppendChat.tainted=true on a secret-tainted thread must set TAINT_EXTERNAL_SPACE alongside TAINT_SECRET_CONTENT"
    );

    // 2. Cross-Space shared 8 MiB `acquire_egress` anchor cap:
    //    Two Spaces each contribute ~4.4 MiB of distinct anchors (each Space alone passes),
    //    and combining both in one `acquire_egress` call exceeds 8 MiB -> `BudgetExceeded`.
    let (scope_a, owner_eg, _unused_thread_a) =
        setup(store, 0xf2, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let scope_b = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(0xf3),
            incarnation: sample_incarnation(0xf3),
            root_folder_id: sample_folder_id(0xf3),
            slug: "egress-cap-b".into(),
            kind: SpaceKind::Shared,
            owner: owner_eg.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;

    // Seed 20 distinct threads per Space, each with a valid `space_metadata` egress
    // anchor, then pad each anchor with 240 KiB of valid trailing JSON whitespace so
    // each Space totals ~4.8 MiB (< 8 MiB, fast JSON parse) while combining both Spaces
    // totals ~9.6 MiB (> 8 MiB `MAX_AGGREGATE_EGRESS_ANCHOR_BYTES` -> `BudgetExceeded`).
    let mut delta_a = BranchEgressScope::default();
    delta_a.space_metadata.insert(scope_a.space_id.clone());
    let mut delta_b = BranchEgressScope::default();
    delta_b.space_metadata.insert(scope_b.space_id.clone());
    let entries_per_space = 20u16;
    let mut origins_a = Vec::new();
    let mut origins_b = Vec::new();
    // 2a. Zero-taint oracle regression for `acquire_egress`: probing a foreign Space's
    //     nonexistent note in `origins` fails `ResourceNotFound` AND must commit
    //     `TAINT_EXTERNAL_SPACE` via `PendingTaint::finish_boundary`.
    {
        let mut grants = BTreeMap::new();
        grants.insert(
            scope_a.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        );
        grants.insert(
            scope_b.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: DocClass::all(),
                write_classes: BTreeSet::new(),
                project_root: None,
            },
        );
        let probe_parent = EngineAuthContext::for_human(VerifiedHuman::attest(
            owner_eg.clone(),
            GrantId::from_bytes([0xf4u8; 16]),
            grants.clone(),
            true,
        ));
        let probe_auth = probe_parent
            .for_agent_run(
                sample_run_id(0xf4),
                scope_a.space_id.clone(),
                ChatAudience::Personal,
                grants,
            )
            .unwrap();
        let probe_err = store
            .acquire_egress(
                AccountContext::new(probe_auth.clone(), make_budget()),
                notarium_core::ports::ProviderEgressRequest {
                    primary: scope_a.clone(),
                    project: None,
                    project_folders: BTreeSet::new(),
                    extra_spaces: BTreeSet::new(),
                    origins: vec![notarium_core::classes::ProviderOrigin::Note {
                        reference: NoteRef {
                            space_id: scope_b.space_id.clone(),
                            note_id: NoteId::from_bytes([0xf4; 16]),
                        },
                        revision: notarium_core::ids::RevisionId::from_bytes([0xf4; 16]),
                        digest: ContentDigest::from_bytes([0xf4; 32]),
                        placement: notarium_core::classes::NoteDisclosurePlacement {
                            class: DocClass::UserDoc,
                            project: None,
                        },
                    }],
                    approved_abilities: None,
                },
                notarium_core::ports::Cancellation::default(),
            )
            .await;
        assert!(matches!(
            probe_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        assert!(
            probe_auth.taint().has_external_read(),
            "acquire_egress post-boundary DomainError on foreign Space must commit TAINT_EXTERNAL_SPACE"
        );
    }
    for i in 0..entries_per_space {
        let mut ta_bytes = [0xf2u8; 16];
        ta_bytes[14..16].copy_from_slice(&i.to_be_bytes());
        let thread_a = ChatThreadId::from_bytes(ta_bytes);
        let run_a = AgentRunId::from_bytes(ta_bytes);
        store
            .create_chat(
                owner_ctx(&scope_a, owner_eg.clone()),
                next_mutation(
                    &scope_a,
                    &owner_eg,
                    CreateChat {
                        thread: thread_a.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner_eg.clone(),
                        project_folder: None,
                        title: format!("Egress Cap A {i}"),
                    },
                ),
            )
            .await
            .unwrap();
        let agent_a = claim_run(
            store,
            owner_ctx(&scope_a, owner_eg.clone()),
            ChatAudience::Personal,
            &thread_a,
            &run_a,
            ThreadEntrySeq::ZERO,
        )
        .await;
        let ea = store
            .append_chat(
                agent_a.clone(),
                next_mutation(
                    &scope_a,
                    &owner_eg,
                    AppendChat {
                        thread: thread_a.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text(format!("anchor a {i}")),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: Some(delta_a.clone()),
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let ca = store
            .read_chat_contents(
                agent_a,
                ChatContentRead {
                    thread: thread_a,
                    leaf: ea.seq,
                    entries: vec![ea.seq],
                },
            )
            .await
            .unwrap()
            .pop()
            .unwrap()
            .content;
        origins_a.push(ca.origin());

        let mut tb_bytes = [0xf3u8; 16];
        tb_bytes[14..16].copy_from_slice(&i.to_be_bytes());
        let thread_b = ChatThreadId::from_bytes(tb_bytes);
        let run_b = AgentRunId::from_bytes(tb_bytes);
        store
            .create_chat(
                owner_ctx(&scope_b, owner_eg.clone()),
                next_mutation(
                    &scope_b,
                    &owner_eg,
                    CreateChat {
                        thread: thread_b.clone(),
                        kind: ChatThreadKind::SpaceGroup,
                        owner: owner_eg.clone(),
                        project_folder: None,
                        title: format!("Egress Cap B {i}"),
                    },
                ),
            )
            .await
            .unwrap();
        let agent_b = claim_run(
            store,
            owner_ctx(&scope_b, owner_eg.clone()),
            ChatAudience::Shared,
            &thread_b,
            &run_b,
            ThreadEntrySeq::ZERO,
        )
        .await;
        let eb = store
            .append_chat(
                agent_b.clone(),
                next_mutation(
                    &scope_b,
                    &owner_eg,
                    AppendChat {
                        thread: thread_b.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text(format!("anchor b {i}")),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: Some(delta_b.clone()),
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let cb = store
            .read_chat_contents(
                agent_b,
                ChatContentRead {
                    thread: thread_b,
                    leaf: eb.seq,
                    entries: vec![eb.seq],
                },
            )
            .await
            .unwrap()
            .pop()
            .unwrap()
            .content;
        origins_b.push(cb.origin());
    }
    let json_pad = " ".repeat(240_000);
    for space_id in [&scope_a.space_id, &scope_b.space_id] {
        let updated = store
            .execute_diagnostic_write_sql_for_test(&format!(
                "UPDATE chat_entries SET branch_egress_json = branch_egress_json || '{json_pad}' WHERE space_id = '{}' AND branch_egress_json IS NOT NULL",
                space_id.as_str()
            ))
            .await
            .unwrap();
        assert_eq!(updated, u64::from(entries_per_space));
    }

    let grant = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let both_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner_eg,
        GrantId::from_bytes([0xf4; 16]),
        BTreeMap::from([
            (scope_a.space_id.clone(), grant.clone()),
            (scope_b.space_id.clone(), grant),
        ]),
        true,
    ));
    let account = || {
        let mut budget = make_budget();
        budget.remaining = Duration::from_secs(15);
        AccountContext::new(both_auth.clone(), budget)
    };

    let mut lease_a = store
        .acquire_egress(
            account(),
            ProviderEgressRequest {
                origins: origins_a.clone(),
                primary: scope_a.clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("single-Space ~4.4 MiB anchors must succeed");
    lease_a.close().await.unwrap();

    let mut lease_b = store
        .acquire_egress(
            account(),
            ProviderEgressRequest {
                origins: origins_b.clone(),
                primary: scope_b.clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("second single-Space ~4.4 MiB anchors must succeed");
    lease_b.close().await.unwrap();

    let mut combined = origins_a;
    combined.extend(origins_b);
    let combined_err = store
        .acquire_egress(
            account(),
            ProviderEgressRequest {
                origins: combined,
                primary: scope_a,
                project: None,
                extra_spaces: BTreeSet::from([scope_b.space_id]),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await;
    assert_validation_err(&combined_err.map(|_| ()), ValidationReason::BudgetExceeded);
}

async fn boundary_taint_and_taint_mask_invariants(store: &CanonicalStore) {
    use notarium_core::{
        auth::{PendingTaint, TAINT_EXTERNAL_SPACE, TAINT_SECRET_CONTENT},
        ports::{AccountContext, ProviderEgressCatalogPort, ProviderEgressRequest},
    };

    let owner = sample_principal_id(0xe1);
    let primary_scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(0xe1),
            incarnation: sample_incarnation(0xe1),
            root_folder_id: sample_folder_id(0xe1),
            slug: "boundary-taint-primary".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let foreign_scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(0xe2),
            incarnation: sample_incarnation(0xe2),
            root_folder_id: sample_folder_id(0xe2),
            slug: "boundary-taint-foreign".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let owner_primary = owner_ctx(&primary_scope, owner.clone());

    // 1. `acquire_egress` stages Space-boundary taint for ALL `disclosure_spaces`
    // (including `extra_spaces`) before downstream error paths such as missing `project`.
    let grant = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let grants = BTreeMap::from([
        (primary_scope.space_id.clone(), grant.clone()),
        (foreign_scope.space_id.clone(), grant),
    ]);
    let human_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0xe1; 16]),
        grants.clone(),
        true,
    ));
    let agent_auth = human_auth
        .for_agent_run(
            sample_run_id(0xe1),
            primary_scope.space_id.clone(),
            ChatAudience::Personal,
            grants,
        )
        .unwrap();
    let egress_err = store
        .acquire_egress(
            AccountContext::new(agent_auth.clone(), make_budget()),
            ProviderEgressRequest {
                origins: Vec::new(),
                primary: primary_scope.clone(),
                project: Some(FolderRef {
                    space_id: primary_scope.space_id.clone(),
                    folder_id: sample_folder_id(0xef),
                }),
                extra_spaces: BTreeSet::from([foreign_scope.space_id.clone()]),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            egress_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "missing foreign project_folder must fail ResourceNotFound, got {:?}",
        egress_err.map(|_| ())
    );
    assert!(
        agent_auth.taint().has_external_read(),
        "acquire_egress must commit external boundary taint on error when foreign Space is in disclosure set"
    );

    // 1b. `acquire_egress` `Ok` path MUST also commit Space-boundary taint for
    // foreign `extra_spaces` and foreign `primary`+`project` even when `origins` is empty.
    let ok_extra_auth = human_auth
        .for_agent_run(
            sample_run_id(0xe2),
            primary_scope.space_id.clone(),
            ChatAudience::Personal,
            human_auth.spaces().clone(),
        )
        .unwrap();
    let mut extra_lease = store
        .acquire_egress(
            AccountContext::new(ok_extra_auth.clone(), make_budget()),
            ProviderEgressRequest {
                origins: Vec::new(),
                primary: primary_scope.clone(),
                project: None,
                extra_spaces: BTreeSet::from([foreign_scope.space_id.clone()]),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("acquire_egress Ok with foreign extra_spaces must succeed");
    assert!(
        ok_extra_auth.taint().has_external_read(),
        "acquire_egress Ok with foreign extra_spaces and empty origins must commit TAINT_EXTERNAL_SPACE"
    );
    extra_lease.close().await.unwrap();

    let foreign_rec = store.read_space(&foreign_scope.space_id).await.unwrap();
    let foreign_proj_id = sample_folder_id(0xee);
    store
        .create_folder(CreateFolderSpec {
            scope: foreign_scope.clone(),
            active_epoch: foreign_rec.active_epoch,
            folder_id: foreign_proj_id.clone(),
            parent: None,
            slug: "foreign-ok-proj".into(),
            display_name: "Foreign Ok Project".into(),
            is_project: true,
            project_slug: Some("foreign-ok-proj".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let ok_proj_auth = human_auth
        .for_agent_run(
            sample_run_id(0xe3),
            primary_scope.space_id.clone(),
            ChatAudience::Personal,
            human_auth.spaces().clone(),
        )
        .unwrap();
    let mut proj_lease = store
        .acquire_egress(
            AccountContext::new(ok_proj_auth.clone(), make_budget()),
            ProviderEgressRequest {
                origins: Vec::new(),
                primary: foreign_scope.clone(),
                project: Some(FolderRef {
                    space_id: foreign_scope.space_id.clone(),
                    folder_id: foreign_proj_id.clone(),
                }),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::from([foreign_proj_id]),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("acquire_egress Ok with foreign primary+project must succeed");
    assert!(
        ok_proj_auth.taint().has_external_read(),
        "acquire_egress Ok with foreign primary+project and empty origins must commit TAINT_EXTERNAL_SPACE"
    );
    proj_lease.close().await.unwrap();

    // 2. `ReplayPolicy::Chat`: `IdempotencyKeyReused` commits exact thread taint mask
    // on tainted threads (`TAINT_SECRET_CONTENT` without fabricating `TAINT_EXTERNAL_SPACE`),
    // while leaving clean threads at 0 taint.
    let tainted_thread = sample_thread_id(0xe3);
    let clean_thread = sample_thread_id(0xe4);
    for (tid, title) in [
        (&tainted_thread, "Secret tainted"),
        (&clean_thread, "Clean thread"),
    ] {
        store
            .create_chat(
                owner_primary.clone(),
                next_mutation(
                    &primary_scope,
                    &owner,
                    CreateChat {
                        thread: tid.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner.clone(),
                        project_folder: None,
                        title: title.into(),
                    },
                ),
            )
            .await
            .unwrap();
    }
    let secret_writer = owner_ctx(&primary_scope, owner.clone());
    PendingTaint::from_bits(TAINT_SECRET_CONTENT).commit(secret_writer.auth());
    let tainted_mut = next_mutation(
        &primary_scope,
        &owner,
        AppendChat {
            thread: tainted_thread.clone(),
            parent: ThreadEntrySeq::ZERO,
            kind: ChatEntryKind::Human,
            body: ChatInputBody::Text("secret turn".into()),
            referenced_notes: Vec::new(),
            tool_calls: Vec::new(),
            compacts_through: None,
            egress_delta: None,
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
            tainted: false,
        },
    );
    let tainted_id = tainted_mut.identity.clone();
    store.append_chat(secret_writer, tainted_mut).await.unwrap();

    let tainted_reuse_ctx = owner_ctx(&primary_scope, owner.clone());
    let mut diff_tainted_id = tainted_id;
    diff_tainted_id.hash = ContentDigest::from_bytes([0xfe; 32]);
    let reused_tainted = store
        .append_chat(
            tainted_reuse_ctx.clone(),
            Mutation {
                identity: diff_tainted_id,
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: tainted_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("different payload".into()),
                    referenced_notes: Vec::new(),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    tainted: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            reused_tainted,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ),
        "expected IdempotencyKeyReused on tainted thread, got {reused_tainted:?}"
    );
    assert_eq!(
        tainted_reuse_ctx.auth().taint().bits(),
        TAINT_SECRET_CONTENT,
        "IdempotencyKeyReused on a secret-tainted thread must commit exact TAINT_SECRET_CONTENT"
    );

    let clean_mut = next_mutation(
        &primary_scope,
        &owner,
        AppendChat {
            thread: clean_thread.clone(),
            parent: ThreadEntrySeq::ZERO,
            kind: ChatEntryKind::Human,
            body: ChatInputBody::Text("clean turn".into()),
            referenced_notes: Vec::new(),
            tool_calls: Vec::new(),
            compacts_through: None,
            egress_delta: None,
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
            tainted: false,
        },
    );
    let clean_id = clean_mut.identity.clone();
    store
        .append_chat(owner_primary.clone(), clean_mut)
        .await
        .unwrap();

    let clean_reuse_ctx = owner_ctx(&primary_scope, owner.clone());
    let mut diff_clean_id = clean_id;
    diff_clean_id.hash = ContentDigest::from_bytes([0xfd; 32]);
    let reused_clean = store
        .append_chat(
            clean_reuse_ctx.clone(),
            Mutation {
                identity: diff_clean_id,
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: clean_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("different clean payload".into()),
                    referenced_notes: Vec::new(),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    tainted: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            reused_clean,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ),
        "expected IdempotencyKeyReused on clean thread, got {reused_clean:?}"
    );
    assert_eq!(
        clean_reuse_ctx.auth().taint().bits(),
        0,
        "IdempotencyKeyReused on a clean thread must leave caller untainted"
    );

    // 3. `ChangeRead::Seed` propagates exact `TAINT_SECRET_CONTENT` from live
    // `chat_threads.ext_space_tainted_mask` WITHOUT fabricating `TAINT_EXTERNAL_SPACE`.
    let seed_ctx = owner_ctx(&primary_scope, owner.clone());
    let cutoff = store
        .read_space(&primary_scope.space_id)
        .await
        .unwrap()
        .last_seq;
    let ChangeReadResult::Seed(seed) = store
        .read_changes(
            seed_ctx.clone(),
            ChangeRead::Seed {
                scope: primary_scope.clone(),
                cutoff: Some(cutoff),
                limit: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected seed");
    };
    assert!(
        seed.threads.iter().any(|t| t.id == tainted_thread),
        "seed must include secret-tainted thread"
    );
    assert_eq!(
        seed_ctx.auth().taint().bits(),
        TAINT_SECRET_CONTENT,
        "ChangeRead::Seed must propagate exact TAINT_SECRET_CONTENT without TAINT_EXTERNAL_SPACE"
    );
    assert_eq!(
        seed_ctx.auth().taint().bits() & TAINT_EXTERNAL_SPACE,
        0,
        "ChangeRead::Seed must not fabricate TAINT_EXTERNAL_SPACE for secret-only thread"
    );

    // 4. `queue::finish` (`recover_active_run` / `finish_run_if_queue_empty`):
    //    - `InvalidAuthority` after thread admission (calling `recover_active_run`
    //      against a live current-writer claim) commits exact `TAINT_SECRET_CONTENT`.
    //    - `ClosingClaimRelease` on an Archived foreign Space for an unrelated run with no
    //      cancelled inputs fails `ResourceNotFound` and preserves zero-taint discard.
    let run_owner = sample_run_id(0xe5);
    let _claimed_agent = claim_run(
        store,
        owner_ctx(&primary_scope, owner.clone()),
        ChatAudience::Personal,
        &tainted_thread,
        &run_owner,
        ThreadEntrySeq::new(1).unwrap(),
    )
    .await;
    let recover_ctx = owner_ctx(&primary_scope, owner.clone());
    let recover_err = store
        .recover_active_run(
            recover_ctx.clone(),
            ChatRunRequest {
                thread: tainted_thread,
                expected_run: run_owner,
            },
        )
        .await;
    assert_validation_err(&recover_err, ValidationReason::InvalidAuthority);
    assert_eq!(
        recover_ctx.auth().taint().bits(),
        TAINT_SECRET_CONTENT,
        "post-admission InvalidAuthority on tainted thread must commit exact TAINT_SECRET_CONTENT"
    );

    let shared_closing_scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(0xe8),
            incarnation: sample_incarnation(0xe8),
            root_folder_id: sample_folder_id(0xe8),
            slug: "boundary-taint-closing-shared".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let shared_closing_thread = sample_thread_id(0xe8);
    let shared_owner_ctx = owner_ctx(&shared_closing_scope, owner.clone());
    store
        .create_chat(
            shared_owner_ctx.clone(),
            next_mutation(
                &shared_closing_scope,
                &owner,
                CreateChat {
                    thread: shared_closing_thread.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Closing Shared Thread".into(),
                },
            ),
        )
        .await
        .unwrap();
    let shared_run = sample_run_id(0xe8);
    let claimed_shared_agent = claim_run(
        store,
        shared_owner_ctx,
        ChatAudience::Shared,
        &shared_closing_thread,
        &shared_run,
        ThreadEntrySeq::ZERO,
    )
    .await;
    let unrelated_run = sample_run_id(0xe6);
    let cross_grants = BTreeMap::from([
        (
            primary_scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
        (
            shared_closing_scope.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
    ]);
    Box::pin(async {
        use notarium_canonical::test_pause::pause_once;
        use notarium_core::classes::ProviderOrigin;
        let auth = || {
            EngineAuthContext::for_human(VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([0xe9; 16]),
                cross_grants.clone(),
                true,
            ))
            .for_agent_run(
                sample_run_id(0xe9),
                primary_scope.space_id.clone(),
                ChatAudience::Personal,
                cross_grants.clone(),
            )
            .unwrap()
        };
        let projects = |history| ProviderOrigin::SpaceProjects {
            history,
            digest: ContentDigest::from_bytes([1; 32]),
        };
        let current = projects(shared_closing_scope.clone());
        let mut stale = shared_closing_scope.clone();
        stale.incarnation = sample_incarnation(0xe9);
        let old = projects(stale);
        for origins in [vec![current.clone(), old.clone()], vec![old, current]] {
            let agent = auth();
            let lease = store
                .acquire_egress(
                    AccountContext::new(agent.clone(), make_budget()),
                    ProviderEgressRequest {
                        origins,
                        primary: primary_scope.clone(),
                        project: None,
                        extra_spaces: BTreeSet::new(),
                        project_folders: BTreeSet::new(),
                        approved_abilities: None,
                    },
                    Cancellation::default(),
                )
                .await;
            assert_validation_err(
                &lease.map(|_| ()),
                ValidationReason::HistoryIncarnationMismatch,
            );
            assert!(!agent.taint().is_tainted());
        }
        // One note guarantees a second transaction for the thread phase.
        store
            .create_note(
                owner_ctx(&shared_closing_scope, owner.clone()),
                next_mutation(
                    &shared_closing_scope,
                    &owner,
                    CreateNote {
                        note: sample_note_id(0xe9),
                        parent: None,
                        slug: "seed-boundary".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Seed boundary".into(),
                        folder_page: false,
                    },
                ),
            )
            .await
            .unwrap();
        let agent = auth();
        let ctx =
            SpaceContext::new(agent.clone(), shared_closing_scope.clone(), make_budget()).unwrap();
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let page = pause_once(
            barrier.clone(),
            store.read_changes(
                ctx,
                ChangeRead::Seed {
                    scope: shared_closing_scope.clone(),
                    cutoff: None,
                    limit: PageLimit::new(8).unwrap(),
                },
            ),
        );
        let close = async {
            barrier.wait().await;
            store
                .change_lifecycle(
                    make_budget(),
                    AccountCommandIdentity {
                        owner: owner.clone(),
                        actor: owner.clone(),
                        key: CommandKey::from_bytes([0xe7; 16]),
                        hash: ContentDigest::from_bytes([0xe7; 32]),
                        expected: notarium_core::ids::ControlRevision::ZERO,
                    },
                    shared_closing_scope.clone(),
                    SpaceLifecycle::Archived,
                )
                .await
                .unwrap();
            barrier.wait().await;
        };
        let (read, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(page, close)
        })
        .await
        .unwrap();
        assert!(matches!(
            read,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        assert_eq!(agent.taint().bits(), TAINT_EXTERNAL_SPACE);
    })
    .await;
    let unrelated_agent_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0xe6; 16]),
        cross_grants.clone(),
        true,
    ))
    .for_agent_run(
        unrelated_run.clone(),
        primary_scope.space_id.clone(),
        ChatAudience::Personal,
        cross_grants,
    )
    .unwrap();
    let unrelated_closing_ctx = SpaceContext::new(
        unrelated_agent_auth,
        shared_closing_scope.clone(),
        make_budget(),
    )
    .unwrap();
    let closing_miss = store
        .finish_run_if_queue_empty(
            unrelated_closing_ctx.clone(),
            ChatRunRequest {
                thread: shared_closing_thread.clone(),
                expected_run: unrelated_run,
            },
        )
        .await;
    assert!(
        matches!(
            closing_miss,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "foreign-pinned run on Archived Space must fail SpaceReadOnly uniformly with Active Space, got {closing_miss:?}"
    );
    assert_eq!(
        unrelated_closing_ctx.auth().taint().bits(),
        0,
        "foreign-pinned run miss on an Archived foreign Space must preserve zero-taint discard"
    );
    let closing_ok = store
        .finish_run_if_queue_empty(
            claimed_shared_agent,
            ChatRunRequest {
                thread: shared_closing_thread,
                expected_run: shared_run,
            },
        )
        .await
        .unwrap();
    assert_eq!(closing_ok.outcome, FinishChatRunOutcome::Cleared);
}

#[tokio::test]
async fn chat_anchor_invariants_v1_tool_calls_and_appended_replay_guards() {
    let root = TempDataRoot::new("chat-anchor-invariants-and-v1-calls");
    let cfg = CanonicalConfig::local_default(sample_installation_id(0xb7), root.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let (scope, owner, thread) =
        setup(&store, 0xb7, SpaceKind::Personal, ChatThreadKind::Personal).await;
    let ctx = owner_ctx(&scope, owner.clone());

    // 1. Submit initial human entry via `submit_user_chat_input` so we can test
    //    `StoredCommittedChatEntryV1::verify_replayed` on `Appended` replay.
    let submit_cmd = SubmitUserChatInput {
        identity: CommandIdentity {
            scope: scope.clone(),
            actor: owner.clone(),
            key: CommandKey::from_bytes([0xb7; 16]),
            hash: ContentDigest::from_bytes([0xb7; 32]),
        },
        id: PendingInputId::from_bytes([0xb7; 16]),
        thread: thread.clone(),
        expected_leaf: ThreadEntrySeq::ZERO,
        body: "hello".into(),
        mentions_agent: false,
    };
    let submitted = store
        .submit_user_chat_input(ctx.clone(), submit_cmd.clone())
        .await
        .unwrap();
    let SubmitUserChatOutcome::Appended(human) = submitted else {
        panic!("expected Appended outcome on idle thread");
    };
    let run_id = AgentRunId::from_bytes([0xb7; 16]);
    let agent_auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0xb7; 16]),
        ctx.auth().spaces().clone(),
        false,
    ))
    .for_agent_run(
        run_id.clone(),
        scope.space_id.clone(),
        ChatAudience::Personal,
        ctx.auth().spaces().clone(),
    )
    .unwrap();
    let agent_ctx = SpaceContext::new(agent_auth, scope.clone(), make_budget()).unwrap();
    store
        .claim_active_run(
            agent_ctx.clone(),
            ClaimChatRun {
                thread: thread.clone(),
                run: run_id.clone(),
                expected_leaf: human.value.seq,
                previous_run: None,
            },
        )
        .await
        .unwrap();

    // Append a Model entry with a single v1 tool call.
    let valid_call = CommandKey::from_bytes([0xb8; 16]);
    let other_call = CommandKey::from_bytes([0xb9; 16]);
    let mut parent_scope = BranchEgressScope::default();
    parent_scope.space_metadata.insert(scope.space_id.clone());
    let model = store
        .append_chat(
            agent_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: human.value.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("calling tool".into()),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(valid_call.to_string()).unwrap(),
                        name: "get_note".into(),
                        arguments: BTreeMap::new(),
                    }],
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    egress_delta: Some(parent_scope.clone()),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;

    // 2. Legacy CommandKey on `ChatEntryKind::Tool` must be rejected by `prepare`.
    for legacy_key in ["abcdefghijkl", "0123456789abcdef"] {
        let err = store
            .append_chat(
                agent_ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        thread: thread.clone(),
                        parent: model.seq,
                        kind: ChatEntryKind::Tool {
                            call_id: CommandKey::parse(legacy_key).unwrap(),
                        },
                        body: ChatInputBody::Text("ok".into()),
                        tool_calls: Vec::new(),
                        interruption: None,
                        compacts_through: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        referenced_notes: Vec::new(),
                        egress_delta: None,
                        tainted: false,
                    },
                ),
            )
            .await
            .expect_err("legacy CommandKey on Tool entry must be rejected");
        assert!(
            matches!(err, PortError::Domain(DomainError::ValidationFailed { .. })),
            "expected ValidationFailed for legacy Tool call_id {legacy_key}, got {err:?}"
        );
    }

    // 3. Proposal referencing a call_id NOT in parent ModelTurn.tool_calls must fail
    //    (with a valid proposed_effect + tainted so prepare passes and reaches
    //    `find_proposal_model_entry_tx`), while the declared `valid_call` succeeds.
    let bad_prop_err = store
        .append_chat(
            agent_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: model.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: other_call.clone(),
                    },
                    body: ChatInputBody::Text("proposed".into()),
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: Some("{\"ops\":[]}".into()),
                    proposed_effect: Some(notarium_core::ports::ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    egress_delta: None,
                    tainted: true,
                },
            ),
        )
        .await
        .expect_err("proposal call_id absent from parent ModelTurn.tool_calls must fail");
    assert!(
        matches!(
            bad_prop_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "expected ValidationFailed(InvalidState) for orphan proposal call_id, got {bad_prop_err:?}"
    );
    let ok_inline_prop = store
        .append_chat(
            agent_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: model.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: valid_call.clone(),
                    },
                    body: ChatInputBody::Text("proposed valid".into()),
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: Some("{\"ops\":[]}".into()),
                    proposed_effect: Some(notarium_core::ports::ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    egress_delta: None,
                    tainted: true,
                },
            ),
        )
        .await
        .expect("proposal referencing declared inline ModelTurn call_id must succeed")
        .value;

    // Commit a valid Tool entry with an expanded egress anchor, followed by a
    // Model entry with `egress_delta: None` that indirectly inherits the Tool's anchor.
    let mut child_scope = parent_scope.clone();
    child_scope.space_projects.insert(scope.space_id.clone());
    let tool_cmd = next_mutation(
        &scope,
        &owner,
        AppendChat {
            thread: thread.clone(),
            parent: ok_inline_prop.seq,
            kind: ChatEntryKind::Tool {
                call_id: valid_call,
            },
            body: ChatInputBody::Text("tool output".into()),
            tool_calls: Vec::new(),
            interruption: None,
            compacts_through: None,
            proposed_diff: None,
            proposed_effect: None,
            referenced_notes: Vec::new(),
            egress_delta: Some(child_scope),
            tainted: false,
        },
    );
    let tool = store
        .append_chat(agent_ctx.clone(), tool_cmd.clone())
        .await
        .unwrap()
        .value;
    let inherited_model = store
        .append_chat(
            agent_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: tool.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("inherited follow-up".into()),
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    egress_delta: None,
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;

    // 3b. CAS-backed ModelTurn (>32 KiB body stored out-of-line in CAS,
    //     inline_text IS NULL): proposal call_id verification must still reject
    //     an undeclared call_id and accept the declared call_id.
    let cas_valid_call = CommandKey::from_bytes([0xba; 16]);
    let cas_model = store
        .append_chat(
            agent_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: inherited_model.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("m".repeat(40 * 1024)),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(cas_valid_call.to_string()).unwrap(),
                        name: "create_note".into(),
                        arguments: BTreeMap::new(),
                    }],
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    egress_delta: None,
                    tainted: false,
                },
            ),
        )
        .await
        .expect("large >32 KiB CAS-backed ModelTurn must commit")
        .value;
    let cas_bad_err = store
        .append_chat(
            agent_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: cas_model.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: other_call,
                    },
                    body: ChatInputBody::Text("cas orphan proposal".into()),
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: Some("{\"ops\":[]}".into()),
                    proposed_effect: Some(notarium_core::ports::ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    egress_delta: None,
                    tainted: true,
                },
            ),
        )
        .await
        .expect_err("proposal call_id absent from CAS-backed ModelTurn.tool_calls must fail");
    assert!(
        matches!(
            cas_bad_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "expected ValidationFailed(InvalidState) for CAS-backed orphan proposal call_id, got {cas_bad_err:?}"
    );
    let cas_ok_prop = store
        .append_chat(
            agent_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: cas_model.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: cas_valid_call,
                    },
                    body: ChatInputBody::Text("cas valid proposal".into()),
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: Some("{\"ops\":[]}".into()),
                    proposed_effect: Some(notarium_core::ports::ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    egress_delta: None,
                    tainted: true,
                },
            ),
        )
        .await
        .expect("proposal referencing declared CAS-backed ModelTurn call_id must succeed")
        .value;

    let db_path = root.data_root().canonical();
    let conn = rusqlite::Connection::open(&db_path).unwrap();

    // 4. Tampering `human_origin = 0` on a `kind = 'human'` entry must fail read_chat_contents.
    conn.execute(
        "UPDATE chat_entries SET human_origin = 0 WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
        rusqlite::params![
            scope.space_id.as_str(),
            thread.as_str(),
            human.value.seq.get() as i64
        ],
    )
    .unwrap();
    let human_origin_err = store
        .read_chat_contents(
            ctx.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: tool.seq,
                entries: vec![human.value.seq, tool.seq],
            },
        )
        .await
        .expect_err("kind='human' with human_origin=0 must fail closed");
    assert!(
        matches!(human_origin_err, PortError::Internal(_)),
        "expected Internal on human_origin=0 for human entry, got {human_origin_err:?}"
    );
    conn.execute(
        "UPDATE chat_entries SET human_origin = 1 WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
        rusqlite::params![
            scope.space_id.as_str(),
            thread.as_str(),
            human.value.seq.get() as i64
        ],
    )
    .unwrap();

    // 5. Tampering `human_origin = 1` on a `branch_egress_json` anchor must fail closed.
    conn.execute(
        "UPDATE chat_entries SET human_origin = 1 WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
        rusqlite::params![scope.space_id.as_str(), thread.as_str(), model.seq.get() as i64],
    )
    .unwrap();
    let anchor_human_err = store
        .read_chat_contents(
            ctx.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: tool.seq,
                entries: vec![tool.seq],
            },
        )
        .await
        .expect_err("anchor with human_origin=1 must fail closed");
    assert!(
        matches!(anchor_human_err, PortError::Internal(_)),
        "expected Internal on anchor with human_origin=1, got {anchor_human_err:?}"
    );
    conn.execute(
        "UPDATE chat_entries SET human_origin = 0 WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
        rusqlite::params![scope.space_id.as_str(), thread.as_str(), model.seq.get() as i64],
    )
    .unwrap();

    // 6. Tampering child's own `branch_egress_json` to drop parent's `space_metadata` witness
    //    must fail closed (`!child.contains_all(parent)`) BOTH when reading `tool.seq`
    //    directly AND when reading `inherited_model.seq` which only indirectly inherits `tool`.
    let orig_tool_json: String = conn
        .query_row(
            "SELECT branch_egress_json FROM chat_entries WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
            rusqlite::params![scope.space_id.as_str(), thread.as_str(), tool.seq.get() as i64],
            |r| r.get(0),
        )
        .unwrap();
    let mut non_monotone = BranchEgressScope::default();
    non_monotone.space_projects.insert(scope.space_id.clone());
    let non_monotone_json = serde_json::to_string(&non_monotone).unwrap();
    conn.execute(
        "UPDATE chat_entries SET branch_egress_json = ?4 WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
        rusqlite::params![
            scope.space_id.as_str(),
            thread.as_str(),
            tool.seq.get() as i64,
            non_monotone_json
        ],
    )
    .unwrap();
    let dropped_parent_err = store
        .read_chat_contents(
            ctx.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: tool.seq,
                entries: vec![tool.seq],
            },
        )
        .await
        .expect_err("child own anchor dropping parent witness must fail closed");
    assert!(
        matches!(dropped_parent_err, PortError::Internal(_)),
        "expected Internal when child anchor drops parent witness, got {dropped_parent_err:?}"
    );
    let indirect_err = store
        .read_chat_contents(
            ctx.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: inherited_model.seq,
                entries: vec![inherited_model.seq],
            },
        )
        .await
        .expect_err("indirectly inherited anchor dropping ancestor witness must fail closed");
    assert!(
        matches!(indirect_err, PortError::Internal(_)),
        "expected Internal when indirectly inherited anchor drops parent witness, got {indirect_err:?}"
    );
    conn.execute(
        "UPDATE chat_entries SET branch_egress_json = ?4 WHERE space_id = ?1 AND thread_id = ?2 AND entry_seq = ?3",
        rusqlite::params![
            scope.space_id.as_str(),
            thread.as_str(),
            tool.seq.get() as i64,
            orig_tool_json
        ],
    )
    .unwrap();

    // 6b. Replaying `append_chat` for `tool_cmd` must succeed intact and fail
    //     closed with `Internal` if its stored receipt has a tampered `call_id`
    //     (`ReplayPolicy::Chat` now pins `expected_leaf` + `expected_kind`).
    let intact_tool_replay = store
        .append_chat(agent_ctx.clone(), tool_cmd.clone())
        .await
        .expect("intact append_chat replay must succeed");
    assert!(intact_tool_replay.replayed);
    assert_eq!(intact_tool_replay.value.seq, tool.seq);
    let tampered_call = CommandKey::from_bytes([0xcc; 16]);
    let tool_call_str = match &tool_cmd.input.kind {
        ChatEntryKind::Tool { call_id } => call_id.as_str().to_owned(),
        _ => unreachable!(),
    };
    assert_eq!(tool_call_str.len(), tampered_call.as_str().len());
    let (tool_pid, _tool_sanitized): (Option<String>, Vec<u8>) = conn
        .query_row(
            "SELECT response_payload_id, sanitized_envelope_msgpack
             FROM command_receipts WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![scope.space_id.as_str(), tool_cmd.identity.key.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let tool_pid = tool_pid.expect("append_chat receipt must have response_payload_id");
    let tool_detail: Vec<u8> = conn
        .query_row(
            "SELECT effect_msgpack FROM change_payloads WHERE space_id = ?1 AND payload_id = ?2",
            rusqlite::params![scope.space_id.as_str(), &tool_pid],
            |r| r.get(0),
        )
        .unwrap();
    let swap_call = |mut buf: Vec<u8>| -> Vec<u8> {
        let needle = tool_call_str.as_bytes();
        let repl = tampered_call.as_str().as_bytes();
        let pos = buf
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("expected tool call_id in stored append_chat change_payloads detail");
        buf[pos..pos + needle.len()].copy_from_slice(repl);
        buf
    };
    conn.execute(
        "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
        rusqlite::params![
            scope.space_id.as_str(),
            &tool_pid,
            swap_call(tool_detail.clone())
        ],
    )
    .unwrap();
    let tampered_call_err = store
        .append_chat(agent_ctx.clone(), tool_cmd.clone())
        .await
        .expect_err("append_chat replay with tampered Tool call_id must fail closed");
    assert!(
        matches!(tampered_call_err, PortError::Internal(_)),
        "expected Internal on append_chat replay with tampered Tool call_id, got {tampered_call_err:?}"
    );
    conn.execute(
        "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
        rusqlite::params![scope.space_id.as_str(), &tool_pid, tool_detail.clone()],
    )
    .unwrap();

    // 6c. Separately tamper `parent` inside `tool_cmd`'s stored `append_chat`
    //     receipt (from `ok_inline_prop.seq` to `human.value.seq`) so removing
    //     `expected_leaf` on `ReplayPolicy::Chat` fails this test.
    let mut bad_parent_val: serde_json::Value =
        rmp_serde::from_slice(&tool_detail).expect("decode stored append_chat msgpack");
    assert_eq!(
        bad_parent_val["value"]["parent"].as_u64(),
        Some(ok_inline_prop.seq.get())
    );
    bad_parent_val["value"]["parent"] = serde_json::json!(human.value.seq.get());
    let bad_parent_bytes = rmp_serde::to_vec_named(&bad_parent_val).unwrap();
    conn.execute(
        "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
        rusqlite::params![scope.space_id.as_str(), &tool_pid, bad_parent_bytes],
    )
    .unwrap();
    let tampered_tool_parent_err = store
        .append_chat(agent_ctx.clone(), tool_cmd.clone())
        .await
        .expect_err("append_chat replay with tampered parent must fail closed");
    assert!(
        matches!(tampered_tool_parent_err, PortError::Internal(_)),
        "expected Internal on append_chat replay with tampered parent, got {tampered_tool_parent_err:?}"
    );
    conn.execute(
        "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
        rusqlite::params![scope.space_id.as_str(), &tool_pid, tool_detail.clone()],
    )
    .unwrap();

    // 6d. Tampering stored `kind` to `Redacted` while leaving `Inline` body
    //     intact must fail closed in `verify_replayed_chat_entry` (preventing
    //     `Redacted` from bypassing kind/body consistency checks).
    let tool_kind_val: serde_json::Value =
        rmp_serde::from_slice(&tool_detail).expect("decode stored append_chat msgpack");
    let mut bad_redacted_val = tool_kind_val;
    bad_redacted_val["value"]["kind"] = serde_json::json!("Redacted");
    let bad_redacted_bytes = rmp_serde::to_vec_named(&bad_redacted_val).unwrap();
    conn.execute(
        "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
        rusqlite::params![scope.space_id.as_str(), &tool_pid, bad_redacted_bytes],
    )
    .unwrap();
    let redacted_bypass_err = store
        .append_chat(agent_ctx.clone(), tool_cmd.clone())
        .await
        .expect_err("append_chat replay with Redacted kind and Inline body must fail closed");
    assert!(
        matches!(redacted_bypass_err, PortError::Internal(_)),
        "expected Internal on Redacted kind with Inline body, got {redacted_bypass_err:?}"
    );
    conn.execute(
        "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
        rusqlite::params![scope.space_id.as_str(), &tool_pid, tool_detail],
    )
    .unwrap();

    // 6e. Pre-tx >32 KiB CAS `ModelTurn` verification must gate on AgentRun
    //     and admission before reading the CAS blob or staging thread taint:
    //     a non-AgentRun caller with an orphan proposal call_id against the
    //     CAS-backed ModelTurn must get `AccessDenied` (not `InvalidState`)
    //     and keep clean taint.
    let non_agent_ctx = SpaceContext::new(
        ctx.auth().with_staged_taint(),
        scope.clone(),
        ctx.budget.clone(),
    )
    .unwrap();
    let non_agent_err = store
        .append_chat(
            non_agent_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: cas_model.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: CommandKey::from_bytes([0xde; 16]),
                    },
                    body: ChatInputBody::Text("non-agent cas proposal".into()),
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: Some("{\"ops\":[]}".into()),
                    proposed_effect: Some(notarium_core::ports::ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    egress_delta: None,
                    tainted: true,
                },
            ),
        )
        .await
        .expect_err("non-AgentRun proposal against CAS-backed ModelTurn must fail admission");
    assert!(
        matches!(
            non_agent_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidAuthority
        ),
        "expected InvalidAuthority (not InvalidState) for non-AgentRun CAS proposal, got {non_agent_err:?}"
    );
    assert!(
        !non_agent_ctx.auth().taint().has_external_read(),
        "rejected non-AgentRun CAS proposal must not stage thread taint"
    );

    // 7. Replaying `submit_user_chat_input` (`Appended`) when the stored
    //    `command_receipts` envelope has a tampered `author` or `parent` must
    //    fail closed in `StoredCommittedChatEntryV1::verify_replayed`.
    let other_actor = PrincipalId::from_bytes([0xee; 16]);
    assert_eq!(owner.as_str().len(), other_actor.as_str().len());
    let replace_bytes = |mut buf: Vec<u8>, needle: &[u8], repl: &[u8]| -> Vec<u8> {
        assert_eq!(needle.len(), repl.len());
        let pos = buf
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("expected needle in stored receipt msgpack");
        buf[pos..pos + needle.len()].copy_from_slice(repl);
        buf
    };
    let (orig_payload_id, orig_sanitized): (Option<String>, Vec<u8>) = conn
        .query_row(
            "SELECT response_payload_id, sanitized_envelope_msgpack
             FROM command_receipts WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![scope.space_id.as_str(), submit_cmd.identity.key.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let orig_detail: Option<Vec<u8>> = orig_payload_id.as_ref().map(|pid| {
        conn.query_row(
            "SELECT effect_msgpack FROM change_payloads WHERE space_id = ?1 AND payload_id = ?2",
            rusqlite::params![scope.space_id.as_str(), pid],
            |r| r.get(0),
        )
        .unwrap()
    });
    let bad_author_sanitized = replace_bytes(
        orig_sanitized.clone(),
        owner.as_str().as_bytes(),
        other_actor.as_str().as_bytes(),
    );
    conn.execute(
        "UPDATE command_receipts SET sanitized_envelope_msgpack = ?3
         WHERE space_id = ?1 AND idempotency_key = ?2",
        rusqlite::params![
            scope.space_id.as_str(),
            submit_cmd.identity.key.as_str(),
            bad_author_sanitized
        ],
    )
    .unwrap();
    if let (Some(pid), Some(detail)) = (&orig_payload_id, &orig_detail) {
        let bad_detail = replace_bytes(
            detail.clone(),
            owner.as_str().as_bytes(),
            other_actor.as_str().as_bytes(),
        );
        conn.execute(
            "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
            rusqlite::params![scope.space_id.as_str(), pid, bad_detail],
        )
        .unwrap();
    }
    let replay_author_err = store
        .submit_user_chat_input(ctx.clone(), submit_cmd.clone())
        .await
        .expect_err("Appended replay with mismatched stored author must fail closed");
    assert!(
        matches!(replay_author_err, PortError::Internal(_)),
        "expected Internal on Appended replay stored author mismatch, got {replay_author_err:?}"
    );
    conn.execute(
        "UPDATE command_receipts SET sanitized_envelope_msgpack = ?3
         WHERE space_id = ?1 AND idempotency_key = ?2",
        rusqlite::params![
            scope.space_id.as_str(),
            submit_cmd.identity.key.as_str(),
            orig_sanitized
        ],
    )
    .unwrap();
    if let (Some(pid), Some(detail)) = (&orig_payload_id, &orig_detail) {
        conn.execute(
            "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
            rusqlite::params![scope.space_id.as_str(), pid, detail],
        )
        .unwrap();
    }

    // Clear the active run and submit a non-root human entry (parent = tool.seq = 3),
    // then tamper the stored msgpack `parent` field from 3 to 1.
    store
        .finish_run_if_queue_empty(
            agent_ctx,
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: run_id,
            },
        )
        .await
        .unwrap();
    let submit_cmd2 = SubmitUserChatInput {
        identity: CommandIdentity {
            scope: scope.clone(),
            actor: owner.clone(),
            key: CommandKey::from_bytes([0xba; 16]),
            hash: ContentDigest::from_bytes([0xba; 32]),
        },
        id: PendingInputId::from_bytes([0xba; 16]),
        thread: thread.clone(),
        expected_leaf: cas_ok_prop.seq,
        body: "follow up".into(),
        mentions_agent: false,
    };
    let SubmitUserChatOutcome::Appended(_human2) = store
        .submit_user_chat_input(ctx.clone(), submit_cmd2.clone())
        .await
        .unwrap()
    else {
        panic!("expected Appended outcome for follow-up human entry");
    };
    let (orig_payload_id2, orig_sanitized2): (Option<String>, Vec<u8>) = conn
        .query_row(
            "SELECT response_payload_id, sanitized_envelope_msgpack
             FROM command_receipts WHERE space_id = ?1 AND idempotency_key = ?2",
            rusqlite::params![scope.space_id.as_str(), submit_cmd2.identity.key.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let parent_needle = [
        b'\xa6',
        b'p',
        b'a',
        b'r',
        b'e',
        b'n',
        b't',
        cas_ok_prop.seq.get() as u8,
    ];
    let parent_repl = [
        b'\xa6',
        b'p',
        b'a',
        b'r',
        b'e',
        b'n',
        b't',
        human.value.seq.get() as u8,
    ];
    let bad_parent_sanitized = replace_bytes(orig_sanitized2, &parent_needle, &parent_repl);
    conn.execute(
        "UPDATE command_receipts SET sanitized_envelope_msgpack = ?3
         WHERE space_id = ?1 AND idempotency_key = ?2",
        rusqlite::params![
            scope.space_id.as_str(),
            submit_cmd2.identity.key.as_str(),
            bad_parent_sanitized
        ],
    )
    .unwrap();
    if let Some(pid) = &orig_payload_id2 {
        let orig_detail2: Vec<u8> = conn
            .query_row(
                "SELECT effect_msgpack FROM change_payloads WHERE space_id = ?1 AND payload_id = ?2",
                rusqlite::params![scope.space_id.as_str(), pid],
                |r| r.get(0),
            )
            .unwrap();
        let bad_detail2 = replace_bytes(orig_detail2, &parent_needle, &parent_repl);
        conn.execute(
            "UPDATE change_payloads SET effect_msgpack = ?3 WHERE space_id = ?1 AND payload_id = ?2",
            rusqlite::params![scope.space_id.as_str(), pid, bad_detail2],
        )
        .unwrap();
    }
    drop(conn);
    let replay_parent_err = store
        .submit_user_chat_input(ctx, submit_cmd2)
        .await
        .expect_err("Appended replay with mismatched stored parent must fail closed");
    assert!(
        matches!(replay_parent_err, PortError::Internal(_)),
        "expected Internal on Appended replay stored parent mismatch, got {replay_parent_err:?}"
    );

    runtime.shutdown().await.unwrap();
}
