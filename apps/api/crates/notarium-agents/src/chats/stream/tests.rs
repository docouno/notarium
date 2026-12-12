use super::*;
use notarium_core::{
    ids::PrincipalId,
    ports::{ChatBody, ProviderToolCallId},
};
use proptest::prelude::*;
use serde_json::json;

fn seq(value: u64) -> ThreadEntrySeq {
    ThreadEntrySeq::new(value).unwrap()
}

fn rev(byte: u8) -> RevisionId {
    RevisionId::from_bytes([byte; 16])
}

fn thread() -> ChatThreadId {
    ChatThreadId::from_bytes([1; 16])
}

fn sseq(value: u64) -> SpaceSeq {
    SpaceSeq::new(value).unwrap()
}

fn stream_with_redaction() -> (RunStream, Arc<watch::Sender<ThreadRedactionState>>) {
    let (redaction_tx, _rx) = watch::channel(ThreadRedactionState::default());
    let redaction = Arc::new(redaction_tx);
    let run_stream = RunStream::new(
        AgentRunId::from_bytes([2; 16]),
        thread(),
        seq(1),
        rev(1),
        sseq(10),
        BranchTaint::default(),
        Arc::clone(&redaction),
    );
    (run_stream, redaction)
}

fn stream() -> RunStream {
    stream_with_redaction().0
}

fn cursor(stream: &RunStream, committed_leaf: u64, revision: u8) -> StreamCursor {
    StreamCursor {
        run: stream.run.clone(),
        committed_leaf: seq(committed_leaf),
        revision: rev(revision),
    }
}

fn entry(stream: &RunStream, parent: u64, index: u64, kind: ChatEntryKind) -> ChatEntry {
    ChatEntry {
        thread: thread(),
        seq: seq(index),
        parent: Some(seq(parent)),
        is_chain_node: true,
        depth: 0,
        ancestors: Vec::new(),
        author: PrincipalId::from_bytes([3; 16]),
        run: (kind != ChatEntryKind::Human).then(|| stream.run.clone()),
        kind,
        compacts_through: None,
        body: ChatBody::Inline(String::new()),
        tainted: false,
        referenced_notes: Vec::new(),
        thread_revision: None,
    }
}

async fn delta(viewer: &mut StepSubscription) -> EphemeralStepEvent {
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), viewer.next())
        .await
        .expect("stream sent no delta");
    let StreamRead::Delta(event) = event else {
        panic!("expected a delta, got {event:?}")
    };
    event
}

async fn snapshot(viewer: &mut StepSubscription) -> StreamSnapshot {
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), viewer.next())
        .await
        .expect("stream sent no snapshot");
    let StreamRead::Snapshot(snapshot) = event else {
        panic!("expected a snapshot, got {event:?}")
    };
    snapshot
}

fn trigger_redaction(redaction: &watch::Sender<ThreadRedactionState>, discard: bool) {
    redaction.send_modify(|state| {
        state.pending = state.pending.saturating_add(1);
    });
    redaction.send_modify(|state| {
        state.pending = state.pending.saturating_sub(1);
        if discard {
            state.generation = state.generation.saturating_add(1);
        }
    });
}

#[tokio::test]
async fn text_is_replayable_across_escaped_utf8_boundaries() {
    let buffer = stream();
    let text = "a\u{1F642}\\\"\u{1}\n\r\t\u{c}\u{8}".repeat(1600);
    assert!(text.len() > STREAM_CHUNK_BYTES);
    buffer.begin_step(0).unwrap();
    buffer.text_delta(0, &text).unwrap();

    // A mid-step subscriber receives a canonical Snapshot followed by bounded
    // UTF-8 chunks reconstructing the complete in-flight step from byte 0.
    let mut replay = buffer.subscribe(None);
    let initial = snapshot(&mut replay).await;
    assert_eq!(initial.committed_leaf, seq(1));
    assert_eq!(initial.incomplete_step, Some(0));
    assert!(!initial.redacted);
    let mut rebuilt = String::new();
    let mut chunks = 0usize;
    while rebuilt.len() < text.len() {
        let EphemeralStepEvent::TextDelta { step, text: chunk } = delta(&mut replay).await else {
            panic!("expected text delta");
        };
        assert_eq!(step, 0);
        assert!(!chunk.is_empty() && chunk.len() <= STREAM_CHUNK_BYTES);
        rebuilt.push_str(&chunk);
        chunks += 1;
    }
    assert!(chunks > 1);
    assert_eq!(rebuilt, text);

    for wrong in [
        cursor(&buffer, 2, 1),
        cursor(&buffer, 1, 9),
        StreamCursor {
            run: AgentRunId::from_bytes([7; 16]),
            committed_leaf: seq(1),
            revision: rev(1),
        },
    ] {
        let snap = snapshot(&mut buffer.subscribe(Some(&wrong))).await;
        assert_eq!(snap.cursor(), cursor(&buffer, 1, 1));
        assert_eq!(snap.committed_leaf, seq(1));
        assert_eq!(snap.incomplete_step, Some(0));
    }
}

#[tokio::test]
async fn lagging_and_reconnecting_viewers_recover_the_complete_model_commit_once() {
    let buffer = stream();
    let start = cursor(&buffer, 1, 1);
    let mut first = buffer.subscribe(Some(&start));
    let mut second = buffer.subscribe(Some(&start));
    buffer.begin_step(0).unwrap();
    buffer.text_delta(0, "early").unwrap();
    assert_eq!(
        delta(&mut first).await,
        EphemeralStepEvent::TextDelta {
            step: 0,
            text: "early".into(),
        }
    );

    let text = "\u{1F642}\"\\\u{1}\n".repeat(13_000);
    assert!(text.len() >= 96 * 1024);
    buffer.text_delta(0, &text).unwrap();

    // A mid-step reconnecting viewer receives a snapshot with incomplete_step=Some(0)
    // and can recover the entire current step from byte 0.
    let mut reconnect = buffer.subscribe(Some(&start));
    let before_commit = snapshot(&mut reconnect).await;
    assert_eq!(before_commit.committed_leaf, seq(1));
    assert_eq!(before_commit.incomplete_step, Some(0));
    let mut recovered = String::new();
    while recovered.len() < "early".len() + text.len() {
        let EphemeralStepEvent::TextDelta { step, text: chunk } = delta(&mut reconnect).await
        else {
            panic!("expected text delta");
        };
        assert_eq!(step, 0);
        assert!(chunk.len() <= STREAM_CHUNK_BYTES);
        recovered.push_str(&chunk);
    }
    assert_eq!(recovered, format!("early{text}"));

    let model = entry(&buffer, 1, 2, ChatEntryKind::Model);
    assert!(
        buffer
            .committed(&model, Some(0), Some(&rev(2)), sseq(11))
            .unwrap()
    );
    assert!(
        !buffer
            .committed(&model, Some(0), Some(&rev(2)), sseq(11))
            .unwrap()
    );
    assert!(lock(&buffer.state).ephemeral.is_none());

    for viewer in [&mut first, &mut second, &mut reconnect] {
        let committed = snapshot(viewer).await;
        assert_eq!(committed.committed_leaf, seq(2));
        assert_eq!(committed.revision, rev(2));
        assert_eq!(committed.incomplete_step, None);
        assert_eq!(committed.terminal, None);
    }
    let after_commit = snapshot(&mut buffer.subscribe(Some(&start))).await;
    assert_eq!(after_commit.committed_leaf, seq(2));
    assert_eq!(after_commit.incomplete_step, None);

    buffer.finish().unwrap();
    let done_live = snapshot(&mut reconnect).await;
    assert_eq!(done_live.terminal, Some(RunTerminal::Finished));
    assert_eq!(done_live.committed_leaf, seq(2));
    assert!(matches!(reconnect.next().await, StreamRead::Closed));

    let done_new = snapshot(&mut buffer.subscribe(None)).await;
    assert_eq!(done_new.terminal, Some(RunTerminal::Finished));
    assert_eq!(done_new.committed_leaf, seq(2));
}

#[tokio::test]
async fn validated_tool_call_and_ephemeral_step_budget_stay_bounded() {
    let buffer = stream();
    buffer.begin_step(0).unwrap();
    let call_id = CommandKey::from_bytes([4; 16]);
    let call = ProviderToolCall {
        id: ProviderToolCallId::new(call_id.to_string()).unwrap(),
        name: "example".into(),
        arguments: [(
            "large".to_owned(),
            json!(format!("{}\u{1F642}\\\"\n", "x".repeat(48 * 1024))),
        )]
        .into(),
    };
    buffer.tool_call(0, &call).unwrap();

    // Exceeding the ephemeral step byte cap fails closed with BudgetExceeded.
    let huge = "y".repeat(MAX_EPHEMERAL_STEP_BYTES);
    assert!(matches!(
        buffer.text_delta(0, &huge),
        Err(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));

    let mut replay = buffer.subscribe(None);
    let snap = snapshot(&mut replay).await;
    assert_eq!(snap.incomplete_step, Some(0));
    assert_eq!(
        delta(&mut replay).await,
        EphemeralStepEvent::ToolCall {
            step: 0,
            call_id: call_id.clone(),
            name: "example".into(),
            arguments: call.arguments.clone(),
        }
    );

    buffer
        .committed(
            &entry(&buffer, 1, 2, ChatEntryKind::Model),
            Some(0),
            None,
            sseq(11),
        )
        .unwrap();
    buffer
        .committed(
            &entry(
                &buffer,
                2,
                3,
                ChatEntryKind::Tool {
                    call_id: call_id.clone(),
                },
            ),
            None,
            None,
            sseq(12),
        )
        .unwrap();
    let after = snapshot(&mut replay).await;
    assert_eq!(after.committed_leaf, seq(3));
    assert_eq!(after.incomplete_step, None);
}

#[tokio::test]
async fn missing_peer_commit_updates_even_live_tail_before_terminal() {
    let buffer = stream();
    let mut viewer = buffer.subscribe(Some(&cursor(&buffer, 1, 1)));
    let mut wrong_thread = entry(&buffer, 1, 4, ChatEntryKind::Human);
    wrong_thread.thread = ChatThreadId::from_bytes([9; 16]);
    assert!(
        buffer
            .committed(&wrong_thread, None, None, sseq(11))
            .is_err()
    );
    assert!(
        buffer
            .committed(
                &entry(&buffer, 3, 4, ChatEntryKind::Human),
                None,
                Some(&rev(4)),
                sseq(12),
            )
            .unwrap()
    );
    let peer = snapshot(&mut viewer).await;
    assert_eq!(peer.committed_leaf, seq(4));
    assert_eq!(peer.revision, rev(4));
    assert_eq!(peer.terminal, None);

    buffer.fail(RunFailure::AuthorityRevoked).unwrap();
    let failed = snapshot(&mut viewer).await;
    assert_eq!(failed.committed_leaf, seq(4));
    assert_eq!(
        failed.terminal,
        Some(RunTerminal::Failed {
            code: RunFailure::AuthorityRevoked
        })
    );
    assert!(matches!(viewer.next().await, StreamRead::Closed));
}

#[tokio::test]
async fn late_model_ack_clears_its_step_without_rewinding_peer_watermark() {
    let buffer = stream();
    let mut viewer = buffer.subscribe(Some(&cursor(&buffer, 1, 1)));
    buffer.begin_step(0).unwrap();
    buffer.text_delta(0, "pending model").unwrap();
    assert_eq!(
        delta(&mut viewer).await,
        EphemeralStepEvent::TextDelta {
            step: 0,
            text: "pending model".into(),
        }
    );

    let peer = entry(&buffer, 2, 3, ChatEntryKind::Human);
    assert!(buffer.committed(&peer, None, None, sseq(12)).unwrap());
    let before_model_ack = snapshot(&mut viewer).await;
    assert_eq!(before_model_ack.committed_leaf, seq(3));
    assert_eq!(before_model_ack.incomplete_step, Some(0));

    let model = entry(&buffer, 1, 2, ChatEntryKind::Model);
    assert!(buffer.committed(&model, Some(0), None, sseq(11)).unwrap());
    let after_model_ack = snapshot(&mut viewer).await;
    assert_eq!(after_model_ack.committed_leaf, seq(3));
    assert_eq!(after_model_ack.incomplete_step, None);
    buffer.begin_step(1).unwrap();
}

#[tokio::test]
async fn redaction_invalidates_all_retained_viewers_and_cached_checkpoints() {
    let (buffer, redaction) = stream_with_redaction();
    let origin = cursor(&buffer, 1, 1);
    buffer.begin_step(0).unwrap();
    buffer.text_delta(0, "erased text").unwrap();
    buffer
        .committed(
            &entry(&buffer, 1, 2, ChatEntryKind::Model),
            Some(0),
            Some(&rev(2)),
            sseq(11),
        )
        .unwrap();
    let mut old = buffer.subscribe(Some(&origin));
    let mut unopened = buffer.subscribe(None);
    let old_tail = snapshot(&mut buffer.subscribe(None)).await.cursor();
    let mut at_tail = buffer.subscribe(Some(&old_tail));

    // Pending redaction suspends delivery before the transaction settles.
    redaction.send_modify(|s| s.pending += 1);
    let mut suspended = Box::pin(old.next());
    std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(suspended.as_mut(), cx).is_pending())
    })
    .await
    .then_some(())
    .expect("redaction must suspend delivery before the transaction settles");
    drop(suspended);

    // Committing redaction bumps generation and clears pending.
    redaction.send_modify(|s| {
        s.pending -= 1;
        s.generation += 1;
    });

    for subscription in [&mut old, &mut unopened, &mut at_tail] {
        let reset = snapshot(subscription).await;
        assert!(reset.redacted);
        assert_eq!(reset.committed_leaf, seq(2));
        assert_eq!(reset.incomplete_step, None);
        assert_eq!(reset.terminal, None);
    }

    // Post-redaction transient deltas are silently ignored.
    buffer.begin_step(1).unwrap();
    buffer.text_delta(1, "post-redaction ignored").unwrap();
    buffer.fail(RunFailure::Cancelled).unwrap();
    for subscription in [&mut old, &mut unopened, &mut at_tail] {
        let failed = snapshot(subscription).await;
        assert!(failed.redacted);
        assert_eq!(
            failed.terminal,
            Some(RunTerminal::Failed {
                code: RunFailure::Cancelled
            })
        );
        assert!(matches!(subscription.next().await, StreamRead::Closed));
    }
}

#[tokio::test]
async fn redaction_mid_step_preserves_incomplete_step_in_catch_up() {
    let (buffer, redaction) = stream_with_redaction();
    let mut subscriber = buffer.subscribe(None);
    let _ = snapshot(&mut subscriber).await;

    buffer.begin_step(0).unwrap();
    buffer
        .text_delta(0, "partial output before redaction")
        .unwrap();
    assert!(matches!(
        delta(&mut subscriber).await,
        EphemeralStepEvent::TextDelta { step: 0, .. }
    ));

    // Redaction drops the live stream before the Model entry ever commits.
    trigger_redaction(&redaction, true);
    buffer.fail(RunFailure::Cancelled).unwrap();

    let reset = snapshot(&mut subscriber).await;
    assert!(reset.redacted);
    assert_eq!(
        reset.incomplete_step,
        Some(0),
        "mid-step redaction must tell subscribers to discard step 0 transient deltas"
    );
    assert_eq!(
        reset.terminal,
        Some(RunTerminal::Failed {
            code: RunFailure::Cancelled
        })
    );
    assert!(matches!(subscriber.next().await, StreamRead::Closed));
}

#[tokio::test]
async fn failure_before_redaction_and_late_model_ack_track_incomplete_step() {
    // 1. Run fails after streaming deltas, then redaction invalidates the
    //    thread before the subscriber observes the terminal snapshot.
    let (buffer, redaction) = stream_with_redaction();
    let mut subscriber = buffer.subscribe(None);
    let _ = snapshot(&mut subscriber).await;
    buffer.begin_step(0).unwrap();
    buffer
        .text_delta(0, "partial output before failure")
        .unwrap();
    assert!(matches!(
        delta(&mut subscriber).await,
        EphemeralStepEvent::TextDelta { step: 0, .. }
    ));
    buffer.fail(RunFailure::Cancelled).unwrap();
    trigger_redaction(&redaction, true);
    let reset = snapshot(&mut subscriber).await;
    assert!(reset.redacted);
    assert_eq!(reset.incomplete_step, Some(0));
    assert_eq!(
        reset.terminal,
        Some(RunTerminal::Failed {
            code: RunFailure::Cancelled
        })
    );

    // 2. After mid-step redaction, a Human entry seq=3 races ahead of the
    //    Model ACK seq=2 -> late Model ACK must still clear incomplete_step.
    let (buffer2, redaction2) = stream_with_redaction();
    let mut sub2 = buffer2.subscribe(None);
    let _ = snapshot(&mut sub2).await;
    buffer2.begin_step(0).unwrap();
    buffer2.text_delta(0, "in-flight output").unwrap();
    assert!(matches!(
        delta(&mut sub2).await,
        EphemeralStepEvent::TextDelta { step: 0, .. }
    ));
    trigger_redaction(&redaction2, true);
    let human_ahead = entry(&buffer2, 2, 3, ChatEntryKind::Human);
    buffer2
        .committed(&human_ahead, None, None, sseq(12))
        .unwrap();
    let cp_before_ack = snapshot(&mut sub2).await;
    assert!(cp_before_ack.redacted);
    assert_eq!(cp_before_ack.committed_leaf, seq(3));
    assert_eq!(cp_before_ack.incomplete_step, Some(0));
    let late_model = entry(&buffer2, 1, 2, ChatEntryKind::Model);
    buffer2
        .committed(&late_model, Some(0), None, sseq(11))
        .unwrap();
    let cp_after_ack = snapshot(&mut sub2).await;
    assert_eq!(cp_after_ack.committed_leaf, seq(3));
    assert_eq!(cp_after_ack.incomplete_step, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redaction_observed_under_state_lock_blocks_stale_ephemeral_deltas() {
    let (buffer, redaction) = stream_with_redaction();
    let mut sub = buffer.subscribe(None);
    let _ = snapshot(&mut sub).await;

    buffer.begin_step(0).unwrap();
    buffer
        .text_delta(0, "sensitive pre-redaction draft")
        .unwrap();

    // Hold `buffer.state` on a helper thread so `sub.next()` enters its call,
    // signals the deterministic `before_state_lock` hook, and blocks waiting
    // for the state mutex. Then fire redaction WITHOUT touching the producer
    // (`buffer`) and release the mutex. Because `sub.next()` reads the
    // redaction watch strictly after acquiring `self.state`, it must observe
    // the updated redaction generation and return a redacted Snapshot rather
    // than leaking the stale ephemeral TextDelta.
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
    let state_handle = Arc::clone(&buffer.state);
    let holder = std::thread::spawn(move || {
        let _guard = lock(&state_handle);
        locked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    locked_rx.recv().unwrap();

    sub.set_on_contended_state_lock_hook(entered_tx);
    let next_task = tokio::spawn(async move { sub.next().await });
    entered_rx.recv().unwrap();
    assert!(!next_task.is_finished());

    trigger_redaction(&redaction, true);
    release_tx.send(()).unwrap();
    holder.join().unwrap();

    let event = next_task.await.unwrap();
    match event {
        StreamRead::Snapshot(snap) => {
            assert!(snap.redacted);
            assert_eq!(snap.incomplete_step, Some(0));
        }
        other => panic!("expected redacted snapshot, got {other:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn ephemeral_step_chunks_utf8_within_bounds(
        lengths in prop::collection::vec(1usize..=48 * 1024, 1..=16),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let buffer = stream();
        let source = "a\u{0431}\u{1F642}\"\\\u{1} ".repeat(24 * 1024);
        let mut expected = String::new();
        buffer.begin_step(0).unwrap();
        for length in lengths {
            let room = MAX_EPHEMERAL_STEP_BYTES.saturating_sub(expected.len());
            if room == 0 {
                break;
            }
            let length = source.floor_char_boundary(length.min(room));
            if length == 0 {
                break;
            }
            let piece = &source[..length];
            buffer.text_delta(0, piece).unwrap();
            expected.push_str(piece);
        }
        prop_assert!(expected.len() <= MAX_EPHEMERAL_STEP_BYTES);

        let rebuilt = rt.block_on(async {
            let mut sub = buffer.subscribe(None);
            let snap = snapshot(&mut sub).await;
            assert_eq!(snap.incomplete_step, (!expected.is_empty()).then_some(0));
            let mut out = String::new();
            while out.len() < expected.len() {
                let EphemeralStepEvent::TextDelta { step, text } = delta(&mut sub).await else {
                    panic!("expected text delta");
                };
                assert_eq!(step, 0);
                assert!(!text.is_empty() && text.len() <= STREAM_CHUNK_BYTES);
                out.push_str(&text);
            }
            out
        });
        prop_assert_eq!(rebuilt, expected);
    }
}

#[tokio::test]
async fn reconcile_committed_updates_revision_at_same_committed_leaf() {
    let run = AgentRunId::from_bytes([0x91; 16]);
    let rev1 = RevisionId::from_bytes([0x93; 16]);
    let rev2 = RevisionId::from_bytes([0x94; 16]);
    let (redaction_tx, _rx) = tokio::sync::watch::channel(ThreadRedactionState::default());
    let stream = RunStream::new(
        run.clone(),
        thread(),
        ThreadEntrySeq::new(1).unwrap(),
        rev1.clone(),
        sseq(10),
        BranchTaint::default(),
        Arc::new(redaction_tx),
    );
    let mut sub = stream.subscribe(None);
    let initial = snapshot(&mut sub).await;
    assert_eq!(initial.revision, rev1);

    let same_leaf_entry = entry(&stream, 0, 1, ChatEntryKind::Model);
    assert!(
        !stream
            .reconcile_committed(&same_leaf_entry, Some(&rev1), sseq(10))
            .unwrap(),
        "unchanged SpaceSeq at same committed_leaf must be a no-op"
    );
    assert!(
        stream
            .reconcile_committed(&same_leaf_entry, Some(&rev2), sseq(11))
            .unwrap(),
        "newer SpaceSeq at same committed_leaf must advance stream state"
    );
    let updated = snapshot(&mut sub).await;
    assert_eq!(updated.committed_leaf, ThreadEntrySeq::new(1).unwrap());
    assert_eq!(updated.revision, rev2);
}

#[tokio::test]
async fn redacted_stream_guards_backward_and_post_terminal_and_wakes_on_same_leaf_revision() {
    let run = AgentRunId::from_bytes([0x95; 16]);
    let rev1 = RevisionId::from_bytes([0x96; 16]);
    let rev2 = RevisionId::from_bytes([0x97; 16]);
    let rev_old = RevisionId::from_bytes([0x98; 16]);
    let rev_post_term = RevisionId::from_bytes([0x99; 16]);
    let (redaction_tx, _rx) = tokio::sync::watch::channel(ThreadRedactionState::default());
    let stream = RunStream::new(
        run.clone(),
        thread(),
        ThreadEntrySeq::new(2).unwrap(),
        rev1.clone(),
        sseq(20),
        BranchTaint::default(),
        Arc::new(redaction_tx.clone()),
    );
    let mut sub = stream.subscribe(None);
    let initial = snapshot(&mut sub).await;
    assert_eq!(initial.committed_leaf, ThreadEntrySeq::new(2).unwrap());
    assert_eq!(initial.revision, rev1);

    trigger_redaction(&redaction_tx, true);
    let redacted_snap = snapshot(&mut sub).await;
    assert!(redacted_snap.redacted);

    // 1. Older SpaceSeq MUST NOT overwrite `state.revision`.
    let older_entry = entry(&stream, 0, 1, ChatEntryKind::Model);
    assert!(
        !stream
            .reconcile_committed(&older_entry, Some(&rev_old), sseq(19))
            .unwrap(),
        "redacted stream must ignore revision updates with older SpaceSeq"
    );
    let after_older = snapshot(&mut stream.subscribe(None)).await;
    assert_eq!(after_older.revision, rev1);

    // 2. Same `committed_leaf` with strictly higher SpaceSeq advances cleanly,
    //    whereas historical receipts with stale SpaceSeq are rejected monotonically.
    let same_leaf_entry = entry(&stream, 0, 2, ChatEntryKind::Model);
    assert!(
        stream
            .reconcile_committed(&same_leaf_entry, Some(&rev2), sseq(25))
            .unwrap(),
        "redacted stream must advance revision on newer SpaceSeq"
    );
    let same_leaf_snap = snapshot(&mut sub).await;
    assert_eq!(
        same_leaf_snap.committed_leaf,
        ThreadEntrySeq::new(2).unwrap()
    );
    assert_eq!(same_leaf_snap.revision, rev2);
    let stale_receipt_rev = RevisionId::from_bytes([0x9A; 16]);
    let redacted_receipt = entry(&stream, 0, 2, ChatEntryKind::Redacted);
    assert!(
        !stream
            .committed(&same_leaf_entry, None, Some(&stale_receipt_rev), sseq(21))
            .unwrap(),
        "redacted stream committed with stale SpaceSeq must not overwrite revision"
    );
    assert!(
        !stream
            .committed(&redacted_receipt, None, Some(&stale_receipt_rev), sseq(25))
            .unwrap(),
        "equal SpaceSeq receipt must not overwrite reconciled revision"
    );
    assert_eq!(snapshot(&mut stream.subscribe(None)).await.revision, rev2);
    // Subsequent redaction with strictly higher SpaceSeq advances cleanly via reconcile_redaction.
    let rev3 = RevisionId::from_bytes([0x9B; 16]);
    trigger_redaction(&redaction_tx, true);
    assert!(
        stream.reconcile_redaction(sseq(30), None, &rev3),
        "subsequent redaction with strictly higher SpaceSeq must advance cleanly"
    );
    let same_leaf_snap2 = snapshot(&mut sub).await;
    assert_eq!(same_leaf_snap2.revision, rev3);

    // Invalid step-attached commit on non-Model entry fails closed even when redacted.
    assert!(
        stream
            .committed(&redacted_receipt, Some(0), Some(&rev_post_term), sseq(31))
            .is_err(),
        "step-attached commit for non-Model entry must fail closed even on redacted stream"
    );

    // 3. After terminal, background commits (`step == None`) MUST be ignored, while
    //    step-attached commits (`step == Some(_)`) MUST fail closed with `InvalidState`
    //    and leave stream state unchanged.
    stream.finish().unwrap();
    let term_snap = snapshot(&mut sub).await;
    assert_eq!(term_snap.terminal, Some(RunTerminal::Finished));
    let newer_entry = entry(&stream, 1, 3, ChatEntryKind::Model);
    assert!(
        !stream
            .reconcile_committed(&newer_entry, Some(&rev_post_term), sseq(40))
            .unwrap(),
        "redacted stream must ignore post-terminal reconcile_committed"
    );
    assert!(
        !stream
            .committed(&newer_entry, None, Some(&rev_post_term), sseq(40))
            .unwrap(),
        "redacted stream must ignore post-terminal committed(step=None)"
    );
    let step_err = stream
        .committed(&newer_entry, Some(0), Some(&rev_post_term), sseq(40))
        .expect_err("redacted stream must reject post-terminal committed(step=Some(_))");
    assert!(
        matches!(
            step_err,
            DomainError::ValidationFailed { ref diagnostic }
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "expected InvalidState for post-terminal step commit on redacted stream, got {step_err:?}"
    );
    let final_snap = snapshot(&mut stream.subscribe(None)).await;
    assert_eq!(final_snap.committed_leaf, ThreadEntrySeq::new(2).unwrap());
    assert_eq!(final_snap.revision, rev3);
    assert_eq!(final_snap.incomplete_step, None);
}

#[tokio::test]
async fn reconcile_redaction_and_reconcile_committed_never_rewind_revision() {
    let (stream, redaction) = stream_with_redaction();
    let rev1 = RevisionId::from_bytes([0xA1; 16]);
    let rev2 = RevisionId::from_bytes([0xA2; 16]);
    let human_entry = entry(&stream, 0, 1, ChatEntryKind::Human);
    assert!(
        stream
            .reconcile_committed(&human_entry, Some(&rev1), sseq(15))
            .unwrap()
    );

    // Redaction advances generation and pushes `(sseq(20), rev2)` directly.
    trigger_redaction(&redaction, true);
    assert!(stream.reconcile_redaction(sseq(20), None, &rev2));

    // Delayed concurrent `refresh_head` carrying `(sseq(15), rev1)` is rejected monotonically.
    assert!(
        !stream
            .reconcile_committed(&human_entry, Some(&rev1), sseq(15))
            .unwrap(),
        "stale SpaceSeq refresh must never rewind revision back to rev1"
    );
    let snap = snapshot(&mut stream.subscribe(None)).await;
    assert_eq!(snap.committed_leaf, seq(1));
    assert_eq!(snap.revision, rev2);
    assert!(snap.redacted);
}

#[tokio::test]
async fn consecutive_same_leaf_redactions_reject_stale_intermediate_revision() {
    let (stream, redaction) = stream_with_redaction();
    let rev2 = RevisionId::from_bytes([0xB2; 16]);
    let rev3 = RevisionId::from_bytes([0xB3; 16]);
    let rev4 = RevisionId::from_bytes([0xB4; 16]);
    let human_entry = entry(&stream, 0, 1, ChatEntryKind::Human);
    assert!(
        stream
            .reconcile_committed(&human_entry, Some(&rev2), sseq(15))
            .unwrap()
    );

    // First redaction at sseq(20) (`rev3`), second redaction at sseq(25) (`rev4`).
    trigger_redaction(&redaction, true);
    trigger_redaction(&redaction, true);
    assert!(
        stream.reconcile_redaction(sseq(25), None, &rev4),
        "latest redaction sseq(25) must advance stream revision to rev4"
    );

    // Delayed refresh carrying `rev3` from sseq(20) MUST be rejected monotonically.
    let redacted_entry = entry(&stream, 0, 1, ChatEntryKind::Redacted);
    assert!(
        !stream
            .reconcile_committed(&redacted_entry, Some(&rev3), sseq(20))
            .unwrap(),
        "stale sseq(20) refresh must be ignored once sseq(25) reconciled rev4"
    );
    let snap = snapshot(&mut stream.subscribe(None)).await;
    assert_eq!(snap.committed_leaf, seq(1));
    assert_eq!(snap.revision, rev4);
    assert!(snap.redacted);
}

#[tokio::test]
async fn redaction_race_still_advances_leaf_and_clears_step_without_rewinding_revision() {
    // Path A: redaction at SpaceSeq 12 reconciles BEFORE own step commit at SpaceSeq 11, leaf 2.
    let (stream, redaction) = stream_with_redaction();
    let rev_redact = RevisionId::from_bytes([0xC1; 16]);
    let rev_step = RevisionId::from_bytes([0xC2; 16]);
    let mut sub = stream.subscribe(None);
    let _ = snapshot(&mut sub).await;
    stream.begin_step(0).unwrap();
    stream.text_delta(0, "partial").unwrap();

    trigger_redaction(&redaction, true);
    assert!(stream.reconcile_redaction(sseq(12), Some(seq(1)), &rev_redact));
    let _ = snapshot(&mut sub).await;

    let step_entry = entry(&stream, 1, 2, ChatEntryKind::Model);
    assert!(
        stream
            .committed(&step_entry, Some(0), Some(&rev_step), sseq(11))
            .unwrap(),
        "own step commit arriving after higher-seq redaction must clear incomplete step and advance leaf"
    );
    let snap_a = snapshot(&mut stream.subscribe(None)).await;
    assert_eq!(snap_a.committed_leaf, seq(2));
    assert_eq!(snap_a.revision, rev_redact);
    assert_eq!(snap_a.incomplete_step, None);
    assert!(snap_a.redacted);

    // Path B: same SpaceSeq `reconcile_committed` after redaction advances leaf and clears aborted step.
    let (stream_b, redaction_b) = stream_with_redaction();
    let rev_b_redact = RevisionId::from_bytes([0xD1; 16]);
    let rev_b_other = RevisionId::from_bytes([0xD2; 16]);
    stream_b.begin_step(0).unwrap();
    stream_b.text_delta(0, "in-flight").unwrap();
    trigger_redaction(&redaction_b, true);
    assert!(stream_b.reconcile_redaction(sseq(20), Some(seq(1)), &rev_b_redact));

    let step_b = entry(&stream_b, 1, 2, ChatEntryKind::Model);
    assert!(
        stream_b
            .reconcile_committed(&step_b, Some(&rev_b_other), sseq(20))
            .unwrap(),
        "equal-seq reconcile_committed with newer leaf must advance leaf and clear aborted step"
    );
    let snap_b = snapshot(&mut stream_b.subscribe(None)).await;
    assert_eq!(snap_b.committed_leaf, seq(2));
    assert_eq!(snap_b.revision, rev_b_redact);
    assert_eq!(snap_b.incomplete_step, None);
    assert!(snap_b.redacted);
}

#[tokio::test]
async fn reconcile_committed_handles_lower_seq_own_step_redacted_tombstone_and_base_leaf() {
    // 1. Lower-SpaceSeq own-step Model entry arriving after higher-SpaceSeq redaction
    //    must still clear `aborted_step`, advance `committed_leaf`, and preserve newer revision.
    let (stream_a, redaction_a) = stream_with_redaction();
    let rev_redact_a = rev(0xE1);
    let rev_step_a = rev(0xE2);
    stream_a.begin_step(0).unwrap();
    stream_a.text_delta(0, "in-flight").unwrap();
    trigger_redaction(&redaction_a, true);
    assert!(stream_a.reconcile_redaction(sseq(20), Some(seq(1)), &rev_redact_a));
    let model_a = entry(&stream_a, 1, 2, ChatEntryKind::Model);
    assert!(
        stream_a
            .reconcile_committed(&model_a, Some(&rev_step_a), sseq(15))
            .unwrap(),
        "lower-SpaceSeq own-step Model entry must advance leaf and clear aborted_step"
    );
    let snap_a = snapshot(&mut stream_a.subscribe(None)).await;
    assert_eq!(snap_a.committed_leaf, seq(2));
    assert_eq!(snap_a.revision, rev_redact_a);
    assert_eq!(snap_a.incomplete_step, None);
    assert!(snap_a.redacted);

    // 2. Reconciling an earlier Model entry (seq <= base_leaf) must NOT wipe a newer in-flight step.
    let stream_b = stream();
    let step0_entry = entry(&stream_b, 1, 2, ChatEntryKind::Model);
    stream_b.begin_step(0).unwrap();
    stream_b.text_delta(0, "step0").unwrap();
    assert!(
        stream_b
            .committed(&step0_entry, Some(0), Some(&rev(0xE3)), sseq(12))
            .unwrap()
    );
    stream_b.begin_step(1).unwrap();
    stream_b.text_delta(1, "step1 active").unwrap();
    assert!(
        !stream_b
            .reconcile_committed(&step0_entry, Some(&rev(0xE3)), sseq(12))
            .unwrap(),
        "earlier Model entry at seq <= base_leaf must not wipe newer ephemeral step"
    );
    let snap_b = snapshot(&mut stream_b.subscribe(None)).await;
    assert_eq!(snap_b.committed_leaf, seq(2));
    assert_eq!(snap_b.incomplete_step, Some(1));

    // 3. Own-step Redacted tombstone (same run, seq > base_leaf, tainted=true) clears `aborted_step`,
    //    advances `committed_leaf`, and monotonically propagates `entry_tainted`.
    let (stream_c, redaction_c) = stream_with_redaction();
    let rev_redact_c = rev(0xE4);
    stream_c.begin_step(0).unwrap();
    stream_c.text_delta(0, "redacted own step").unwrap();
    trigger_redaction(&redaction_c, true);
    assert!(stream_c.reconcile_redaction(sseq(25), None, &rev_redact_c));
    let mut own_tombstone = entry(&stream_c, 1, 2, ChatEntryKind::Redacted);
    own_tombstone.tainted = true;
    assert!(
        stream_c
            .reconcile_committed(&own_tombstone, Some(&rev_redact_c), sseq(25))
            .unwrap(),
        "own-step Redacted tombstone must clear aborted_step and advance leaf"
    );
    let snap_c = snapshot(&mut stream_c.subscribe(None)).await;
    assert_eq!(snap_c.committed_leaf, seq(2));
    assert_eq!(snap_c.revision, rev_redact_c);
    assert_eq!(snap_c.incomplete_step, None);
    assert!(lock(&stream_c.state).entry_tainted);
}

#[test]
fn step_subscription_preserves_secret_only_taint_without_fabricating_external_bit() {
    let (redaction_tx, _rx) = watch::channel(ThreadRedactionState::default());
    let redaction = Arc::new(redaction_tx);

    // 1. Secret-only `BranchTaint` + committed `tainted: true` entry must keep
    //    only `TAINT_SECRET_CONTENT` without fabricating `TAINT_EXTERNAL_SPACE`.
    let secret_taint = BranchTaint::default();
    secret_taint.mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let secret_stream = RunStream::new(
        AgentRunId::from_bytes([0x41; 16]),
        thread(),
        seq(1),
        rev(1),
        sseq(10),
        secret_taint,
        Arc::clone(&redaction),
    );
    let mut secret_entry = entry(&secret_stream, 1, 2, ChatEntryKind::Model);
    secret_entry.tainted = true;
    secret_stream.begin_step(0).unwrap();
    secret_stream
        .committed(&secret_entry, Some(0), Some(&rev(2)), sseq(11))
        .unwrap();
    let secret_sub = secret_stream.subscribe(None);
    assert_eq!(
        secret_sub.taint_bits(),
        notarium_core::auth::TAINT_SECRET_CONTENT
    );

    // 2. Paired control: clean `BranchTaint` + committed `tainted: true` entry
    //    must conservatively synthesize `TAINT_EXTERNAL_SPACE`.
    let clean_stream = RunStream::new(
        AgentRunId::from_bytes([0x42; 16]),
        thread(),
        seq(1),
        rev(1),
        sseq(10),
        BranchTaint::default(),
        redaction,
    );
    let mut ext_entry = entry(&clean_stream, 1, 2, ChatEntryKind::Model);
    ext_entry.tainted = true;
    clean_stream.begin_step(0).unwrap();
    clean_stream
        .committed(&ext_entry, Some(0), Some(&rev(2)), sseq(11))
        .unwrap();
    let ext_sub = clean_stream.subscribe(None);
    assert_eq!(
        ext_sub.taint_bits(),
        notarium_core::auth::TAINT_EXTERNAL_SPACE
    );
}
