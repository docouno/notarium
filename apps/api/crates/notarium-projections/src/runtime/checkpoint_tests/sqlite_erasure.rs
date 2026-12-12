use super::*;
use notarium_core::{
    model::NoteRef,
    ports::{
        AppendChat, ChatEntryKind, ChatInputBody, ChatPort, ChatThreadKind, CreateChat,
        RedactChatEntry,
    },
};

fn dir_contains_bytes(dir: &Path, needle: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && let Ok(bytes) = std::fs::read(&path)
            && bytes.windows(needle.len()).any(|w| w == needle)
        {
            return true;
        }
    }
    false
}

pub(super) async fn prepare_redaction(
    canonical: &CanonicalStore,
    ctx: &SpaceContext,
    note: &NoteId,
) -> (SpaceSeq, RedactChatEntry) {
    let thread = ChatThreadId::from_bytes(entropy());
    canonical
        .create_chat(
            ctx.clone(),
            Mutation {
                identity: command_identity(ctx),
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: ctx.auth().principal().clone(),
                    project_folder: None,
                    title: "Redaction fence test".into(),
                },
            },
        )
        .await
        .unwrap();
    let entry = canonical
        .append_chat(
            ctx.clone(),
            Mutation {
                identity: command_identity(ctx),
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Mentions survivor".into()),
                    referenced_notes: vec![NoteRef {
                        space_id: ctx.scope().space_id.clone(),
                        note_id: note.clone(),
                    }],
                    tainted: false,
                    compacts_through: None,
                    egress_delta: None,
                    tool_calls: Vec::new(),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            },
        )
        .await
        .unwrap();
    let thread_head = canonical
        .read_chat(
            ctx.clone(),
            notarium_core::ports::ChatRead {
                thread: thread.clone(),
                leaf: entry.value.seq,
                before: None,
                after: None,
                max_entries: notarium_core::ports::PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap();
    (
        entry.receipt.seq(),
        RedactChatEntry {
            thread,
            entry: entry.value.seq,
            expected_thread_revision: thread_head.thread.revision,
        },
    )
}

#[tokio::test]
async fn rebind_waits_for_redaction_after_selecting_the_cut() {
    use notarium_core::{
        ports::{EventBusPort, SpaceEventKind},
        receipt::ChangeCursor,
    };

    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, writer) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let ctx = owner(&canonical).await;
    let scope = ctx.scope();
    let note = create(&canonical, &ctx, "survivor", "# Survivor".into()).await;
    let (seq, redaction) = prepare_redaction(&canonical, &ctx, &note.value.note).await;
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let mut runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();
    engine
        .wait_for_projected(scope, seq, &budget())
        .await
        .unwrap();
    let mut stream = engine
        .event_bus()
        .subscribe(
            ctx.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after: seq,
            },
        )
        .await
        .unwrap();
    runtime
        .rotate(generation.checked_next().unwrap(), &budget())
        .await
        .unwrap();
    engine
        .wait_for_projected(scope, seq, &budget())
        .await
        .unwrap();
    let mut admission = engine
        .pause_before_rebind_admission_for_test(scope)
        .unwrap();
    let mut rebind = tokio::spawn(async move { stream.next().await });
    tokio::time::timeout(
        Duration::from_secs(5),
        admission.reached_feed_boundary_for_test(),
    )
    .await
    .unwrap()
    .unwrap();

    // Freeze the selected cut while a pure redaction advances the live floor.
    let mut held = engine.pause_before_catch_up_for_test(scope).unwrap();
    create(&canonical, &ctx, "pending", "Pending".into()).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        held.reached_feed_boundary_for_test(),
    )
    .await
    .unwrap()
    .unwrap();
    let redacted = canonical
        .redact_chat_entry(
            ctx.clone(),
            Mutation {
                identity: command_identity(&ctx),
                preconditions: Preconditions::default(),
                input: redaction,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        canonical
            .live_visibility_fence()
            .try_read(scope)
            .unwrap()
            .required_erasure_seq(),
        redacted.receipt.seq()
    );
    admission.resume_for_test().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut rebind)
            .await
            .is_err(),
        "the live lookup is still bound but its selected cut predates redaction"
    );
    held.resume_for_test().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rebind)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(event.kind, SpaceEventKind::ResyncRequired));
    assert!(event.seq >= redacted.receipt.seq());
    runtime.shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn sqlite_purge_and_redaction_advance_required_erasure_seq_and_scrub_async() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let (canonical, writer) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(entropy()),
        root.clone(),
    ))
    .await
    .unwrap();
    let ctx = owner(&canonical).await;
    let victim = create(&canonical, &ctx, "victim", "# Secret victim\n".into()).await;
    let survivor = create(&canonical, &ctx, "survivor", "# Survivor\n".into()).await;
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let runtime = start(&canonical, &derived, &root).await;
    let engine = runtime.engine();

    engine
        .wait_for_projected(ctx.scope(), survivor.receipt.seq(), &budget())
        .await
        .unwrap();
    let index_dir = root.space_fast_index_dir(generation, &ctx.scope().space_id);
    assert!(
        dir_contains_bytes(&index_dir, victim.value.note.as_str().as_bytes())
            || derived
                .note_by_id(ctx.scope(), survivor.receipt.seq(), &victim.value.note)
                .await
                .unwrap()
                .is_some()
    );

    // Create a chat entry referencing survivor, then redact it to verify pure redaction
    // advances required_erasure_seq without retiring the live note dense lookup.
    let (seq, redaction) = prepare_redaction(&canonical, &ctx, &survivor.value.note).await;
    engine
        .wait_for_projected(ctx.scope(), seq, &budget())
        .await
        .unwrap();
    // Retain a snapshot before redaction and verify it fails closed once
    // RedactChatEntry advances required_erasure_seq (even after catch-up).
    let pre_redact_snap = engine
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(
        pre_redact_snap
            .lookup(&survivor.value.note)
            .unwrap()
            .is_some()
    );

    let redacted = canonical
        .redact_chat_entry(
            ctx.clone(),
            Mutation {
                identity: command_identity(&ctx),
                preconditions: Preconditions::default(),
                input: redaction,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        canonical
            .live_visibility_fence()
            .required_erasure_seq(ctx.scope()),
        redacted.receipt.seq(),
    );
    // Live dense lookup stays admitted across pure chat redaction.
    assert!(
        canonical
            .live_visibility_fence()
            .try_read(ctx.scope())
            .is_ok()
    );
    assert!(matches!(
        pre_redact_snap.lookup(&survivor.value.note),
        Err(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::CursorStale
    ));
    let cut_after_redact = engine
        .wait_for_projected(ctx.scope(), SpaceSeq::ZERO, &budget())
        .await
        .unwrap();
    assert!(cut_after_redact.projected_seq >= redacted.receipt.seq());
    assert!(matches!(
        pre_redact_snap.lookup(&survivor.value.note),
        Err(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::CursorStale
    ));
    drop(pre_redact_snap);

    // Retain a pre-purge snapshot and live bitmap iterators, and verify none of
    // them can yield stale items or resurrect even AFTER the async projector
    // catches up and re-admits the Space onto the same gate.
    let pre_purge_snap = engine
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(pre_purge_snap.lookup(&victim.value.note).unwrap().is_some());
    let root_folder = canonical
        .live_visibility_fence()
        .try_read(ctx.scope())
        .unwrap()
        .root_folder_id()
        .clone();
    let mut pre_purge_subtree = pre_purge_snap.folder_subtree(&root_folder).await.unwrap();
    // Pull 1 of the 2 visible notes so both retained iterators are proven
    // non-empty and still have remaining items buffered before purge.
    assert!(pre_purge_subtree.next().is_some());
    let match_all_filter = notarium_core::query::FieldFilterAstV1 {
        version: 1,
        predicate: notarium_core::query::Predicate::Not(Box::new(
            notarium_core::query::Predicate::Any(Vec::new()),
        )),
    };
    let mut pre_purge_filtered = pre_purge_snap
        .filter_notes(&match_all_filter)
        .await
        .unwrap()
        .expect("non-empty predicate returns bitmap iterator");
    assert!(pre_purge_filtered.next().is_some());
    let empty_filter = notarium_core::query::FieldFilterAstV1 {
        version: 1,
        predicate: notarium_core::query::Predicate::All(Vec::new()),
    };
    assert!(
        pre_purge_snap
            .filter_notes(&empty_filter)
            .await
            .unwrap()
            .is_none()
    );

    // Now purge victim note: required_erasure_seq advances immediately, async projector
    // physically deletes derived rows and supersedes pre-purge mmap checkpoints.
    let purged = canonical
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: command_identity(&ctx),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: victim.value.note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        canonical
            .live_visibility_fence()
            .required_erasure_seq(ctx.scope()),
        purged.receipt.seq(),
    );
    // Waiting with target ZERO still waits until projected_seq >= required_erasure_seq.
    let cut_after_purge = engine
        .wait_for_projected(ctx.scope(), SpaceSeq::ZERO, &budget())
        .await
        .unwrap();
    assert!(cut_after_purge.projected_seq >= purged.receipt.seq());
    assert!(
        pre_purge_subtree.next().is_none(),
        "retained pre-purge folder_subtree iterator must yield zero items after purge"
    );
    assert!(
        pre_purge_filtered.next().is_none(),
        "retained pre-purge filter_notes iterator must yield zero items after purge"
    );
    drop(pre_purge_subtree);
    drop(pre_purge_filtered);
    assert!(
        matches!(
            pre_purge_snap.filter_notes(&empty_filter).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::CursorStale
        ),
        "stale pre-purge snapshot must fail filter_notes before empty-predicate short-circuit"
    );
    assert!(
        matches!(
            pre_purge_snap.lookup(&victim.value.note),
            Err(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::CursorStale
        ),
        "retained pre-purge snapshot must never resurrect after post-purge re-admission"
    );
    assert!(
        matches!(
            pre_purge_snap.lookup(&NoteId::from_bytes([0xFF; 16])),
            Err(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::CursorStale
        ),
        "stale pre-purge snapshot must return CursorStale before checking dense_id (no existence oracle)"
    );
    drop(pre_purge_snap);
    assert!(
        derived
            .note_by_id(
                ctx.scope(),
                cut_after_purge.projected_seq,
                &victim.value.note
            )
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !dir_contains_bytes(&index_dir, victim.value.note.as_str().as_bytes()),
        "async projector must reclaim pre-purge mmap checkpoints containing purged note IDs"
    );
    let snap = engine
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(snap.lookup(&victim.value.note).unwrap().is_none());
    assert!(snap.lookup(&survivor.value.note).unwrap().is_some());

    drop(snap);
    drop(engine);
    runtime.shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn sqlite_offline_purge_hydrates_required_erasure_seq_and_scrubs_on_restart() {
    let scratch = Scratch::new();
    let root = scratch.root();
    let installation = InstallationId::from_bytes(entropy());
    let config = CanonicalConfig::local_default(installation, root.clone());
    let (canonical, writer) = CanonicalRuntime::open(config.clone()).await.unwrap();
    let ctx = owner(&canonical).await;
    let victim = create(&canonical, &ctx, "offline-victim", "# Offline\n".into()).await;
    let survivor = create(&canonical, &ctx, "offline-keep", "# Keep\n".into()).await;
    let generation = ProjectionGeneration::new(GENERATION).unwrap();
    let derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let runtime = start(&canonical, &derived, &root).await;
    runtime
        .engine()
        .wait_for_projected(ctx.scope(), survivor.receipt.seq(), &budget())
        .await
        .unwrap();
    runtime.shutdown().await.unwrap();

    // Purge while the projector is offline, then fully restart canonical too.
    let purged = canonical
        .delete_note(
            ctx.clone(),
            Mutation {
                identity: command_identity(&ctx),
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: victim.value.note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    drop(canonical);
    writer.shutdown().await.unwrap();

    let (reopened_canonical, reopened_writer) = CanonicalRuntime::open(config).await.unwrap();
    let reopened_derived = DerivedStore::open_sqlite(&root, generation).await.unwrap();
    let reopened_runtime = start(&reopened_canonical, &reopened_derived, &root).await;
    let cut = reopened_runtime
        .engine()
        .wait_for_projected(ctx.scope(), SpaceSeq::ZERO, &budget())
        .await
        .unwrap();
    assert!(cut.projected_seq >= purged.receipt.seq());
    assert_eq!(
        reopened_canonical
            .live_visibility_fence()
            .required_erasure_seq(ctx.scope()),
        purged.receipt.seq(),
    );
    let snap = reopened_runtime
        .engine()
        .acquire_snapshot(ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(snap.lookup(&victim.value.note).unwrap().is_none());
    assert!(snap.lookup(&survivor.value.note).unwrap().is_some());
    let index_dir = root.space_fast_index_dir(generation, &ctx.scope().space_id);
    assert!(!dir_contains_bytes(
        &index_dir,
        victim.value.note.as_str().as_bytes()
    ));

    drop(snap);
    reopened_runtime.shutdown().await.unwrap();
    reopened_writer.shutdown().await.unwrap();
}
