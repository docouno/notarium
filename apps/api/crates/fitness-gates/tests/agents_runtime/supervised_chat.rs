use std::{sync::atomic::Ordering, time::Duration};

use notarium_agents::chats::{
    AgentRunSupervisor, ChatRunOptions, ChatSubscription, ExclusiveDataRoot, StartChatRun,
    stream::{EphemeralStepEvent, RunFailure, RunTerminal, StreamRead, StreamSnapshot},
};
use notarium_control::auth::token::{TokenKind, mint};
use notarium_core::{
    auth::SpaceKind,
    classes::{ClassEgressFence, DocClass},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::{sleep, timeout},
};

use super::{
    runtime_ability_cases::{approve_disclosure, loopback_provider, read_request, send_ollama},
    *,
};

#[tokio::test]
async fn sqlite_supervised_chat_conflicts_and_revocation() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(supervised_chat_case(false)).await;
}

#[tokio::test]
async fn postgres_supervised_chat_conflicts_and_revocation() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(supervised_chat_case(true)).await;
}

async fn supervised_chat_case(postgres: bool) {
    let mut fixture = Box::pin(RuntimeFixture::open_named(postgres, "supervised_chat")).await;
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
        .unwrap();
    let scoped =
        SpaceContext::new(fixture.human.auth().clone(), personal.history, budget()).unwrap();
    let token = mint(TokenKind::Session).unwrap();
    fixture
        .storage
        .observer
        .seed_session(
            fixture.human.auth().principal(),
            &AuthSessionId::from_bytes([0xb8; 16]),
            &token,
            fixture.storage.clock.0.load(Ordering::SeqCst),
        )
        .await;
    let evidence = || support::evidence(AuthEvidenceKind::Session, token.secret.expose());
    let claimant = LogoutClaimant {
        account: AccountContext::new(fixture.control.resolve(evidence()).await.unwrap(), budget()),
        logout: evidence(),
    };
    Box::pin(supervised_turn_survives_disconnect_and_stops_cleanly(
        &mut fixture,
        &scoped,
        claimant,
    ))
    .await;
    fixture.close().await;
}

pub(super) async fn retry_unacknowledged_append(
    fixture: &RuntimeFixture,
    supervisor: &AgentRunSupervisor,
    account: &AccountContext,
    input: SubmitUserChatInput,
    options: &ChatRunOptions,
) -> notarium_agents::chats::ChatSubmission {
    fixture
        .projections
        .fail_chat_submit_unknown_then_not_committed();
    let enqueue = || supervisor.enqueue_input(account.clone(), input.clone(), options.clone());
    assert!(matches!(enqueue().await, Err(PortError::Unavailable(error))
        if error.effect() == notarium_core::error::CommitEffect::Unknown));
    let (left, right) = tokio::join!(enqueue(), enqueue());
    let (left, right) = (left.unwrap(), right.unwrap());
    let (SubmitUserChatOutcome::Appended(a), SubmitUserChatOutcome::Appended(b)) =
        (&left.outcome, &right.outcome)
    else {
        panic!("both retries must resolve the durable append");
    };
    assert_eq!(a.receipt, b.receipt);
    assert_ne!(left.run.is_some(), right.run.is_some());
    if left.run.is_some() { left } else { right }
}

struct LogoutClaimant {
    account: AccountContext,
    logout: PreAuthContext,
}

async fn supervised_turn_survives_disconnect_and_stops_cleanly(
    fixture: &mut RuntimeFixture,
    personal: &SpaceContext,
    claimant: LogoutClaimant,
) {
    let owner = &fixture.human.clone();
    let scope = personal.scope();
    let thread = ChatThreadId::from_bytes([241; 16]);
    let actor = owner.auth().principal();
    let mutation = |tag| CommandIdentity {
        scope: scope.clone(),
        actor: actor.clone(),
        key: CommandKey::from_bytes([tag; 16]),
        hash: ContentDigest::from_bytes([tag; 32]),
    };
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: mutation(241),
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Detached turn".into(),
                },
            },
        )
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(fixture, owner, &listener, 241, true).await;
    approve_disclosure(
        fixture,
        owner,
        &local,
        243,
        ProviderAttachmentTarget::Personal {
            owner: actor.clone(),
            space: scope.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Profile].into(),
    )
    .await;
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let peer_supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let options = ChatRunOptions {
        provider: Some(local.resource.id.clone()),
        model: Some(local.model.clone()),
        limits: RunLimits {
            max_steps: 4,
            max_tokens: 100_000,
            timeout_ms: 30_000,
        },
        ..ChatRunOptions::default()
    };
    let input = |tag, leaf, body: &str| SubmitUserChatInput {
        identity: mutation(tag),
        id: PendingInputId::from_bytes([tag; 16]),
        thread: thread.clone(),
        expected_leaf: leaf,
        body: body.into(),
        mentions_agent: false,
    };
    Box::pin(revoked_admission_cannot_publish(
        fixture,
        personal,
        &supervisor,
        &thread,
        options.clone(),
    ))
    .await;
    let expiry = fixture.storage.clock.0.load(Ordering::SeqCst) + 100;
    let viewer = fixture
        .pat_with_expiry(BearerScope::Read, false, Some(expiry))
        .await;
    let former_input = input(242, ThreadEntrySeq::ZERO, "Start a detached turn.");
    let first =
        retry_unacknowledged_append(fixture, &supervisor, owner, former_input.clone(), &options)
            .await;
    let SubmitUserChatOutcome::Appended(human) = first.outcome else {
        panic!("expected immediate human append")
    };
    let run = first.run.unwrap();
    let (mut blocked, request) = timeout(Duration::from_secs(15), read_request(&listener))
        .await
        .unwrap();
    assert!(
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["role"] == "user" && item["content"] == "Start a detached turn.")
    );
    let mut subscription = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    let StreamRead::Snapshot(checkpoint) = subscription.next().await else {
        panic!("expected initial snapshot")
    };
    assert_eq!(checkpoint.run, run);
    let checkpoint_cursor = checkpoint.cursor();
    drop(subscription);
    let mut buffered = supervisor
        .subscribe(viewer.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    let mut live = supervisor
        .subscribe(
            viewer,
            scope.clone(),
            thread.clone(),
            Some(&checkpoint_cursor),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), live.next()).await.unwrap(),
        StreamRead::Closed
    ));
    assert!(matches!(buffered.next().await, StreamRead::Closed));
    let mut retained = supervisor
        .subscribe(
            owner.clone(),
            scope.clone(),
            thread.clone(),
            Some(&checkpoint_cursor),
        )
        .await
        .unwrap()
        .unwrap();
    let replay = supervisor
        .enqueue_input(owner.clone(), former_input.clone(), options.clone())
        .await
        .unwrap();
    assert!(replay.run.is_none());
    assert!(
        matches!(replay.outcome, SubmitUserChatOutcome::Appended(saved) if saved.value.seq == human.value.seq)
    );
    assert_eq!(
        branch(fixture, personal, &thread, ThreadEntrySeq::ZERO)
            .await
            .thread
            .head,
        human.value.seq
    );
    send_ollama(
        &mut blocked,
        json!({"role":"assistant", "tool_calls":[{
            "function":{"index":0,"name":"whoami","arguments":{}}
        }]}),
        "tool_calls",
    )
    .await;
    drop(blocked);

    let (mut final_wire, request) = timeout(Duration::from_secs(15), read_request(&listener))
        .await
        .unwrap();
    let messages = request["messages"].as_array().unwrap();
    assert!(
        messages.iter().any(|item| item["role"] == "assistant"
            && item["tool_calls"][0]["function"]["name"] == "whoami")
    );
    assert!(messages.iter().any(|item| item["role"] == "tool"));
    let resumed = supervisor
        .subscribe(
            owner.clone(),
            scope.clone(),
            thread.clone(),
            Some(&checkpoint_cursor),
        )
        .await
        .unwrap()
        .unwrap();
    *fixture.projections.fail_finish_once.lock().unwrap() = true;
    send_ollama(
        &mut final_wire,
        json!({"role":"assistant", "content":"The detached turn completed."}),
        "stop",
    )
    .await;
    drop(final_wire);
    let snapshots = stream_snapshots(resumed).await;
    assert!(
        snapshots
            .iter()
            .any(|snap| snap.committed_leaf > checkpoint.committed_leaf),
        "resumed stream must advance committed_leaf past step-0 commits: {snapshots:?}"
    );
    assert_eq!(
        snapshots.last().and_then(|snap| snap.terminal),
        Some(RunTerminal::Finished)
    );
    let head = idle_leaf(fixture, personal, &thread).await;
    let saved = branch(fixture, personal, &thread, head).await;
    let mut generated: Vec<_> = saved
        .entries
        .iter()
        .filter(|entry| entry.run.as_ref() == Some(&run))
        .collect();
    generated.sort_by_key(|entry| entry.seq);
    assert_eq!(generated.len(), 3);
    let ChatEntryKind::Tool { call_id } = &generated[1].kind else {
        panic!("expected committed Tool entry")
    };
    assert_eq!(generated[0].kind, ChatEntryKind::Model);
    assert_eq!(generated[2].kind, ChatEntryKind::Model);
    let hydrated = fixture
        .canonical
        .read_chat_contents(
            personal.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: head,
                entries: generated.iter().map(|entry| entry.seq).collect(),
            },
        )
        .await
        .unwrap();
    let model = hydrated
        .iter()
        .find(|item| item.seq == generated[0].seq)
        .unwrap();
    assert_eq!(model.tool_calls[0].id.as_str(), call_id.as_str());
    let answer = hydrated
        .iter()
        .find(|item| item.seq == generated[2].seq)
        .unwrap();
    assert_eq!(
        ClassEgressFence::chat_transcript(&answer.content, owner.auth()).unwrap(),
        "The detached turn completed."
    );

    let partial = supervisor
        .enqueue_input(
            owner.clone(),
            input(245, head, "Return a limited response."),
            options.clone(),
        )
        .await
        .unwrap();
    let (mut limited, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let stream = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    send_ollama(
        &mut limited,
        json!({"role":"assistant","content":"Partial result"}),
        "length",
    )
    .await;
    let snapshots = stream_snapshots(stream).await;
    assert_eq!(
        snapshots.last().and_then(|snap| snap.terminal),
        Some(RunTerminal::Failed {
            code: RunFailure::BudgetExceeded
        })
    );
    let partial_head = idle_leaf(fixture, personal, &thread).await;
    assert!(partial.run.is_some());
    let entries = fixture
        .canonical
        .read_chat_contents(
            personal.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: partial_head,
                entries: vec![partial_head],
            },
        )
        .await
        .unwrap();
    assert_eq!(entries[0].interruption, Some(CompletionFinish::Length));
    assert_eq!(
        ClassEgressFence::chat_transcript(&entries[0].content, owner.auth()).unwrap(),
        "Partial result"
    );

    // Invalid ChatRunOptions (max_steps = 0) must reject before appending any human entry.
    let mut bad_options = options.clone();
    bad_options.limits.max_steps = 0;
    let rejected = supervisor
        .enqueue_input(
            owner.clone(),
            input(246, partial_head, "Should not persist with max_steps=0."),
            bad_options,
        )
        .await
        .map(|_| ());
    assert!(
        matches!(
            rejected,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::BudgetExceeded
        ),
        "max_steps=0 must fail before append: {rejected:?}"
    );
    assert_eq!(idle_leaf(fixture, personal, &thread).await, partial_head);

    // Partial text + well-formed tool call + finish=length must preserve the
    // partial text with Length interruption without executing the truncated call.
    let partial_with_tool = supervisor
        .enqueue_input(
            owner.clone(),
            input(247, partial_head, "Return truncated text with tool call."),
            options.clone(),
        )
        .await
        .unwrap();
    let (mut truncated_call_conn, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let stream = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    send_ollama(
        &mut truncated_call_conn,
        json!({
            "role": "assistant",
            "content": "Partial before truncated tool",
            "tool_calls": [{
                "function": {
                    "name": "whoami",
                    "arguments": {}
                }
            }]
        }),
        "length",
    )
    .await;
    let snapshots = stream_snapshots(stream).await;
    assert_eq!(
        snapshots.last().and_then(|snap| snap.terminal),
        Some(RunTerminal::Failed {
            code: RunFailure::BudgetExceeded
        })
    );
    let partial_head = idle_leaf(fixture, personal, &thread).await;
    assert!(partial_with_tool.run.is_some());
    let entries = fixture
        .canonical
        .read_chat_contents(
            personal.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: partial_head,
                entries: vec![partial_head],
            },
        )
        .await
        .unwrap();
    assert_eq!(entries[0].interruption, Some(CompletionFinish::Length));
    assert!(entries[0].tool_calls.is_empty());
    assert_eq!(
        ClassEgressFence::chat_transcript(&entries[0].content, owner.auth()).unwrap(),
        "Partial before truncated tool"
    );

    // Deterministic chat episode resumes in place without forking and rejects tainted starts.
    let ep_bytes = {
        let mut h = blake3::Hasher::new_derive_key("notarium.chats.episode.v1");
        for part in [
            scope.space_id.as_str().as_bytes(),
            thread.as_str().as_bytes(),
            owner.auth().principal().as_str().as_bytes(),
        ] {
            h.update(&(part.len() as u64).to_be_bytes());
            h.update(part);
        }
        *h.finalize().as_bytes()
    };
    let chat_episode = EpisodeId::from_bytes(ep_bytes[..16].try_into().unwrap());
    let in_place = fixture
        .control
        .start_or_resume_episode(
            owner.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(fixture, owner, 161).await,
                input: StartEpisode {
                    selector: EpisodeSelector::Id(chat_episode.clone()),
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let EpisodeStartResult::Resumed(in_place_ep) = in_place.value else {
        panic!("EpisodeSelector::Id must resume in place without forking");
    };
    assert_eq!(in_place_ep.id, chat_episode);

    let tainted_auth = fixture
        .control
        .trusted_none(
            PerimeterAttestation::attest_checked().with_human_management(),
            budget(),
        )
        .await
        .unwrap();
    tainted_auth.taint().mark_external_read();
    let tainted_owner = AccountContext::new(tainted_auth, budget());
    let tainted_resume = fixture
        .control
        .start_or_resume_episode(
            tainted_owner.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(fixture, owner, 163).await,
                input: StartEpisode {
                    selector: EpisodeSelector::Id(chat_episode),
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await;
    assert!(
        matches!(
            tainted_resume,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ),
        "tainted resume must fail with CrossSpaceTainted: {tainted_resume:?}"
    );
    let partial_head = idle_leaf(fixture, personal, &thread).await;

    // When a Personal chat Model append commits in canonical, loses its ack, and the
    // retry also fails, final reconciliation must still advance committed_leaf before RunFailed.
    fixture.projections.lose_chat_append_acks(2);
    let lost_ack_turn = supervisor
        .enqueue_input(
            owner.clone(),
            input(165, partial_head, "Commit model reply with lost acks."),
            options.clone(),
        )
        .await
        .unwrap();
    let (mut lost_ack_conn, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let lost_ack_stream = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    send_ollama(
        &mut lost_ack_conn,
        json!({"role": "assistant", "content": "Committed despite lost acks"}),
        "stop",
    )
    .await;
    let lost_snapshots = stream_snapshots(lost_ack_stream).await;
    let actual_head = idle_leaf(fixture, personal, &thread).await;
    assert!(lost_ack_turn.run.is_some());
    assert!(
        actual_head > partial_head,
        "canonical must hold the committed Model entry after lost acks"
    );
    assert!(matches!(
        lost_snapshots.last().and_then(|snap| snap.terminal),
        Some(RunTerminal::Failed { .. })
    ));
    assert!(
        lost_snapshots
            .iter()
            .any(|snap| snap.committed_leaf == actual_head),
        "stream must reconcile committed_leaf to canonical head before run_failed: {lost_snapshots:?}"
    );
    let partial_head = actual_head;

    let second = supervisor
        .enqueue_input(
            owner.clone(),
            input(243, partial_head, "Stop without committing a model."),
            options.clone(),
        )
        .await
        .unwrap();
    let SubmitUserChatOutcome::Appended(human) = second.outcome else {
        panic!("expected a second human append")
    };
    let stopping = second.run.unwrap();
    let (mut blocked, _) = timeout(Duration::from_secs(15), read_request(&listener))
        .await
        .unwrap();
    let subscription = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    supervisor
        .stop(owner.clone(), scope.clone(), thread.clone(), stopping)
        .await
        .unwrap();
    let snapshots = stream_snapshots(subscription).await;
    assert_eq!(
        snapshots.last().and_then(|snap| snap.terminal),
        Some(RunTerminal::Failed {
            code: RunFailure::Cancelled
        })
    );
    let mut pending = [0; 1];
    let closed = timeout(Duration::from_secs(5), blocked.read(&mut pending))
        .await
        .unwrap();
    assert!(closed.is_err() || closed.unwrap() == 0);
    assert_eq!(idle_leaf(fixture, personal, &thread).await, human.value.seq);
    Box::pin(queue_conflicts_and_lost_ack(
        fixture,
        personal,
        &supervisor,
        &listener,
        former_input,
        human.value.seq,
        options.clone(),
    ))
    .await;
    let leaf = idle_leaf(fixture, personal, &thread).await;
    Box::pin(settle_lost_claim_acknowledgements(
        fixture,
        personal,
        &supervisor,
        &peer_supervisor,
        &listener,
        StartChatRun {
            scope: scope.clone(),
            thread: thread.clone(),
            expected_leaf: leaf,
            options: options.clone(),
        },
        claimant,
    ))
    .await;
    let current = branch(fixture, personal, &thread, ThreadEntrySeq::ZERO)
        .await
        .thread;
    let redact = Mutation {
        identity: mutation(244),
        preconditions: Preconditions::default(),
        input: RedactChatEntry {
            thread: thread.clone(),
            entry: head,
            expected_thread_revision: current.revision,
        },
    };
    *fixture.projections.lose_redaction_acks.lock().unwrap() = 2;
    let lost_redaction_ack = || supervisor.redact_chat_entry(owner.clone(), redact.clone());
    assert!(
        matches!(lost_redaction_ack().await, Err(PortError::Unavailable(error))
        if error.effect() == notarium_core::error::CommitEffect::Unknown)
    );
    let redacted_at = fixture
        .canonical
        .read_space(&scope.space_id)
        .await
        .unwrap()
        .last_seq;
    let StreamRead::Snapshot(reset) = retained.next().await else {
        panic!("a retained viewer must refresh canonical history after redaction");
    };
    assert!(reset.redacted);
    assert_eq!(reset.terminal, Some(RunTerminal::Finished));
    assert!(matches!(retained.next().await, StreamRead::Closed));
    assert!(
        branch(fixture, personal, &thread, head)
            .await
            .entries
            .iter()
            .any(|entry| { entry.seq == head && matches!(entry.body, ChatBody::Redacted) })
    );
    fixture
        .canonical
        .fork_chat(
            personal.clone(),
            Mutation {
                identity: mutation(248),
                preconditions: Preconditions::default(),
                input: ForkChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                },
            },
        )
        .await
        .unwrap();
    let clean = supervisor
        .enqueue_input(
            owner.clone(),
            input(249, ThreadEntrySeq::ZERO, "A fresh branch"),
            options.clone(),
        )
        .await
        .unwrap();
    let clean_run = clean.run.unwrap();
    let (mut wire, _) = timeout(Duration::from_secs(15), read_request(&listener))
        .await
        .unwrap();
    let mut witness = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    let StreamRead::Snapshot(fresh) = witness.next().await else {
        panic!("expected the fresh stream snapshot");
    };
    assert_eq!(fresh.run, clean_run);
    let fresh_cursor = fresh.cursor();
    let mut lagging = supervisor
        .subscribe(
            owner.clone(),
            scope.clone(),
            thread.clone(),
            Some(&fresh_cursor),
        )
        .await
        .unwrap()
        .unwrap();
    begin_ollama_stream(&mut wire).await;
    let part = format!(
        "{}\n",
        json!({"model":runtime_ability_cases::MODEL, "message":{"role":"assistant","content":"Fresh response"}, "done":false})
    );
    wire.get_mut()
        .write_all(format!("{:x}\r\n{part}\r\n", part.len()).as_bytes())
        .await
        .unwrap();
    let StreamRead::Delta(delta) = timeout(Duration::from_secs(10), witness.next())
        .await
        .unwrap()
    else {
        panic!("expected fresh response delta");
    };
    assert_eq!(
        delta,
        EphemeralStepEvent::TextDelta {
            step: 0,
            text: "Fresh response".into(),
        }
    );
    assert!(
        matches!(lost_redaction_ack().await, Err(PortError::Unavailable(error))
        if error.effect() == notarium_core::error::CommitEffect::Unknown)
    );
    let replay = supervisor
        .redact_chat_entry(owner.clone(), redact)
        .await
        .unwrap();
    assert_eq!(replay.receipt.seq(), redacted_at);
    let StreamRead::Delta(saved) = timeout(Duration::from_secs(10), lagging.next())
        .await
        .unwrap()
    else {
        panic!("redaction replay discarded fresh deltas");
    };
    assert_eq!(saved, delta);
    finish_ollama_stream(
        &mut wire,
        json!({"role":"assistant","content":" complete"}),
        "stop",
    )
    .await;
    let snapshots = stream_snapshots(lagging).await;
    assert_eq!(
        snapshots.last().and_then(|snap| snap.terminal),
        Some(RunTerminal::Finished)
    );
    idle_leaf(fixture, personal, &thread).await;

    // Replayed `redact_chat_entry` (`can_change == false`, e.g. peer already
    // committed the redaction in canonical storage) MUST still cancel an active
    // pre-redaction run (`active.admitted_seq < redaction_seq`), mark its
    // `RunStream` `redacted == true`, and discard unread ephemeral deltas, while
    // leaving a subsequent post-redaction run completely intact.
    Box::pin(async {
    let pre_replay_leaf = idle_leaf(fixture, personal, &thread).await;
    let pre_replay_submit = supervisor
        .enqueue_input(
            owner.clone(),
            input(221, pre_replay_leaf, "Pre-replay redaction turn."),
            options.clone(),
        )
        .await
        .unwrap();
    let SubmitUserChatOutcome::Appended(pre_replay_entry) = pre_replay_submit.outcome else {
        panic!("expected immediate append for pre-replay redaction turn");
    };
    let (mut pre_wire, _) = timeout(Duration::from_secs(15), read_request(&listener))
        .await
        .unwrap();
    let mut pre_witness = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    let mut pre_lagging = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(pre_witness.next().await, StreamRead::Snapshot(_)));
    assert!(matches!(pre_lagging.next().await, StreamRead::Snapshot(_)));
    begin_ollama_stream(&mut pre_wire).await;
    let leaked_chunk = format!(
        "{}\n",
        json!({"model":runtime_ability_cases::MODEL, "message":{"role":"assistant","content":"Sensitive pre-redaction delta"}, "done":false})
    );
    pre_wire
        .get_mut()
        .write_all(format!("{:x}\r\n{leaked_chunk}\r\n", leaked_chunk.len()).as_bytes())
        .await
        .unwrap();
    let StreamRead::Delta(seen_pre) = timeout(Duration::from_secs(10), pre_witness.next())
        .await
        .unwrap()
    else {
        panic!("expected pre-redaction delta on witness subscriber");
    };
    assert_eq!(
        seen_pre,
        EphemeralStepEvent::TextDelta {
            step: 0,
            text: "Sensitive pre-redaction delta".into(),
        }
    );
    // Commit the redaction directly in canonical storage (simulating a peer node
    // committing the redaction without notifying local `RevocationHub`).
    let pre_thread_rev = branch(fixture, personal, &thread, ThreadEntrySeq::ZERO)
        .await
        .thread
        .revision;
    let peer_redact = Mutation {
        identity: mutation(222),
        preconditions: Preconditions::default(),
        input: RedactChatEntry {
            thread: thread.clone(),
            entry: pre_replay_entry.value.seq,
            expected_thread_revision: pre_thread_rev,
        },
    };
    let peer_committed = fixture
        .canonical
        .redact_chat_entry(personal.clone(), peer_redact.clone())
        .await
        .unwrap();
    // Now replay the exact same redaction through `supervisor.redact_chat_entry`:
    // `current.thread.revision != expected_thread_revision` => `can_change == false`,
    // `hold == None`. The active pre-redaction run MUST be cancelled and redacted!
    let replayed_redaction = supervisor
        .redact_chat_entry(owner.clone(), peer_redact.clone())
        .await
        .unwrap();
    assert_eq!(
        replayed_redaction.receipt.seq(),
        peer_committed.receipt.seq()
    );
    drop(pre_wire);
    let mut saw_redacted_snapshot = false;
    let mut saw_terminal = false;
    timeout(Duration::from_secs(15), async {
        loop {
            match pre_lagging.next().await {
                StreamRead::Delta(delta) => {
                    panic!("replayed redaction leaked unread ephemeral delta: {delta:?}");
                }
                StreamRead::Snapshot(snap) => {
                    if snap.redacted && snap.revision == peer_committed.value.thread_revision {
                        saw_redacted_snapshot = true;
                    }
                    if snap.terminal.is_some() {
                        saw_terminal = true;
                        break;
                    }
                }
                StreamRead::Closed => break,
            }
        }
    })
    .await
    .unwrap();
    assert!(
        saw_redacted_snapshot && saw_terminal,
        "replayed redaction must mark pre-redaction stream redacted and cancel the run (saw_redacted={saw_redacted_snapshot}, saw_terminal={saw_terminal})"
    );
    let post_leaf = idle_leaf(fixture, personal, &thread).await;
    // Now start a post-redaction run (`admitted_seq >= redaction_seq`) and replay
    // the same redaction again: the post-redaction run MUST NOT be redacted or cancelled!
    let post_submit = supervisor
        .enqueue_input(
            owner.clone(),
            input(223, post_leaf, "Post-redaction turn."),
            options.clone(),
        )
        .await
        .unwrap();
    assert!(matches!(
        post_submit.outcome,
        SubmitUserChatOutcome::Appended(_)
    ));
    let (mut post_wire, _) = timeout(Duration::from_secs(15), read_request(&listener))
        .await
        .unwrap();
    let mut post_witness = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    let mut post_lagging = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(post_witness.next().await, StreamRead::Snapshot(_)));
    assert!(matches!(post_lagging.next().await, StreamRead::Snapshot(_)));
    begin_ollama_stream(&mut post_wire).await;
    let post_chunk = format!(
        "{}\n",
        json!({"model":runtime_ability_cases::MODEL, "message":{"role":"assistant","content":"Post-redaction delta"}, "done":false})
    );
    post_wire
        .get_mut()
        .write_all(format!("{:x}\r\n{post_chunk}\r\n", post_chunk.len()).as_bytes())
        .await
        .unwrap();
    let StreamRead::Delta(post_delta) = timeout(Duration::from_secs(10), post_witness.next())
        .await
        .unwrap()
    else {
        panic!("expected post-redaction delta on witness");
    };
    let _ = supervisor
        .redact_chat_entry(owner.clone(), peer_redact)
        .await
        .unwrap();
    let StreamRead::Delta(post_saved) = timeout(Duration::from_secs(10), post_lagging.next())
        .await
        .unwrap()
    else {
        panic!("second redaction replay must not discard post-redaction run deltas");
    };
    assert_eq!(post_saved, post_delta);
    finish_ollama_stream(
        &mut post_wire,
        json!({"role":"assistant","content":" finished"}),
        "stop",
    )
    .await;
    let post_snaps = stream_snapshots(post_lagging).await;
    assert_eq!(
        post_snaps.last().and_then(|snap| snap.terminal),
        Some(RunTerminal::Finished)
    );
    assert!(
        post_snaps.iter().all(|snap| !snap.redacted),
        "post-redaction run must never be marked redacted by an earlier redaction replay"
    );
    let completed = idle_leaf(fixture, personal, &thread).await;
    Box::pin(cancel_redaction_after_commit(
        fixture,
        personal,
        &supervisor,
        post_witness,
        mutation(224),
        &thread,
        completed,
    ))
    .await;
    })
    .await;

    Box::pin(resilience_submit_gate_and_archival(
        fixture,
        personal,
        &local,
        &supervisor,
        &listener,
        options,
    ))
    .await;
    supervisor.shutdown();
}

async fn cancel_redaction_after_commit(
    fixture: &RuntimeFixture,
    personal: &SpaceContext,
    supervisor: &AgentRunSupervisor,
    mut viewer: ChatSubscription,
    identity: CommandIdentity,
    thread: &ChatThreadId,
    entry: ThreadEntrySeq,
) {
    use notarium_core::error::{CommitEffect, RetryAdvice};

    let before = branch(fixture, personal, thread, entry).await.thread;
    let request = Mutation {
        identity,
        preconditions: Preconditions::default(),
        input: RedactChatEntry {
            thread: thread.clone(),
            entry,
            expected_thread_revision: before.revision,
        },
    };
    let account = AccountContext::new(fixture.human.auth().clone(), budget());
    let cancel = account.budget.cancellation.clone();
    // Keep the writer from acknowledging the committed change until the
    // supervisor has settled the cancellation for the retained viewer.
    let (committed, resume) = fixture.canonical.pause_next_visibility_commit_for_test();
    let result = timeout(Duration::from_secs(15), async {
        let mut redact = Box::pin(supervisor.redact_chat_entry(account, request.clone()));
        tokio::select! {
            observed = committed => observed.unwrap(),
            early = &mut redact => panic!("redaction returned before the commit pause: {early:?}"),
        }
        cancel.cancel();
        redact.await
    })
    .await
    .expect("redaction must settle without the writer acknowledgement");
    resume.send(()).unwrap();

    let after = branch(fixture, personal, thread, entry).await;
    assert!(
        after
            .entries
            .iter()
            .any(|item| item.seq == entry && matches!(item.body, ChatBody::Redacted))
    );
    let StreamRead::Snapshot(reset) = viewer.next().await else {
        panic!("expected a terminal snapshot for the retained viewer");
    };
    assert_eq!(reset.terminal, Some(RunTerminal::Finished));
    assert!(
        matches!(&result, Err(PortError::Unavailable(failure))
            if failure.effect() == CommitEffect::Unknown
                && failure.retry() == RetryAdvice::RetrySameCommand)
            && reset.redacted,
        "committed redaction lost its acknowledgement: {result:?}, viewer reset: {reset:?}"
    );
    let replay = supervisor
        .redact_chat_entry(fixture.human.clone(), request)
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.receipt.seq(), after.thread.updated_seq);
    assert_eq!(replay.value.thread_revision, after.thread.revision);
}

async fn begin_ollama_stream(stream: &mut tokio::io::BufReader<tokio::net::TcpStream>) {
    stream
        .get_mut()
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
}

async fn finish_ollama_stream(
    stream: &mut tokio::io::BufReader<tokio::net::TcpStream>,
    message: Value,
    reason: &str,
) {
    let reply = format!(
        "{}\n{}\n",
        json!({"model":runtime_ability_cases::MODEL,"message":message,"done":false}),
        json!({"model":runtime_ability_cases::MODEL,"done":true,"done_reason":reason,"prompt_eval_count":100,"eval_count":2}),
    );
    let chunk = format!("{:x}\r\n{reply}\r\n0\r\n\r\n", reply.len());
    stream.get_mut().write_all(chunk.as_bytes()).await.unwrap();
}

async fn resilience_submit_gate_and_archival(
    fixture: &RuntimeFixture,
    personal: &SpaceContext,
    local: &runtime_ability_cases::LoopbackProvider,
    supervisor: &AgentRunSupervisor,
    listener: &TcpListener,
    options: ChatRunOptions,
) {
    let owner = &fixture.human;
    let actor = owner.auth().principal();
    let scope = personal.scope();
    let thread = ChatThreadId::from_bytes([0xd0; 16]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xcf; 16]),
                    hash: ContentDigest::from_bytes([0xcf; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread.clone(),
                    owner: actor.clone(),
                    kind: ChatThreadKind::Personal,
                    title: "Resilience thread".into(),
                    project_folder: None,
                },
            },
        )
        .await
        .unwrap();
    let seed = fixture
        .canonical
        .append_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xd0; 16]),
                    hash: ContentDigest::from_bytes([0xd0; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Seed resilience branch".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            },
        )
        .await
        .unwrap();
    let thread = &thread;
    let leaf = seed.value.seq;

    // `submit()` keeps `CommitEffect::Unknown` and retains `PendingCredential`
    // when the first `publish_input` commits `Queued` with a lost ACK and the
    // retry fails `NotCommitted`, so `drain()` still delivers the message.
    let _active_run = supervisor
        .start(
            owner.clone(),
            StartChatRun {
                scope: scope.clone(),
                thread: thread.clone(),
                expected_leaf: leaf,
                options: options.clone(),
            },
        )
        .await
        .unwrap();
    let (mut wire, _) = timeout(Duration::from_secs(15), read_request(listener))
        .await
        .unwrap();
    begin_ollama_stream(&mut wire).await;
    fixture
        .projections
        .fail_chat_submit_unknown_then_not_committed();
    let text = "Survive unknown commit plus not-committed retry.";
    let submit_err = supervisor
        .enqueue_input(
            owner.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xd1; 16]),
                    hash: ContentDigest::from_bytes([0xd1; 32]),
                },
                id: PendingInputId::from_bytes([0xd1; 16]),
                thread: thread.clone(),
                expected_leaf: leaf,
                body: text.into(),
                mentions_agent: false,
            },
            options.clone(),
        )
        .await
        .err()
        .expect("submit must preserve CommitEffect::Unknown");
    assert!(
        matches!(
            &submit_err,
            PortError::Unavailable(failure)
                if failure.effect() == notarium_core::error::CommitEffect::Unknown
        ),
        "{submit_err:?}"
    );
    assert!(
        fixture
            .revocations
            .has_pending(scope, thread, &PendingInputId::from_bytes([0xd1; 16])),
        "pending credential must survive Unknown+NotCommitted retry"
    );
    finish_ollama_stream(
        &mut wire,
        json!({"role":"assistant","content":"Done before draining queued message."}),
        "stop",
    )
    .await;
    drop(wire);
    let (mut next_wire, prompt) = timeout(Duration::from_secs(15), read_request(listener))
        .await
        .unwrap();
    assert!(
        prompt["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg["role"] == "user" && msg["content"] == text),
        "queued message after Unknown+NotCommitted retry must be delivered: {prompt}"
    );

    send_ollama(
        &mut next_wire,
        json!({"role":"assistant","content":"Delivered unknown-commit message."}),
        "stop",
    )
    .await;
    drop(next_wire);
    let _ = idle_leaf(fixture, personal, thread).await;

    // On a SpaceGroup thread, a concurrent `start()` must wait on `thread_gate`
    // across `refresh_current_peer_head` until `remove_run` finishes, and
    // archiving the Shared Space mid-`drain()` must settle via `closing` cleanup.
    let account_rev = fixture
        .control
        .account(owner.clone(), actor.clone())
        .await
        .unwrap()
        .revision;
    let shared = fixture
        .control
        .create_space(
            owner.clone(),
            AccountMutation {
                identity: notarium_core::receipt::AccountCommandIdentity {
                    owner: actor.clone(),
                    actor: actor.clone(),
                    expected: account_rev,
                    key: CommandKey::from_bytes([0xd2; 16]),
                    hash: ContentDigest::from_bytes([0xd2; 32]),
                },
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xd2; 16]),
                    kind: SpaceKind::Shared,
                    name: "ArchivalDrain".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let refreshed_owner = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked().with_human_management(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    approve_disclosure(
        fixture,
        &refreshed_owner,
        local,
        0xd9,
        ProviderAttachmentTarget::Personal {
            owner: actor.clone(),
            space: shared.history.space_id.clone(),
        },
        [DocClass::UserDoc].into(),
    )
    .await;
    approve_disclosure(
        fixture,
        &refreshed_owner,
        local,
        0xda,
        ProviderAttachmentTarget::Space(shared.history.space_id.clone()),
        [DocClass::UserDoc].into(),
    )
    .await;
    let shared_ctx = SpaceContext::new(
        refreshed_owner.auth().clone(),
        shared.history.clone(),
        budget(),
    )
    .unwrap();
    let shared_thread = ChatThreadId::from_bytes([0xd4; 16]);
    fixture
        .canonical
        .create_chat(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xd4; 16]),
                    hash: ContentDigest::from_bytes([0xd4; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: shared_thread.clone(),
                    owner: actor.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    title: "Archival drain test".into(),
                    project_folder: None,
                },
            },
        )
        .await
        .unwrap();
    let first = supervisor
        .enqueue_input(
            refreshed_owner.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xd5; 16]),
                    hash: ContentDigest::from_bytes([0xd5; 32]),
                },
                id: PendingInputId::from_bytes([0xd5; 16]),
                thread: shared_thread.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                body: "Trigger shared run".into(),
                mentions_agent: true,
            },
            options.clone(),
        )
        .await
        .unwrap();
    let SubmitUserChatOutcome::Appended(_first_entry) = first.outcome else {
        panic!("expected Appended on shared thread");
    };
    let (mut refresh_wire, _) = timeout(Duration::from_secs(15), read_request(listener))
        .await
        .unwrap();
    // Pause inside `refresh_current_peer_head` after `finish_run_if_queue_empty`
    // has already returned `Cleared` so a concurrent `start()` proves
    // `thread_gate` stays held until `remove_run` completes.
    let (refresh_entered, refresh_release) = fixture
        .projections
        .pause_peer_head_refresh_after_finish_cleared();
    send_ollama(
        &mut refresh_wire,
        json!({"role":"assistant","content":"Finished first SpaceGroup run."}),
        "stop",
    )
    .await;
    drop(refresh_wire);
    timeout(Duration::from_secs(15), refresh_entered)
        .await
        .unwrap()
        .unwrap();
    let leaf_after = branch(fixture, &shared_ctx, &shared_thread, ThreadEntrySeq::ZERO)
        .await
        .thread
        .head;
    let waiting_start = {
        let supervisor = supervisor.clone();
        let owner = refreshed_owner.clone();
        let start_req = StartChatRun {
            scope: shared.history.clone(),
            thread: shared_thread.clone(),
            expected_leaf: leaf_after,
            options: options.clone(),
        };
        tokio::spawn(async move { supervisor.start(owner, start_req).await })
    };
    timeout(Duration::from_secs(5), async {
        while supervisor.thread_gate_waiters(&shared.history, &shared_thread) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("concurrent start must actually reach the busy thread_gate before release");
    assert!(
        !waiting_start.is_finished(),
        "concurrent start must wait on thread_gate during SpaceGroup peer-head refresh"
    );
    refresh_release.send(()).unwrap();
    let _next_run = timeout(Duration::from_secs(15), waiting_start)
        .await
        .unwrap()
        .unwrap()
        .expect("concurrent start after SpaceGroup peer-head refresh must succeed without owner_unavailable");
    let (mut shared_wire, _) = timeout(Duration::from_secs(15), read_request(listener))
        .await
        .unwrap();
    begin_ollama_stream(&mut shared_wire).await;
    let shared_stream = supervisor
        .subscribe(
            refreshed_owner.clone(),
            shared.history.clone(),
            shared_thread.clone(),
            None,
        )
        .await
        .unwrap()
        .unwrap();
    let queued = supervisor
        .enqueue_input(
            refreshed_owner.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xd6; 16]),
                    hash: ContentDigest::from_bytes([0xd6; 32]),
                },
                id: PendingInputId::from_bytes([0xd6; 16]),
                thread: shared_thread.clone(),
                expected_leaf: leaf_after,
                body: "Pending input cancelled by archival".into(),
                mentions_agent: true,
            },
            options,
        )
        .await
        .unwrap();
    assert!(matches!(queued.outcome, SubmitUserChatOutcome::Queued(_)));
    let (consume_entered, consume_release) = fixture.projections.pause_chat_consume();
    finish_ollama_stream(
        &mut shared_wire,
        json!({"role":"assistant","content":"Finishing before archival."}),
        "stop",
    )
    .await;
    drop(shared_wire);
    timeout(Duration::from_secs(15), consume_entered)
        .await
        .unwrap()
        .unwrap();
    let space_rev = fixture
        .control
        .context_scope(
            refreshed_owner.clone(),
            ContextScope::Space(shared.history.space_id.clone()),
        )
        .await
        .unwrap()
        .revision;
    let archived = fixture
        .control
        .change_space_lifecycle(
            shared_ctx.clone(),
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([0xd7; 16]),
                lifecycle: notarium_core::auth::SpaceLifecycle::Archived,
                expected: space_rev,
            },
        )
        .await
        .unwrap();
    consume_release.send(()).unwrap();
    // Wait for `run_task` to finish closing settlement and close its stream.
    let _ = stream_snapshots(shared_stream).await;
    // Restore the Space to Active and verify `active_run_id` and the pending queue were cleared.
    fixture
        .control
        .change_space_lifecycle(
            shared_ctx.clone(),
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([0xd8; 16]),
                lifecycle: notarium_core::auth::SpaceLifecycle::Active,
                expected: archived.revision,
            },
        )
        .await
        .unwrap();
    let restored_owner = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked().with_human_management(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let restored_ctx = SpaceContext::new(
        restored_owner.auth().clone(),
        shared.history.clone(),
        budget(),
    )
    .unwrap();
    let final_thread = branch(fixture, &restored_ctx, &shared_thread, ThreadEntrySeq::ZERO)
        .await
        .thread;
    assert!(
        final_thread.active_run.is_none(),
        "archival mid-drain must clear active_run_id: {:?}",
        final_thread.active_run
    );
    let still_pending = fixture
        .canonical
        .dismiss_chat_input(
            restored_ctx,
            DismissPending {
                thread: shared_thread,
                input: PendingInputId::from_bytes([0xd6; 16]),
            },
        )
        .await
        .unwrap();
    assert!(
        !still_pending,
        "archival mid-drain must cancel pending inputs"
    );
}

async fn queue_conflicts_and_lost_ack(
    fixture: &RuntimeFixture,
    personal: &SpaceContext,
    supervisor: &AgentRunSupervisor,
    listener: &TcpListener,
    former_input: SubmitUserChatInput,
    leaf: ThreadEntrySeq,
    options: ChatRunOptions,
) {
    let owner = &fixture.human;
    let scope = personal.scope();
    let thread = &former_input.thread;
    let identity = |index| {
        let mut key = [0xf2; 16];
        key[0] = index;
        CommandIdentity {
            scope: scope.clone(),
            actor: owner.auth().principal().clone(),
            key: CommandKey::from_bytes(key),
            hash: ContentDigest::from_bytes(*blake3::hash(&key).as_bytes()),
        }
    };
    let run = supervisor
        .start(
            owner.clone(),
            StartChatRun {
                scope: scope.clone(),
                thread: thread.clone(),
                expected_leaf: leaf,
                options: options.clone(),
            },
        )
        .await
        .unwrap();
    let (mut wire, _) = timeout(Duration::from_secs(15), read_request(listener))
        .await
        .unwrap();
    begin_ollama_stream(&mut wire).await;
    let mut observer = supervisor
        .subscribe(owner.clone(), scope.clone(), thread.clone(), None)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(observer.next().await, StreamRead::Snapshot(_)));
    let cancelled = PendingInputId::from_bytes([0x6e; 16]);
    let materialized = former_input.id.clone();
    for (index, id, body) in [
        (1, cancelled.clone(), "Dismiss this item"),
        (2, materialized.clone(), "Deliver this item once"),
    ] {
        let mut identity = identity(index);
        if id == materialized {
            identity.hash = former_input.identity.hash;
        }
        let accepted = supervisor
            .enqueue_input(
                owner.clone(),
                SubmitUserChatInput {
                    identity,
                    id,
                    thread: thread.clone(),
                    expected_leaf: leaf,
                    body: body.into(),
                    mentions_agent: false,
                },
                options.clone(),
            )
            .await
            .unwrap();
        assert!(matches!(accepted.outcome, SubmitUserChatOutcome::Queued(_)));
    }
    let prior_receipt = supervisor
        .enqueue_input(owner.clone(), former_input.clone(), options.clone())
        .await
        .unwrap();
    assert!(matches!(
        prior_receipt.outcome,
        SubmitUserChatOutcome::Appended(saved)
            if matches!(&saved.value.body, ChatBody::Inline(text) if text == &former_input.body)
    ));

    fixture.projections.trace_chat_consume_with_lost_ack();
    let (first, resume_first) = fixture.projections.pause_chat_consume();
    supervisor
        .stop(owner.clone(), scope.clone(), thread.clone(), run.clone())
        .await
        .unwrap();
    timeout(Duration::from_secs(15), first)
        .await
        .unwrap()
        .unwrap();
    assert!(
        fixture
            .canonical
            .dismiss_chat_input(
                personal.clone(),
                DismissPending {
                    thread: thread.clone(),
                    input: cancelled.clone(),
                }
            )
            .await
            .unwrap()
    );
    let (second, resume_second) = fixture.projections.pause_chat_consume();
    resume_first.send(()).unwrap();
    timeout(Duration::from_secs(15), second)
        .await
        .unwrap()
        .unwrap();

    let peer = fixture
        .canonical
        .append_chat(
            personal.clone(),
            Mutation {
                identity: identity(3),
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread.clone(),
                    parent: leaf,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("A concurrent post".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    resume_second.send(()).unwrap();

    let (mut successor, prompt) = timeout(Duration::from_secs(15), read_request(listener))
        .await
        .unwrap();
    assert_eq!(
        prompt["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| {
                item["role"] == "user" && item["content"] == "Deliver this item once"
            })
            .count(),
        1
    );
    send_ollama(
        &mut successor,
        json!({"role":"assistant","content":"One successor turn."}),
        "stop",
    )
    .await;
    let StreamRead::Snapshot(watermark) = timeout(Duration::from_secs(15), observer.next())
        .await
        .unwrap()
    else {
        panic!("the missed peer and restored consume receipt require a fresh snapshot");
    };
    let attempts = fixture.projections.chat_consume_attempts();
    assert_eq!(attempts.len(), 4);
    assert_eq!(attempts[0].input.input, cancelled);
    assert_eq!(attempts[1].input.input, materialized);
    assert_eq!(attempts[1].input.current_leaf, leaf);
    assert_eq!(attempts[2].identity, attempts[3].identity);
    assert_eq!(attempts[2].identity.actor, *owner.auth().principal());
    for attempt in &attempts[2..] {
        assert_eq!(attempt.input.input, materialized);
        assert_eq!(attempt.input.current_leaf, peer.seq);
        assert_eq!(attempt.input.expected_active_run, run);
    }
    let head = idle_leaf(fixture, personal, thread).await;
    let saved = branch(fixture, personal, thread, head).await;
    let mut human = saved
        .entries
        .iter()
        .filter(|entry| entry.parent == Some(peer.seq));
    let consumed = human.next().expect("queued input was materialized");
    assert_eq!(
        consumed.body,
        ChatBody::Inline("Deliver this item once".into())
    );
    assert!(human.next().is_none());
    assert_eq!(saved.thread.head, consumed.seq.checked_next().unwrap());
    assert_eq!(watermark.committed_leaf, consumed.seq);
}

async fn settle_lost_claim_acknowledgements(
    fixture: &RuntimeFixture,
    personal: &SpaceContext,
    supervisor: &AgentRunSupervisor,
    peer: &AgentRunSupervisor,
    listener: &TcpListener,
    mut request: StartChatRun,
    claimant: LogoutClaimant,
) {
    let thread = request.thread.clone();
    let scope = request.scope.clone();
    let (committed, release) = fixture.projections.pause_and_lose_chat_claim_acks(1);
    fixture.projections.lose_chat_finish_acks(2);
    let first = {
        let supervisor = supervisor.clone();
        let request = request.clone();
        tokio::spawn(async move { supervisor.start(claimant.account, request).await })
    };
    let cancellation = timeout(Duration::from_secs(15), committed)
        .await
        .unwrap()
        .unwrap();
    let unpublished = branch(fixture, personal, &thread, ThreadEntrySeq::ZERO)
        .await
        .thread
        .active_run
        .unwrap();
    timeout(
        Duration::from_secs(15),
        fixture.control.logout(claimant.logout),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(cancellation.is_cancelled());

    let next = {
        let supervisor = supervisor.clone();
        let account = fixture.human.clone();
        let request = request.clone();
        tokio::spawn(async move { supervisor.start(account, request).await })
    };
    timeout(Duration::from_secs(5), async {
        while supervisor.thread_gate_waiters(&scope, &thread) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("second start must actually reach the busy thread_gate before release");
    assert!(!next.is_finished());
    release.send(()).unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(15), first).await.unwrap().unwrap(),
        Err(PortError::Unavailable(failure))
            if failure.effect() == notarium_core::error::CommitEffect::Unknown
    ));
    let successor = timeout(Duration::from_secs(15), next)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_ne!(successor, unpublished);
    let (mut wire, _) = timeout(Duration::from_secs(15), read_request(listener))
        .await
        .unwrap();
    send_ollama(
        &mut wire,
        json!({"role":"assistant","content":"The current claim settled."}),
        "stop",
    )
    .await;
    request.expected_leaf = idle_leaf(fixture, personal, &thread).await;

    let (committed, release) = fixture.projections.pause_and_lose_chat_claim_acks(2);
    let dropped = {
        let supervisor = supervisor.clone();
        let account = fixture.human.clone();
        let request = request.clone();
        tokio::spawn(async move { supervisor.start(account, request).await })
    };
    timeout(Duration::from_secs(15), committed)
        .await
        .unwrap()
        .unwrap();
    let unpublished = branch(fixture, personal, &thread, ThreadEntrySeq::ZERO)
        .await
        .thread
        .active_run
        .unwrap();
    let text = "Deliver the live input despite both unknown claim replies.";
    let queued = peer
        .enqueue_input(
            fixture.human.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope,
                    actor: fixture.human.auth().principal().clone(),
                    key: CommandKey::from_bytes([0xb8; 16]),
                    hash: ContentDigest::from_bytes([0xb8; 32]),
                },
                id: PendingInputId::from_bytes([0xb8; 16]),
                thread: thread.clone(),
                expected_leaf: request.expected_leaf,
                body: text.into(),
                mentions_agent: false,
            },
            request.options,
        )
        .await
        .unwrap();
    assert!(matches!(
        queued.outcome,
        SubmitUserChatOutcome::Queued(input) if input.in_flight_run == unpublished
    ));
    dropped.abort();
    assert!(dropped.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();

    let (mut wire, prompt) = timeout(Duration::from_secs(15), read_request(listener))
        .await
        .unwrap();
    assert!(
        prompt["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| { message["role"] == "user" && message["content"] == text })
    );
    let live = branch(fixture, personal, &thread, ThreadEntrySeq::ZERO)
        .await
        .thread;
    assert_ne!(live.active_run.as_ref().unwrap(), &unpublished);
    send_ollama(
        &mut wire,
        json!({"role":"assistant","content":"One healthy successor."}),
        "stop",
    )
    .await;
    let head = idle_leaf(fixture, personal, &thread).await;
    let branch = branch(fixture, personal, &thread, head).await;
    assert_eq!(
        head,
        request
            .expected_leaf
            .checked_next()
            .unwrap()
            .checked_next()
            .unwrap()
    );
    assert_eq!(
        branch
            .entries
            .iter()
            .filter(|entry| { matches!(&entry.body, ChatBody::Inline(body) if body == text) })
            .count(),
        1
    );
    assert!(
        branch
            .entries
            .iter()
            .filter(|entry| entry.kind == ChatEntryKind::Model)
            .all(|entry| entry.run.as_ref() != Some(&unpublished))
    );
}

async fn revoked_admission_cannot_publish(
    fixture: &mut RuntimeFixture,
    personal: &SpaceContext,
    supervisor: &AgentRunSupervisor,
    thread: &ChatThreadId,
    options: ChatRunOptions,
) {
    let actor = fixture.human.auth().principal().clone();
    let before = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    for (index, claim) in [false, true].into_iter().enumerate() {
        let session_token = mint(TokenKind::Session).unwrap();
        fixture
            .storage
            .observer
            .seed_session(
                &actor,
                &AuthSessionId::from_bytes([0x91 + index as u8; 16]),
                &session_token,
                fixture.storage.clock.0.load(Ordering::SeqCst),
            )
            .await;
        let logout_evidence =
            || support::evidence(AuthEvidenceKind::Session, session_token.secret.expose());
        let caller = AccountContext::new(
            fixture.control.resolve(logout_evidence()).await.unwrap(),
            budget(),
        );
        let (entered, release) = if claim {
            fixture.projections.pause_chat_claim()
        } else {
            fixture.projections.pause_chat_submit()
        };
        let supervisor = supervisor.clone();
        let options = options.clone();
        let sender = actor.clone();
        let scope = personal.scope().clone();
        let target = thread.clone();
        let effect = tokio::spawn(async move {
            if claim {
                supervisor
                    .start(
                        caller,
                        StartChatRun {
                            scope,
                            thread: target,
                            expected_leaf: ThreadEntrySeq::ZERO,
                            options,
                        },
                    )
                    .await
                    .map(drop)
            } else {
                supervisor
                    .enqueue_input(
                        caller,
                        SubmitUserChatInput {
                            identity: CommandIdentity {
                                scope,
                                actor: sender,
                                key: CommandKey::from_bytes([0x90; 16]),
                                hash: ContentDigest::from_bytes([0x90; 32]),
                            },
                            id: PendingInputId::from_bytes([0x90; 16]),
                            thread: target,
                            expected_leaf: ThreadEntrySeq::ZERO,
                            body: "An input under a closing authority fence".into(),
                            mentions_agent: false,
                        },
                        options,
                    )
                    .await
                    .map(drop)
            }
        });
        let token = timeout(Duration::from_secs(15), entered)
            .await
            .unwrap()
            .unwrap();
        let control = fixture.control.clone();
        let logout = logout_evidence();
        let revoke = tokio::spawn(async move { control.logout(logout).await });
        timeout(Duration::from_secs(15), token.cancelled())
            .await
            .unwrap();
        timeout(Duration::from_secs(15), revoke)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        release.send(()).unwrap();
        assert!(matches!(
            timeout(Duration::from_secs(15), effect).await.unwrap().unwrap(),
            Err(PortError::Cancelled(error))
                if error.effect() == notarium_core::error::CommitEffect::NotCommitted
        ));
        let head = branch(fixture, personal, thread, ThreadEntrySeq::ZERO)
            .await
            .thread;
        assert!(head.active_run.is_none());
        assert_eq!(head.head, ThreadEntrySeq::ZERO);
        assert_eq!(
            fixture
                .canonical
                .read_space(&personal.scope().space_id)
                .await
                .unwrap()
                .last_seq,
            before,
        );
    }
}

pub(super) async fn branch(
    fixture: &RuntimeFixture,
    scope: &SpaceContext,
    thread: &ChatThreadId,
    leaf: ThreadEntrySeq,
) -> ChatBranch {
    fixture
        .canonical
        .read_chat(
            scope.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf,
                before: None,
                after: None,
                max_entries: PageLimit::new(16).unwrap(),
            },
        )
        .await
        .unwrap()
}

pub(super) async fn idle_leaf(
    fixture: &RuntimeFixture,
    scope: &SpaceContext,
    thread: &ChatThreadId,
) -> ThreadEntrySeq {
    timeout(Duration::from_secs(15), async {
        loop {
            let live = branch(fixture, scope, thread, ThreadEntrySeq::ZERO)
                .await
                .thread;
            if live.active_run.is_none() {
                return live.head;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

async fn stream_snapshots(mut stream: ChatSubscription) -> Vec<StreamSnapshot> {
    timeout(Duration::from_secs(15), async {
        let mut snapshots = Vec::new();
        loop {
            match stream.next().await {
                StreamRead::Snapshot(snapshot) => snapshots.push(snapshot),
                StreamRead::Delta(_) => (),
                StreamRead::Closed => return snapshots,
            }
        }
    })
    .await
    .unwrap()
}

/// Verify `ClaimSettlement::Uncertain` retries past the former 6-stall cap while
/// the owner remains live under `DismissBlockingPending`, and verify shutdown
/// pending-input dismissal clears multiple blocking pending inputs instead of
/// aborting on item 1.
#[tokio::test]
async fn sqlite_claim_settlement_uncertain_retries_and_shutdown_dismisses_all_pending() {
    use notarium_core::error::{CommitEffect, OperationalFailure, RetryAdvice};

    let _guard = support::AUTH_TEST_LOCK.lock().await;
    let fixture = Box::pin(RuntimeFixture::open_named(
        false,
        "claim_settlement_uncertain",
    ))
    .await;
    let personal = fixture.personal_scope().await;
    let owner = fixture.human.clone();
    let actor = owner.auth().principal().clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &owner, &listener, 0x71, true).await;
    approve_disclosure(
        &fixture,
        &owner,
        &local,
        0x75,
        ProviderAttachmentTarget::Personal {
            owner: actor.clone(),
            space: personal.scope().space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Profile].into(),
    )
    .await;

    let options = ChatRunOptions {
        provider: Some(local.resource.id.clone()),
        model: Some(local.model.clone()),
        limits: RunLimits {
            max_steps: 4,
            max_tokens: 100_000,
            timeout_ms: 30_000,
        },
        ..ChatRunOptions::default()
    };
    let make_input =
        |thread: &ChatThreadId, tag: u8, leaf: ThreadEntrySeq, text: &str| SubmitUserChatInput {
            identity: CommandIdentity {
                scope: personal.scope().clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes([
                    0xE9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, tag,
                ]),
                hash: ContentDigest::from_bytes([tag; 32]),
            },
            id: PendingInputId::from_bytes([0xE9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, tag]),
            thread: thread.clone(),
            expected_leaf: leaf,
            body: text.into(),
            mentions_agent: true,
        };
    let retryable_unavailable = || {
        PortError::Unavailable(
            OperationalFailure::new(
                ContentDigest::from_bytes([0xE8; 32]),
                CommitEffect::NotCommitted,
                RetryAdvice::RetrySameCommand,
                true,
            )
            .unwrap(),
        )
    };

    // Part A: `ClaimSettlement::Uncertain` on transient `list_pending_chat_inputs`
    // failures under `DismissBlockingPending` retries past 6 stalls and clears
    // `active_run_id` once storage recovers.
    let supervisor_a = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let thread_a = ChatThreadId::from_bytes([0xE7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xE7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xE7; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread_a.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Uncertain Settlement".into(),
                },
            },
        )
        .await
        .unwrap();
    let started_a = supervisor_a
        .enqueue_input(
            owner.clone(),
            make_input(&thread_a, 1, ThreadEntrySeq::ZERO, "start run a"),
            options.clone(),
        )
        .await
        .unwrap();
    let leaf_a = match started_a.outcome {
        SubmitUserChatOutcome::Appended(entry) => entry.value.seq,
        other => panic!("expected Appended, got {other:?}"),
    };
    let (mut wire_a, _prompt_a) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let queued_a = supervisor_a
        .enqueue_input(
            owner.clone(),
            make_input(&thread_a, 2, leaf_a, "blocking pending input"),
            options.clone(),
        )
        .await
        .unwrap();
    assert!(matches!(queued_a.outcome, SubmitUserChatOutcome::Queued(_)));

    // Script:
    // - stalls 0..=2 (`PreservePending`): `drain_locked` hits `AccessDenied` on `list_pending`
    // - stalls 3..=6 (`DismissBlockingPending`): `drain_locked` hits `AccessDenied`, then
    //   `settle_unpublished_claim` hits retryable `Unavailable` -> `ClaimSettlement::Uncertain`
    //   four times (driving `pending_stalls` to 7, past the former cap of 6!)
    // - stall 7 (`DismissBlockingPending`): `drain_locked` hits `AccessDenied`, then
    //   `settle_unpublished_claim` lists and dismisses the blocking pending item and clears!
    {
        let mut faults = fixture.projections.list_pending_faults.lock().unwrap();
        for _ in 0..3 {
            faults.push_back(Some(DomainError::AccessDenied.into()));
        }
        for _ in 0..4 {
            faults.push_back(Some(DomainError::AccessDenied.into()));
            faults.push_back(Some(retryable_unavailable()));
        }
        faults.push_back(Some(DomainError::AccessDenied.into()));
    }
    fixture.projections.dismiss_calls.store(0, Ordering::SeqCst);
    *fixture.projections.lose_dismiss_ack_once.lock().unwrap() = true;
    send_ollama(
        &mut wire_a,
        json!({"role":"assistant","content":"Done A."}),
        "stop",
    )
    .await;
    drop(wire_a);

    let _idle_a = idle_leaf(&fixture, &personal, &thread_a).await;
    timeout(Duration::from_secs(15), async {
        while supervisor_a.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        !*fixture.projections.lose_dismiss_ack_once.lock().unwrap(),
        "lost-ack dismiss_chat_input fault must have fired"
    );
    assert!(
        fixture
            .projections
            .list_pending_faults
            .lock()
            .unwrap()
            .is_empty(),
        "all 4 Uncertain retries + recovery dismissal must have executed"
    );
    assert!(
        fixture.projections.dismiss_calls.load(Ordering::SeqCst) >= 1,
        "DismissBlockingPending must dismiss the blocking pending input after Uncertain retries"
    );
    assert_eq!(
        fixture.revocations.pending_credential_count(),
        0,
        "subsequent Cleared drain after lost-ack dismiss Uncertain exit must retire PendingCredential via watermark"
    );
    supervisor_a.shutdown();

    // Part B: During supervisor shutdown, `settle_unpublished_claim` must dismiss ALL
    // blocking pending inputs while owner is live and budget remains (never aborting
    // on item 1 and stranding `active_run_id`).
    let supervisor_b = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let thread_b = ChatThreadId::from_bytes([0xE7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xE7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xE6; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread_b.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Shutdown Dismissal".into(),
                },
            },
        )
        .await
        .unwrap();
    let started_b = supervisor_b
        .enqueue_input(
            owner.clone(),
            make_input(&thread_b, 10, ThreadEntrySeq::ZERO, "start run b"),
            options.clone(),
        )
        .await
        .unwrap();
    let leaf_b = match started_b.outcome {
        SubmitUserChatOutcome::Appended(entry) => entry.value.seq,
        other => panic!("expected Appended, got {other:?}"),
    };
    let (wire_b, _prompt_b) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    for (tag, body) in [(11u8, "queued item 1"), (12u8, "queued item 2")] {
        let q = supervisor_b
            .enqueue_input(
                owner.clone(),
                make_input(&thread_b, tag, leaf_b, body),
                options.clone(),
            )
            .await
            .unwrap();
        assert!(matches!(q.outcome, SubmitUserChatOutcome::Queued(_)));
    }

    // Fail `drain_locked`'s single `list_pending` call so `run_task` enters
    // `settle_unpublished_claim` while `shutting_down == true`.
    fixture.projections.dismiss_calls.store(0, Ordering::SeqCst);
    fixture
        .projections
        .list_pending_faults
        .lock()
        .unwrap()
        .push_back(Some(DomainError::AccessDenied.into()));
    supervisor_b.shutdown();
    drop(wire_b);

    let _idle_b = idle_leaf(&fixture, &personal, &thread_b).await;
    assert!(
        fixture.projections.dismiss_calls.load(Ordering::SeqCst) >= 2,
        "shutdown settlement must dismiss all 2 blocking pending inputs instead of aborting on item 1"
    );

    // Part C: Exhausting `MAX_DRAIN_INTERNAL_RETRIES` (8 `PortError::Internal` failures)
    // exits `run_task` while `active_run_id` remains in Canonical on the SAME writer
    // generation. A subsequent `enqueue_input` on the same supervisor must reclaim
    // the recorded abandoned claim instead of wedging on `InvalidAuthority`.
    let supervisor_c = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let thread_c = ChatThreadId::from_bytes([0xE7, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xE7, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xE5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread_c.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Abandoned Same-Gen Reclaim".into(),
                },
            },
        )
        .await
        .unwrap();
    let started_c = supervisor_c
        .enqueue_input(
            owner.clone(),
            make_input(&thread_c, 20, ThreadEntrySeq::ZERO, "start run c"),
            options.clone(),
        )
        .await
        .unwrap();
    let leaf_c = match started_c.outcome {
        SubmitUserChatOutcome::Appended(entry) => entry.value.seq,
        other => panic!("expected Appended, got {other:?}"),
    };
    let (mut wire_c, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let queued_c = supervisor_c
        .enqueue_input(
            owner.clone(),
            make_input(&thread_c, 21, leaf_c, "pending before internal outage"),
            options.clone(),
        )
        .await
        .unwrap();
    assert!(matches!(queued_c.outcome, SubmitUserChatOutcome::Queued(_)));

    let internal_err = || {
        PortError::Internal(
            OperationalFailure::new(
                ContentDigest::from_bytes([0xE4; 32]),
                CommitEffect::NotCommitted,
                RetryAdvice::RetrySameCommand,
                true,
            )
            .unwrap(),
        )
    };
    {
        let mut faults = fixture.projections.list_pending_faults.lock().unwrap();
        // 8 retries in `drain_locked` + 1 final `drain_locked` + 3 `PreservePending`
        // + 1 `DismissBlockingPending` failure => `run_task` abandons while
        // `active_run_id` stays in Canonical under the current writer generation.
        for _ in 0..14 {
            faults.push_back(Some(internal_err()));
        }
    }
    send_ollama(
        &mut wire_c,
        json!({"role":"assistant","content":"Done C1."}),
        "stop",
    )
    .await;
    drop(wire_c);

    // Wait for `run_task` to finish abandoning its in-memory run while storage
    // still holds `active_run_id`.
    timeout(Duration::from_secs(15), async {
        while supervisor_c.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fixture
        .projections
        .list_pending_faults
        .lock()
        .unwrap()
        .clear();
    let stranded = branch(&fixture, &personal, &thread_c, ThreadEntrySeq::ZERO).await;
    assert!(
        stranded.thread.active_run.is_some(),
        "setup: exhausted Internal retries should leave active_run_id in storage before reclaim"
    );

    // Next `enqueue_input` on the same supervisor must reclaim the abandoned claim
    // and execute a fresh turn instead of wedging on `InvalidAuthority`.
    let recovered_c = supervisor_c
        .enqueue_input(
            owner.clone(),
            make_input(&thread_c, 22, stranded.thread.head, "after recovery"),
            options.clone(),
        )
        .await
        .expect("enqueue_input must reclaim abandoned same-gen claim");
    assert!(
        matches!(recovered_c.outcome, SubmitUserChatOutcome::Appended(_)),
        "expected Appended after reclaiming abandoned same-gen claim, got {:?}",
        recovered_c.outcome
    );
    let (mut wire_c2, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    send_ollama(
        &mut wire_c2,
        json!({"role":"assistant","content":"Done C2."}),
        "stop",
    )
    .await;
    drop(wire_c2);
    let _idle_c = idle_leaf(&fixture, &personal, &thread_c).await;
    supervisor_c.shutdown();

    // Part D: Clustered `start()` must reclaim a live same-supervisor abandoned
    // claim BEFORE `authority.register_owner(...)` so `register_owner` observes
    // `RunOwnershipTransition::Vacant` (instead of rejecting on `Recover` while
    // the prior owner lease is still live); and `shutdown()` must drain any
    // accumulated abandoned claims cleanly.
    use notarium_agents::chats::{
        ClusterRunAuthority, LiveRunOwner, RunOwnershipRequest, RunOwnershipTransition,
    };
    use notarium_core::model::HistoryScope;
    struct RecordingClusterAuthority {
        transitions: std::sync::Mutex<Vec<RunOwnershipTransition>>,
    }
    struct AlwaysCurrentOwner;
    impl LiveRunOwner for AlwaysCurrentOwner {
        fn is_current(&self) -> bool {
            true
        }
        fn prior_owner_fenced(&self, _: &AgentRunId) -> bool {
            false
        }
    }
    struct AlwaysLiveRoute;
    impl RevocationLease for AlwaysLiveRoute {
        fn check(&self) -> Result<(), PortError> {
            Ok(())
        }
    }
    impl ClusterRunAuthority for RecordingClusterAuthority {
        fn admit_chat_write(
            &self,
            _: MaintenanceContext,
            _: HistoryScope,
            _: ChatThreadId,
            _: Cancellation,
        ) -> PortFuture<'_, Box<dyn RevocationLease>> {
            Box::pin(async { Ok(Box::new(AlwaysLiveRoute) as Box<dyn RevocationLease>) })
        }
        fn register_owner(
            &self,
            _: MaintenanceContext,
            request: RunOwnershipRequest,
            _: Cancellation,
        ) -> PortFuture<'_, Box<dyn LiveRunOwner>> {
            let transition = request.transition;
            self.transitions.lock().unwrap().push(transition.clone());
            Box::pin(async move {
                if matches!(transition, RunOwnershipTransition::Recover { .. }) {
                    return Err(PortError::Unavailable(
                        OperationalFailure::new(
                            ContentDigest::from_bytes([0xE6; 32]),
                            CommitEffect::NotCommitted,
                            RetryAdvice::Never,
                            false,
                        )
                        .unwrap(),
                    ));
                }
                Ok(Box::new(AlwaysCurrentOwner) as Box<dyn LiveRunOwner>)
            })
        }
        fn fence_orphan(
            &self,
            _: MaintenanceContext,
            _: HistoryScope,
            _: ChatThreadId,
            _: AgentRunId,
        ) -> PortFuture<'_, Option<Box<dyn RevocationLease>>> {
            Box::pin(async { Ok(None) })
        }
    }
    let cluster_auth = Arc::new(RecordingClusterAuthority {
        transitions: std::sync::Mutex::new(Vec::new()),
    });
    let supervisor_d = AgentRunSupervisor::new_clustered(
        local.registry.clone(),
        fixture.revocations.clone(),
        cluster_auth.clone(),
    );
    let thread_d = ChatThreadId::from_bytes([0xE7, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xE7, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4,
                    ]),
                    hash: ContentDigest::from_bytes([0xE4; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread_d.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Clustered Abandoned Start".into(),
                },
            },
        )
        .await
        .unwrap();
    let started_d = supervisor_d
        .enqueue_input(
            owner.clone(),
            make_input(&thread_d, 31, ThreadEntrySeq::ZERO, "clustered abandon"),
            options.clone(),
        )
        .await
        .unwrap();
    let leaf_d1 = match started_d.outcome {
        SubmitUserChatOutcome::Appended(entry) => entry.value.seq,
        other => panic!("expected Appended, got {other:?}"),
    };
    let (mut wire_d1, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let queued_d1 = supervisor_d
        .enqueue_input(
            owner.clone(),
            make_input(&thread_d, 32, leaf_d1, "pending before clustered abandon 1"),
            options.clone(),
        )
        .await
        .unwrap();
    assert!(matches!(
        queued_d1.outcome,
        SubmitUserChatOutcome::Queued(_)
    ));
    {
        let mut faults = fixture.projections.list_pending_faults.lock().unwrap();
        for _ in 0..14 {
            faults.push_back(Some(internal_err()));
        }
    }
    send_ollama(
        &mut wire_d1,
        json!({"role":"assistant","content":"Done D1."}),
        "stop",
    )
    .await;
    drop(wire_d1);
    timeout(Duration::from_secs(15), async {
        while supervisor_d.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fixture
        .projections
        .list_pending_faults
        .lock()
        .unwrap()
        .clear();
    let stranded_d = branch(&fixture, &personal, &thread_d, ThreadEntrySeq::ZERO).await;
    assert!(
        stranded_d.thread.active_run.is_some(),
        "setup: clustered run must leave active_run_id stranded before start()"
    );
    cluster_auth.transitions.lock().unwrap().clear();

    // Calling `start()` directly on the clustered supervisor must reclaim the
    // abandoned claim BEFORE `register_owner`, passing `RunOwnershipTransition::Vacant`.
    let started_d2 = supervisor_d
        .start(
            owner.clone(),
            StartChatRun {
                scope: personal.scope().clone(),
                thread: thread_d.clone(),
                expected_leaf: stranded_d.thread.head,
                options: options.clone(),
            },
        )
        .await
        .expect("clustered start() must reclaim abandoned claim before register_owner");
    assert!(started_d2.as_str().starts_with("run_"));
    assert_eq!(
        cluster_auth.transitions.lock().unwrap().as_slice(),
        &[RunOwnershipTransition::Vacant],
        "clustered start() must transition via Vacant after reclaiming abandoned claim"
    );
    let (mut wire_d2, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let queued_d2 = supervisor_d
        .enqueue_input(
            owner.clone(),
            make_input(
                &thread_d,
                33,
                stranded_d.thread.head,
                "pending before shutdown abandon",
            ),
            options.clone(),
        )
        .await
        .unwrap();
    assert!(matches!(
        queued_d2.outcome,
        SubmitUserChatOutcome::Queued(_)
    ));
    // Force a second abandoned claim, shut down `supervisor_d`, then verify a
    // restarted supervisor sharing the same store cleanly clears the claim via
    // `reclaim_local_abandoned_run` and registers via `RunOwnershipTransition::Vacant`
    // without needing any in-memory abandoned sidecar or shutdown drain.
    {
        let mut faults = fixture.projections.list_pending_faults.lock().unwrap();
        for _ in 0..14 {
            faults.push_back(Some(internal_err()));
        }
    }
    send_ollama(
        &mut wire_d2,
        json!({"role":"assistant","content":"Done D2."}),
        "stop",
    )
    .await;
    drop(wire_d2);
    timeout(Duration::from_secs(15), async {
        while supervisor_d.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fixture
        .projections
        .list_pending_faults
        .lock()
        .unwrap()
        .clear();
    let stranded_after_d2 = branch(&fixture, &personal, &thread_d, ThreadEntrySeq::ZERO).await;
    assert!(
        stranded_after_d2.thread.active_run.is_some(),
        "setup: second clustered run must leave active_run_id stranded before shutdown"
    );
    supervisor_d.shutdown();
    timeout(Duration::from_secs(10), async {
        while supervisor_d.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let cluster_auth_after = Arc::new(RecordingClusterAuthority {
        transitions: std::sync::Mutex::new(Vec::new()),
    });
    let supervisor_d_restarted = AgentRunSupervisor::new_clustered(
        local.registry.clone(),
        fixture.revocations.clone(),
        cluster_auth_after.clone(),
    );
    let started_d3 = supervisor_d_restarted
        .start(
            owner.clone(),
            StartChatRun {
                scope: personal.scope().clone(),
                thread: thread_d.clone(),
                expected_leaf: stranded_after_d2.thread.head,
                options: options.clone(),
            },
        )
        .await
        .expect("restarted clustered supervisor must recover stranded claim after shutdown");
    assert!(started_d3.as_str().starts_with("run_"));
    let (mut wire_d3, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    send_ollama(
        &mut wire_d3,
        json!({"role":"assistant","content":"Done D3."}),
        "stop",
    )
    .await;
    drop(wire_d3);
    timeout(Duration::from_secs(15), async {
        while supervisor_d_restarted.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        branch(&fixture, &personal, &thread_d, ThreadEntrySeq::ZERO)
            .await
            .thread
            .active_run
            .is_none(),
        "restarted clustered supervisor must clear active_run_id after recovering abandoned run"
    );
    assert_eq!(
        *cluster_auth_after.transitions.lock().unwrap(),
        vec![RunOwnershipTransition::Vacant],
        "same-store local abandoned reclaim must clear the claim before cluster registration (Vacant)"
    );

    fixture.close().await;
}

#[tokio::test]
async fn sqlite_supervised_chat_cross_space_egress_and_referenced_notes() {
    Box::pin(supervised_chat_cross_space_egress_and_referenced_notes(
        false,
    ))
    .await;
}

#[tokio::test]
async fn postgres_supervised_chat_cross_space_egress_and_referenced_notes() {
    Box::pin(supervised_chat_cross_space_egress_and_referenced_notes(
        true,
    ))
    .await;
}

async fn supervised_chat_cross_space_egress_and_referenced_notes(pg: bool) {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    let fixture = Box::pin(RuntimeFixture::open_named(pg, "supervised_chat_cross")).await;
    let actor = fixture.human.auth().principal().clone();
    let personal = fixture
        .control
        .list_spaces(
            fixture.human.clone(),
            ControlPageRequest::new(8, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|access| access.space.kind == SpaceKind::Personal)
        .unwrap();
    let account_rev = fixture
        .control
        .account(fixture.human.clone(), actor.clone())
        .await
        .unwrap()
        .revision;
    let shared = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: notarium_core::receipt::AccountCommandIdentity {
                    owner: actor.clone(),
                    actor: actor.clone(),
                    expected: account_rev,
                    key: CommandKey::from_bytes([0xe2; 16]),
                    hash: ContentDigest::from_bytes([0xe2; 32]),
                },
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xe2; 16]),
                    kind: SpaceKind::Shared,
                    name: "CrossSpaceChat".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let owner = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked().with_human_management(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let personal_scope =
        SpaceContext::new(owner.auth().clone(), personal.history.clone(), budget()).unwrap();
    let shared_scope =
        SpaceContext::new(owner.auth().clone(), shared.history.clone(), budget()).unwrap();
    let foreign_note = NoteId::from_bytes([0xe3; 16]);
    fixture
        .canonical
        .create_note(
            shared_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xe3; 16]),
                    hash: ContentDigest::from_bytes([0xe3; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: foreign_note.clone(),
                    parent: None,
                    slug: "foreign-note".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Foreign Note\n\nCross-space content.\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &owner, &listener, 0xe4, true).await;
    for (tag, target, classes) in [
        (
            0x10_u8,
            ProviderAttachmentTarget::Personal {
                owner: actor.clone(),
                space: personal.history.space_id.clone(),
            },
            [DocClass::UserDoc, DocClass::Profile].into(),
        ),
        (
            0x20_u8,
            ProviderAttachmentTarget::Personal {
                owner: actor.clone(),
                space: shared.history.space_id.clone(),
            },
            [DocClass::UserDoc].into(),
        ),
        (
            0x30_u8,
            ProviderAttachmentTarget::Space(shared.history.space_id.clone()),
            [DocClass::UserDoc].into(),
        ),
    ] {
        approve_disclosure(&fixture, &owner, &local, tag, target, classes).await;
    }
    let thread = ChatThreadId::from_bytes([0xe6; 16]);
    fixture
        .canonical
        .create_chat(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xe6; 16]),
                    hash: ContentDigest::from_bytes([0xe6; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Cross-space supervised run".into(),
                },
            },
        )
        .await
        .unwrap();
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let options = ChatRunOptions {
        provider: Some(local.resource.id.clone()),
        model: Some(local.model.clone()),
        limits: RunLimits {
            max_steps: 4,
            max_tokens: 100_000,
            timeout_ms: 30_000,
        },
        ..ChatRunOptions::default()
    };
    // 1. Human ChatInput with cross-Space `referenced_notes` through real
    //    `ControlService::fence_canonical_effect(..., CanonicalEffect::ChatInputWithSpaces(...))`.
    let fenced_human = ControlPlane::new(local.provider.clone())
        .fence_canonical_effect(
            owner.auth().clone(),
            personal_scope.clone(),
            CanonicalEffect::ChatInputWithSpaces(vec![shared.history.space_id.clone()]),
        )
        .await
        .expect("ChatInputWithSpaces fence must preserve requested foreign Space grants");
    let human_entry = fixture
        .canonical
        .append_chat(
            fenced_human,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xe7; 16]),
                    hash: ContentDigest::from_bytes([0xe7; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Read the foreign note.".into()),
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: vec![notarium_core::model::NoteRef {
                        space_id: shared.history.space_id.clone(),
                        note_id: foreign_note.clone(),
                    }],
                    egress_delta: None,
                    tainted: false,
                },
            },
        )
        .await
        .expect(
            "ChatInput with cross-Space referenced_notes must succeed through real ControlService",
        )
        .value;
    assert!(human_entry.tainted);

    // 2. Supervised run calling `get_note` on Space B and appending cross-Space
    //    `egress_delta` via `AgentRunSupervisor::append` (`CanonicalEffect::AgentRuntimeWrite`).
    let run_owner = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked().with_human_management(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let run_id = supervisor
        .start(
            run_owner.clone(),
            StartChatRun {
                scope: personal.history.clone(),
                thread: thread.clone(),
                expected_leaf: human_entry.seq,
                options: options.clone(),
            },
        )
        .await
        .expect("supervised run start must succeed");
    let mut sub = supervisor
        .subscribe(
            run_owner.clone(),
            personal.history.clone(),
            thread.clone(),
            None,
        )
        .await
        .unwrap()
        .expect("active run stream must be open");
    let (mut step1, _) = tokio::select! {
        req = timeout(Duration::from_secs(15), read_request(&listener)) => req.expect("step1 timed out"),
        snap = async {
            loop {
                match sub.next().await {
                    StreamRead::Snapshot(s) if s.terminal.is_some() => break s,
                    StreamRead::Closed => panic!("stream closed before step1"),
                    _ => {}
                }
            }
        } => panic!("run terminated before step1: {snap:?}"),
    };
    send_ollama(
        &mut step1,
        json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "index": 0,
                    "name": "get_note",
                    "arguments": {"ref": foreign_note.as_str()}
                }
            }]
        }),
        "tool_calls",
    )
    .await;
    drop(step1);
    let (mut step2, step2_req) = tokio::select! {
        req = timeout(Duration::from_secs(15), read_request(&listener)) => req.expect("step2 timed out"),
        snap = async {
            loop {
                match sub.next().await {
                    StreamRead::Snapshot(s) if s.terminal.is_some() => break s,
                    StreamRead::Closed => panic!("stream closed before step2"),
                    _ => {}
                }
            }
        } => panic!("run terminated before step2: {snap:?}"),
    };
    assert!(
        step2_req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg["role"] == "tool"
                && msg["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("Cross-space content."))),
        "tool step must deliver cross-Space note content after real ControlService AgentRuntimeWrite append"
    );
    send_ollama(
        &mut step2,
        json!({"role": "assistant", "content": "Read foreign note successfully."}),
        "stop",
    )
    .await;
    drop(step2);
    let terminal = timeout(Duration::from_secs(15), async {
        loop {
            match sub.next().await {
                StreamRead::Snapshot(s) if s.terminal.is_some() => break s.terminal,
                StreamRead::Closed => break None,
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        terminal,
        Some(RunTerminal::Finished),
        "supervised run {run_id} must terminate with RunTerminal::Finished"
    );
    timeout(Duration::from_secs(15), async {
        while supervisor.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let head = branch(&fixture, &personal_scope, &thread, ThreadEntrySeq::ZERO)
        .await
        .thread
        .head;
    let final_branch = branch(&fixture, &personal_scope, &thread, head).await;
    assert!(
        final_branch.thread.active_run.is_none(),
        "supervised run {run_id} must finish cleanly"
    );
    let run_entries: Vec<_> = final_branch
        .entries
        .iter()
        .filter(|entry| entry.run.as_ref() == Some(&run_id))
        .collect();
    assert_eq!(
        run_entries.len(),
        3,
        "supervised run {run_id} must commit exact Model -> Tool -> Model sequence, got {run_entries:?}"
    );
    assert_eq!(run_entries[0].kind, ChatEntryKind::Model);
    assert!(matches!(run_entries[1].kind, ChatEntryKind::Tool { .. }));
    assert_eq!(run_entries[2].kind, ChatEntryKind::Model);
    assert!(
        run_entries[2].tainted,
        "final model entry after cross-Space tool read must be committed and tainted"
    );
    let tool_entry = run_entries[1];
    let final_model_entry = run_entries[2];
    assert_eq!(
        final_model_entry.body,
        ChatBody::Inline("Read foreign note successfully.".into()),
        "final model entry must carry completed assistant response"
    );
    let committed_contents = fixture
        .canonical
        .read_chat_contents(
            personal_scope.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: final_branch.thread.head,
                entries: vec![tool_entry.seq],
            },
        )
        .await
        .unwrap();
    let scope = committed_contents[0]
        .content
        .egress_scope_arc()
        .expect("committed cross-Space tool entry must carry persisted branch_egress_json");
    assert!(
        scope
            .disclosed_notes
            .contains(&notarium_core::model::NoteRef {
                space_id: shared.history.space_id.clone(),
                note_id: foreign_note.clone(),
            }),
        "pg={pg}: persisted branch egress scope must record foreign Space B disclosed note: {scope:?}"
    );

    // 3. Repeat on a clean untainted thread (no cross-Space referenced_notes)
    //    so pre-existing thread taint cannot mask the Tool -> Model taint transition.
    let clean_owner_auth = fixture
        .control
        .trusted_none(
            PerimeterAttestation::attest_checked().with_human_management(),
            budget(),
        )
        .await
        .unwrap();
    let clean_personal_scope =
        SpaceContext::new(clean_owner_auth, personal.history.clone(), budget()).unwrap();
    let clean_thread = ChatThreadId::from_bytes([0xe8; 16]);
    fixture
        .canonical
        .create_chat(
            clean_personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xe9; 16]),
                    hash: ContentDigest::from_bytes([0xe9; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: clean_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Clean thread cross-space tool run".into(),
                },
            },
        )
        .await
        .unwrap();
    let clean_human = fixture
        .canonical
        .append_chat(
            clean_personal_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xea; 16]),
                    hash: ContentDigest::from_bytes([0xea; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: clean_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Check the note.".into()),
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    egress_delta: None,
                    tainted: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    assert!(
        !clean_human.tainted,
        "clean human entry must start untainted"
    );
    let clean_run_owner = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked().with_human_management(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let clean_run_id = supervisor
        .start(
            clean_run_owner.clone(),
            StartChatRun {
                scope: personal.history.clone(),
                thread: clean_thread.clone(),
                expected_leaf: clean_human.seq,
                options,
            },
        )
        .await
        .expect("clean supervised run start must succeed");
    let mut clean_sub = supervisor
        .subscribe(
            clean_run_owner.clone(),
            personal.history.clone(),
            clean_thread.clone(),
            None,
        )
        .await
        .unwrap()
        .expect("clean active run stream must be open");
    let (mut c_step1, _) = tokio::select! {
        req = timeout(Duration::from_secs(15), read_request(&listener)) => req.expect("clean step1 timed out"),
        snap = async {
            loop {
                match clean_sub.next().await {
                    StreamRead::Snapshot(s) if s.terminal.is_some() => break s,
                    StreamRead::Closed => panic!("clean stream closed before step1"),
                    _ => {}
                }
            }
        } => panic!("clean run terminated before step1: {snap:?}"),
    };
    send_ollama(
        &mut c_step1,
        json!({
            "role": "assistant",
            "tool_calls": [{
                "function": {
                    "index": 0,
                    "name": "get_note",
                    "arguments": {"ref": foreign_note.as_str()}
                }
            }]
        }),
        "tool_calls",
    )
    .await;
    drop(c_step1);
    let (mut c_step2, c_step2_req) = tokio::select! {
        req = timeout(Duration::from_secs(15), read_request(&listener)) => req.expect("clean step2 timed out"),
        snap = async {
            loop {
                match clean_sub.next().await {
                    StreamRead::Snapshot(s) if s.terminal.is_some() => break s,
                    StreamRead::Closed => panic!("clean stream closed before step2"),
                    _ => {}
                }
            }
        } => panic!("clean run terminated before step2: {snap:?}"),
    };
    assert!(
        c_step2_req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg["role"] == "tool"
                && msg["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("Cross-space content."))),
        "clean thread tool step must deliver cross-Space note content to the model"
    );
    send_ollama(
        &mut c_step2,
        json!({"role": "assistant", "content": "Clean thread done."}),
        "stop",
    )
    .await;
    drop(c_step2);
    let clean_terminal = timeout(Duration::from_secs(15), async {
        loop {
            match clean_sub.next().await {
                StreamRead::Snapshot(s) if s.terminal.is_some() => break s.terminal,
                StreamRead::Closed => break None,
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(clean_terminal, Some(RunTerminal::Finished));
    timeout(Duration::from_secs(15), async {
        while supervisor.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let clean_head = branch(
        &fixture,
        &personal_scope,
        &clean_thread,
        ThreadEntrySeq::ZERO,
    )
    .await
    .thread
    .head;
    let clean_branch = branch(&fixture, &personal_scope, &clean_thread, clean_head).await;
    let clean_entries: Vec<_> = clean_branch
        .entries
        .iter()
        .filter(|entry| entry.run.as_ref() == Some(&clean_run_id))
        .collect();
    assert_eq!(clean_entries.len(), 3);
    assert!(
        !clean_entries[0].tainted,
        "first Model entry before cross-Space tool call must remain untainted"
    );
    assert!(
        clean_entries[1].tainted,
        "Tool entry after cross-Space get_note must be tainted"
    );
    assert!(
        clean_entries[2].tainted,
        "final Model entry after cross-Space tool call must inherit taint"
    );
    let clean_contents = fixture
        .canonical
        .read_chat_contents(
            personal_scope.clone(),
            ChatContentRead {
                thread: clean_thread.clone(),
                leaf: clean_branch.thread.head,
                entries: vec![clean_entries[1].seq],
            },
        )
        .await
        .unwrap();
    let clean_scope = clean_contents[0]
        .content
        .egress_scope_arc()
        .expect("clean thread cross-Space tool entry must persist branch_egress_json");
    assert!(
        clean_scope
            .disclosed_notes
            .contains(&notarium_core::model::NoteRef {
                space_id: shared.history.space_id.clone(),
                note_id: foreign_note.clone(),
            }),
        "pg={pg}: clean thread persisted branch_egress_json must record foreign Space B disclosed note: {clean_scope:?}"
    );
    fixture.close().await;
}
