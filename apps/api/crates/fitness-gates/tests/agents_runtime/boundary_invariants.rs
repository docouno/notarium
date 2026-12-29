//! Focused dual-DB (SQLite + PostgreSQL 16) invariant tests for:
//! 1. Monotonic thread-level chat taint and archived-Space closing claim release.
//! 2. Unified Two-Phase Space Boundary Gate across canonical, projection, event,
//!    and search ports.
//! 3. Type-isolated approved Keeper abilities (`ApprovedAbilitiesPin`) and
//!    batch-loaded ability egress verification.
//! 4. Unbounded repeated abandoned-claim recovery via `reclaim_local_abandoned_run`.
//! 5. Single-note self-claim enforcement on `toTitle` authored links and uniform
//!    `InAppProvider` error collapse across direct MCP tools.

use super::{
    real_reads::ProjectorHarness,
    runtime_ability_cases::{
        approve_disclosure, identity, loopback_provider, read_request, send_ollama,
    },
    *,
};
use notarium_agents::chats::{AgentRunSupervisor, ChatRunOptions, ExclusiveDataRoot, StartChatRun};
use notarium_canonical::CreateFolderSpec;
use notarium_core::{
    auth::{
        AuthenticatedCredential, ChatAudience, EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole,
        VerifiedHuman,
    },
    classes::DocClass,
    error::{CommitEffect, OperationalFailure, RetryAdvice, ValidationReason},
    model::NoteRef,
    ports::{
        AbilityIdentity, AbilityRef, AbilityScope, AccountMutation, AppendChat,
        ApprovedAbilitiesPin, BranchEgressScope, ChangeRead, ChatEntryKind, ChatInputBody,
        ChatPort, ChatRead, ChatRunRequest, ChatThreadKind, CreateChat, CreateNote, CreateSpace,
        EventBusPort, FinishChatRunOutcome, ForkChat, GetNote, JobQuery, Link, LinkBatch,
        LinkTarget, Mutation, NoteWritePort, PageLimit, Preconditions, ProviderAttachmentTarget,
        ProviderEgressRequest, RenameNote, SearchQuery, SubmitUserChatInput, SubmitUserChatOutcome,
    },
    query::{FieldFilterAstV1, Predicate, ReadRequest},
    receipt::{AwaitWatermarks, ChangeCursor},
};
use notarium_search::{
    SearchDependencies, SearchEngine,
    config::{SearchConfig, VectorMode},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio::{
    net::TcpListener,
    time::{sleep, timeout},
};

fn make_unrestricted_filter() -> FieldFilterAstV1 {
    FieldFilterAstV1 {
        version: 1,
        predicate: Predicate::All(Vec::new()),
    }
}

async fn fresh_human(fixture: &RuntimeFixture) -> AccountContext {
    AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_chat_monotonic_taint_and_archived_closing_release() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_chat_monotonic_taint_and_archived_closing_release(
        false,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_chat_monotonic_taint_and_archived_closing_release() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_chat_monotonic_taint_and_archived_closing_release(
        true,
    ))
    .await;
}

async fn exercise_chat_monotonic_taint_and_archived_closing_release(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "chat_monotonic_taint").await;
    let human = fresh_human(&fixture).await;
    let owner_id = human.auth().principal().clone();
    let personal = fixture.personal_scope().await;
    let shared_space = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xA1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xA1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Monotonic Taint Foreign".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = fresh_human(&fixture).await;
    let personal_scope =
        SpaceContext::new(human.auth().clone(), personal.scope().clone(), budget()).unwrap();

    // Create a primary thread and a separate clean control thread.
    let thread = ChatThreadId::from_bytes([0xA2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let clean_thread =
        ChatThreadId::from_bytes([0xA2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    for (idx, tid) in [(1u8, &thread), (2u8, &clean_thread)] {
        fixture
            .canonical
            .create_chat(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xA2, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xA2 + idx; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateChat {
                        thread: tid.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner_id.clone(),
                        project_folder: None,
                        title: format!("Thread {idx}"),
                    },
                },
            )
            .await
            .unwrap();
    }

    // 1. Taint `thread` with a tainted model turn, then fork back to ancestor 0.
    //    Monotonic thread taint keeps `thread` tainted across fork and reads,
    //    while `clean_thread` stays untainted (paired positive control).
    let run1 = AgentRunId::from_bytes([0xA3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let run1_auth = human
        .auth()
        .for_agent_run(
            run1.clone(),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let run1_ctx =
        SpaceContext::new(run1_auth.clone(), personal_scope.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            run1_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: thread.clone(),
                run: run1.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let tainted_entry = fixture
        .canonical
        .append_chat(
            run1_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xA3; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Observed external Space.".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            },
        )
        .await
        .unwrap()
        .value;

    // 2. `append_chat` checks `preconditions.revision` BEFORE validating foreign
    //    `referenced_notes`: a stale revision returns `RevisionConflict` (not
    //    `ResourceNotFound` / `InvalidQuery`).
    let stale_rev_err = fixture
        .canonical
        .append_chat(
            run1_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xA4; 32]),
                },
                preconditions: Preconditions {
                    revision: Some(RevisionId::from_bytes([0xFE; 16])),
                    ..Preconditions::default()
                },
                input: AppendChat {
                    thread: thread.clone(),
                    parent: tainted_entry.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("stale rev with missing foreign ref".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: vec![NoteRef {
                        space_id: shared_space.history.space_id.clone(),
                        note_id: NoteId::from_bytes([0xFE; 16]),
                    }],
                    tainted: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            stale_rev_err,
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
        ),
        "pg={pg}: append_chat must check preconditions.revision before foreign referenced_notes, got {:?}",
        stale_rev_err.err()
    );

    // Clear run1 and fork back to ancestor 0.
    let cleared = fixture
        .canonical
        .finish_run_if_queue_empty(
            run1_ctx,
            ChatRunRequest {
                thread: thread.clone(),
                expected_run: run1,
            },
        )
        .await
        .unwrap();
    assert_eq!(cleared.outcome, FinishChatRunOutcome::Cleared);

    fixture
        .canonical
        .fork_chat(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xA5; 32]),
                },
                preconditions: Preconditions::default(),
                input: ForkChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                },
            },
        )
        .await
        .unwrap();

    // Reading the forked thread with a fresh AgentRun MUST propagate monotonic taint;
    // reading `clean_thread` keeps BranchTaint false.
    assert!(
        human.auth().taint().is_tainted(),
        "pg={pg}: fork_chat on a monotonically tainted thread must propagate taint to the caller"
    );
    let clean_human = fresh_human(&fixture).await;
    let read_forked_auth = clean_human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xA3, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            clean_human.auth().spaces().clone(),
        )
        .unwrap();
    let forked_view = fixture
        .canonical
        .read_chat(
            SpaceContext::new(
                read_forked_auth.clone(),
                personal_scope.scope().clone(),
                budget(),
            )
            .unwrap(),
            ChatRead {
                thread: thread.clone(),
                leaf: ThreadEntrySeq::ZERO,
                before: None,
                after: None,
                max_entries: PageLimit::new(20).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(
        forked_view.thread.tainted,
        "pg={pg}: forked thread must remain monotonically tainted"
    );
    assert!(
        read_forked_auth.taint().is_tainted(),
        "pg={pg}: reading monotonically tainted forked thread must mark caller BranchTaint"
    );

    let read_clean_auth = clean_human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xA3, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            clean_human.auth().spaces().clone(),
        )
        .unwrap();
    let clean_view = fixture
        .canonical
        .read_chat(
            SpaceContext::new(
                read_clean_auth.clone(),
                personal_scope.scope().clone(),
                budget(),
            )
            .unwrap(),
            ChatRead {
                thread: clean_thread.clone(),
                leaf: ThreadEntrySeq::ZERO,
                before: None,
                after: None,
                max_entries: PageLimit::new(20).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(!clean_view.thread.tainted);
    assert!(
        !read_clean_auth.taint().is_tainted(),
        "pg={pg}: clean control thread must keep BranchTaint false"
    );

    // 3. Archived Space + pending input: `finish_run_if_queue_empty` for the active
    //    run owner releases the active claim cleanly (`Cleared`) under
    //    `ClosingClaimRelease`, while a non-owner run fails closed (`ResourceNotFound`).
    let shared_ctx = SpaceContext::new(
        clean_human.auth().clone(),
        shared_space.history.clone(),
        budget(),
    )
    .unwrap();
    let arch_thread = ChatThreadId::from_bytes([0xA4, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA4, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xA6; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: arch_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Archive Closing Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let arch_run = AgentRunId::from_bytes([0xA4, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let arch_run_auth = clean_human
        .auth()
        .for_agent_run(
            arch_run.clone(),
            shared_space.history.space_id.clone(),
            ChatAudience::Personal,
            clean_human.auth().spaces().clone(),
        )
        .unwrap();
    let arch_run_ctx =
        SpaceContext::new(arch_run_auth, shared_space.history.clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            arch_run_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: arch_thread.clone(),
                run: arch_run.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    // Queue a pending input while `arch_run` is active.
    let queued = fixture
        .canonical
        .submit_user_chat_input(
            shared_ctx,
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: shared_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA4, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xA7; 32]),
                },
                id: PendingInputId::from_bytes([0xA4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                thread: arch_thread.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                body: "queued before archive".into(),
                mentions_agent: false,
            },
        )
        .await
        .unwrap();
    assert!(matches!(queued, SubmitUserChatOutcome::Queued(_)));

    // Archive `shared_space` in Canonical while the active run holds its claim.
    let archived_rows = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE spaces SET lifecycle_state='archived' WHERE space_id='{}'",
            shared_space.history.space_id.as_str()
        ))
        .await
        .expect("archive shared space in canonical");
    assert_eq!(archived_rows, 1);

    // Non-owner run attempting to finish on archived Space MUST fail closed.
    let other_run = AgentRunId::from_bytes([0xA4, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    let other_run_auth = clean_human
        .auth()
        .for_agent_run(
            other_run.clone(),
            shared_space.history.space_id.clone(),
            ChatAudience::Personal,
            clean_human.auth().spaces().clone(),
        )
        .unwrap();
    let other_err = fixture
        .canonical
        .finish_run_if_queue_empty(
            SpaceContext::new(other_run_auth, shared_space.history.clone(), budget()).unwrap(),
            ChatRunRequest {
                thread: arch_thread.clone(),
                expected_run: other_run,
            },
        )
        .await;
    assert!(
        matches!(
            other_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: non-owner run on archived Space must fail ResourceNotFound, got {:?}",
        other_err.err()
    );

    // Active owner releasing its own claim on archived Space MUST succeed (`Cleared`)
    // even with a pending input queued before archive.
    let closing_ok = fixture
        .canonical
        .finish_run_if_queue_empty(
            arch_run_ctx,
            ChatRunRequest {
                thread: arch_thread,
                expected_run: arch_run,
            },
        )
        .await
        .expect("pg/sqlite: active owner on archived Space must release claim cleanly");
    assert_eq!(closing_ok.outcome, FinishChatRunOutcome::Cleared);
    assert!(
        closing_ok
            .cancelled_inputs
            .contains(&PendingInputId::from_bytes([
                0xA4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1
            ])),
        "pg={pg}: closing finish_run_if_queue_empty must report cancelled pending inputs"
    );

    // 4. Bitmask monotonicity (`TAINT_SECRET_CONTENT` preserved without fabricating
    //    `TAINT_EXTERNAL_SPACE`, then monotonically ORed when `TAINT_EXTERNAL_SPACE` arrives).
    let secret_thread = ChatThreadId::from_bytes([0xA7; 16]);
    let secret_auth = fresh_human(&fixture).await.auth().clone();
    secret_auth
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let secret_scope = SpaceContext::new(secret_auth, personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .create_chat(
            secret_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xA7; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: secret_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Secret Mask Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let secret_entry = fixture
        .canonical
        .append_chat(
            secret_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xA8; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: secret_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("secret bitmask append".into()),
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
    let reader_secret = fresh_human(&fixture).await.auth().clone();
    fixture
        .canonical
        .read_chat(
            SpaceContext::new(reader_secret.clone(), personal.scope().clone(), budget()).unwrap(),
            ChatRead {
                thread: secret_thread.clone(),
                leaf: secret_entry.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        reader_secret.taint().bits(),
        notarium_core::auth::TAINT_SECRET_CONTENT,
        "pg={pg}: secret-only thread must preserve TAINT_SECRET_CONTENT without fabricating TAINT_EXTERNAL_SPACE"
    );
    let ext_append_auth = fresh_human(&fixture).await.auth().clone();
    ext_append_auth.taint().mark_external_read();
    let ext_entry = fixture
        .canonical
        .append_chat(
            SpaceContext::new(ext_append_auth, personal.scope().clone(), budget()).unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA7, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xA9; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: secret_thread.clone(),
                    parent: secret_entry.seq,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("monotonic external append".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let reader_both = fresh_human(&fixture).await.auth().clone();
    fixture
        .canonical
        .read_chat(
            SpaceContext::new(reader_both.clone(), personal.scope().clone(), budget()).unwrap(),
            ChatRead {
                thread: secret_thread,
                leaf: ext_entry.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        reader_both.taint().bits(),
        notarium_core::auth::TAINT_EXTERNAL_SPACE | notarium_core::auth::TAINT_SECRET_CONTENT,
        "pg={pg}: monotonic bitwise-OR must preserve both TAINT_SECRET_CONTENT and TAINT_EXTERNAL_SPACE"
    );

    // 5. SpaceGroup / Shared thread `append_chat` with foreign non-Instance `referenced_notes`
    //    must reject with `CrossSpaceTainted` BEFORE probing note existence (both existing and
    //    absent foreign notes return identical `CrossSpaceTainted`).
    let fresh_owner = fresh_human(&fixture).await;
    let oracle_space = fixture
        .control
        .create_space(
            fresh_owner.clone(),
            AccountMutation {
                identity: identity(&fixture, &fresh_owner, 0xAD).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xAD; 16]),
                    kind: SpaceKind::Shared,
                    name: "Active Shared Oracle Check".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let foreign_note = NoteId::from_bytes([0xAC; 16]);
    fixture
        .canonical
        .create_note(
            SpaceContext::new(
                fresh_human(&fixture).await.auth().clone(),
                personal.scope().clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xAC; 16]),
                    hash: ContentDigest::from_bytes([0xAC; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: foreign_note.clone(),
                    parent: None,
                    slug: "foreign-oracle-note".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Foreign Note\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let group_thread = ChatThreadId::from_bytes([0xAA; 16]);
    fixture
        .canonical
        .create_chat(
            SpaceContext::new(
                fresh_human(&fixture).await.auth().clone(),
                oracle_space.history.clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: oracle_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xAA, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xAA; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: group_thread.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Group No Oracle".into(),
                },
            },
        )
        .await
        .unwrap();
    let absent_foreign_note = NoteId::from_bytes([0xAB; 16]);
    for (idx, probe_note) in [foreign_note, absent_foreign_note].into_iter().enumerate() {
        let probe_auth = fresh_human(&fixture).await.auth().clone();
        let err = fixture
            .canonical
            .append_chat(
                SpaceContext::new(probe_auth.clone(), oracle_space.history.clone(), budget())
                    .unwrap(),
                Mutation {
                    identity: CommandIdentity {
                        scope: oracle_space.history.clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xAA,
                            2 + idx as u8,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            1,
                        ]),
                        hash: ContentDigest::from_bytes([0xAB + idx as u8; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: group_thread.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("probe foreign ref".into()),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        referenced_notes: vec![NoteRef {
                            space_id: personal.scope().space_id.clone(),
                            note_id: probe_note,
                        }],
                        tainted: false,
                    },
                },
            )
            .await;
        assert!(
            matches!(err, Err(PortError::Domain(DomainError::CrossSpaceTainted))),
            "pg={pg}: SpaceGroup foreign ref probe #{idx} must reject CrossSpaceTainted before probing note existence, got {:?}",
            err.err()
        );
        assert!(
            !probe_auth.taint().is_tainted(),
            "pg={pg}: early SpaceGroup CrossSpaceTainted rejection must not probe foreign note rows"
        );
    }

    // 6. Bit-31 (`1u32 << 31`) taint mask persistence in SQLite + Postgres BIGINT:
    let bit31 = 1u32 << 31;
    let bit31_thread = ChatThreadId::from_bytes([0xB1; 16]);
    let bit31_auth = fresh_human(&fixture).await.auth().clone();
    bit31_auth.taint().mark_bits(bit31);
    let bit31_scope = SpaceContext::new(bit31_auth, personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .create_chat(
            bit31_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xB1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xB1; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: bit31_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Bit31 Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let bit31_entry = fixture
        .canonical
        .append_chat(
            bit31_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xB1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xB2; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: bit31_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("bit31 message".into()),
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
    let bit31_reader = fresh_human(&fixture).await.auth().clone();
    fixture
        .canonical
        .read_chat(
            SpaceContext::new(bit31_reader.clone(), personal.scope().clone(), budget()).unwrap(),
            ChatRead {
                thread: bit31_thread.clone(),
                leaf: bit31_entry.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        bit31_reader.taint().bits(),
        bit31,
        "pg={pg}: bit-31 taint mask must round-trip without truncation"
    );
    let bit31_content_reader = fresh_human(&fixture).await.auth().clone();
    let bit31_contents = fixture
        .canonical
        .read_chat_contents(
            SpaceContext::new(
                bit31_content_reader.clone(),
                personal.scope().clone(),
                budget(),
            )
            .unwrap(),
            notarium_core::ports::ChatContentRead {
                thread: bit31_thread,
                leaf: bit31_entry.seq,
                entries: vec![bit31_entry.seq],
            },
        )
        .await
        .unwrap();
    assert_eq!(bit31_contents[0].content.taint_mask(), bit31);
    assert_eq!(bit31_content_reader.taint().bits(), bit31);

    // 7. `enqueue_chat_tx` taint is immediately visible in `read_projection_chat_heads`
    //    even before any new thread revision is written (closing `chat_backlinks` zero-taint bypass).
    let enq_thread = ChatThreadId::from_bytes([0xB3; 16]);
    let enq_owner = fresh_human(&fixture).await;
    let enq_scope =
        SpaceContext::new(enq_owner.auth().clone(), personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .create_chat(
            enq_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xB3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xB3; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: enq_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Enqueue Projection Taint".into(),
                },
            },
        )
        .await
        .unwrap();
    let enq_run = AgentRunId::from_bytes([0xB3; 16]);
    let enq_run_auth = enq_owner
        .auth()
        .for_agent_run(
            enq_run.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            enq_owner.auth().spaces().clone(),
        )
        .unwrap();
    let enq_run_ctx = SpaceContext::new(enq_run_auth, personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            enq_run_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: enq_thread.clone(),
                run: enq_run.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let enq_tainted_auth = fresh_human(&fixture).await.auth().clone();
    enq_tainted_auth
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let queued_taint = fixture
        .canonical
        .submit_user_chat_input(
            SpaceContext::new(enq_tainted_auth, personal.scope().clone(), budget()).unwrap(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xB3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xB4; 32]),
                },
                id: PendingInputId::from_bytes([0xB3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                thread: enq_thread.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                body: "queued under secret taint".into(),
                mentions_agent: false,
            },
        )
        .await
        .unwrap();
    assert!(matches!(queued_taint, SubmitUserChatOutcome::Queued(_)));
    let proj_heads = fixture
        .canonical
        .read_projection_chat_heads(
            &notarium_core::ports::MaintenanceContext {
                authority: notarium_core::ports::ServiceAuthority::admit(
                    notarium_core::ports::ServicePurpose::Projection,
                ),
                budget: budget(),
            },
            personal.scope(),
            None,
            std::slice::from_ref(&enq_thread),
        )
        .await
        .unwrap();
    let proj_head = proj_heads
        .get(&enq_thread)
        .expect("projection head must exist");
    assert_eq!(
        proj_head.taint_mask,
        notarium_core::auth::TAINT_SECRET_CONTENT,
        "pg={pg}: read_projection_chat_heads must reflect live ext_space_tainted_mask updated by enqueue_chat_tx"
    );
    assert!(proj_head.thread.tainted);

    // 8. `ReplayPolicy::Chat` mismatched-hash foreign `referenced_notes` must NOT probe
    //    foreign notes (returns `IdempotencyKeyReused` with zero taint for both existing
    //    and absent foreign notes), AND collapsing `egress_delta` on foreign Space must
    //    commit cross-Space taint on witness failure.
    let replay_thread = ChatThreadId::from_bytes([0xB5; 16]);
    let replay_owner = fresh_human(&fixture).await;
    let replay_scope = SpaceContext::new(
        replay_owner.auth().clone(),
        personal.scope().clone(),
        budget(),
    )
    .unwrap();
    fixture
        .canonical
        .create_chat(
            replay_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xB5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xB5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: replay_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Replay & Collapse Taint".into(),
                },
            },
        )
        .await
        .unwrap();
    let foreign_real_note = NoteId::from_bytes([0xB5, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    fixture
        .canonical
        .create_note(
            SpaceContext::new(
                replay_owner.auth().clone(),
                oracle_space.history.clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: oracle_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xB5, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9,
                    ]),
                    hash: ContentDigest::from_bytes([0xB9; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: foreign_real_note.clone(),
                    parent: None,
                    slug: "foreign-replay-target".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Foreign Replay Target\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let replay_key = CommandKey::from_bytes([0xB5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    let committed_first = fixture
        .canonical
        .append_chat(
            replay_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: replay_key.clone(),
                    hash: ContentDigest::from_bytes([0xB6; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: replay_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("original committed entry".into()),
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
    let foreign_absent_note =
        NoteId::from_bytes([0xB5, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8]);
    for (label, target_note) in [
        ("existing", foreign_real_note.clone()),
        ("absent", foreign_absent_note.clone()),
    ] {
        let probe_auth = fresh_human(&fixture).await.auth().clone();
        let probe_err = fixture
            .canonical
            .append_chat(
                SpaceContext::new(probe_auth.clone(), personal.scope().clone(), budget()).unwrap(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: owner_id.clone(),
                        key: replay_key.clone(),
                        hash: ContentDigest::from_bytes([0xB7; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: replay_thread.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("mismatched body probing foreign note".into()),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        referenced_notes: vec![NoteRef {
                            space_id: oracle_space.history.space_id.clone(),
                            note_id: target_note,
                        }],
                        tainted: false,
                    },
                },
            )
            .await;
        assert!(
            matches!(
                probe_err,
                Err(PortError::Domain(DomainError::IdempotencyKeyReused))
            ),
            "pg={pg}: mismatched-hash chat replay ({label}) must fail IdempotencyKeyReused without probing foreign note, got {:?}",
            probe_err.err()
        );
        assert!(
            !probe_auth.taint().is_tainted(),
            "pg={pg}: mismatched-hash chat replay ({label}) must not probe or taint"
        );
    }

    // Collapsing `egress_delta` in `append_chat` with >64 foreign notes (including an absent
    // note) must commit cross-Space taint via `verify_witnesses_for_collapse_tx`.
    let collapse_run = AgentRunId::from_bytes([0xB8; 16]);
    let collapse_auth = fresh_human(&fixture)
        .await
        .auth()
        .for_agent_run(
            collapse_run.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            fresh_human(&fixture).await.auth().spaces().clone(),
        )
        .unwrap();
    let collapse_scope =
        SpaceContext::new(collapse_auth.clone(), personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            collapse_scope.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: replay_thread.clone(),
                run: collapse_run,
                expected_leaf: committed_first.seq,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    // Oversized `egress_delta` in `append_chat` (> MAX_DISCLOSED_NOTES) must fail closed
    // with `BudgetExceeded`.
    let mut collapsing_delta = BranchEgressScope::default();
    for i in 0u16..=(BranchEgressScope::MAX_DISCLOSED_NOTES as u16) {
        let bytes = i.to_be_bytes();
        collapsing_delta.disclosed_notes.insert(NoteRef {
            space_id: oracle_space.history.space_id.clone(),
            note_id: NoteId::from_bytes([
                0xB9, bytes[0], bytes[1], 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
            ]),
        });
    }
    let collapse_err = fixture
        .canonical
        .append_chat(
            collapse_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xB5, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xBA; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: replay_thread,
                    parent: committed_first.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: CommandKey::from_bytes([0xB8; 16]),
                    },
                    body: ChatInputBody::Text("collapsing delta probe".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(collapsing_delta),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            collapse_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: oversized egress_delta must fail closed with BudgetExceeded, got {collapse_err:?}"
    );

    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_two_phase_space_boundary_reads() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_two_phase_space_boundary_reads(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_two_phase_space_boundary_reads() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_two_phase_space_boundary_reads(true)).await;
}

async fn exercise_two_phase_space_boundary_reads(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "two_phase_boundary").await;
    let human = fresh_human(&fixture).await;
    let personal = fixture.personal_scope().await;
    let foreign = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xB1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xB1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Boundary Foreign Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = fresh_human(&fixture).await;
    let proj_harness = ProjectorHarness::open(&fixture, "proj_boundary").await;
    let root = proj_harness.root.clone();
    let projection = proj_harness.projector.engine();
    let event_bus = projection.event_bus();
    let search = SearchEngine::start(
        SearchConfig::new(root, VectorMode::Disabled),
        SearchDependencies::new(Arc::new(fixture.canonical.clone()), projection.clone()),
    );
    search.start_space(personal.scope().clone()).unwrap();
    search.start_space(foreign.history.clone()).unwrap();
    // Ensure ProjectionEngine has projected and bound live slots for both Spaces
    // before probing `EventBusPort::subscribe`.
    for scope in [personal.scope().clone(), foreign.history.clone()] {
        let ready = timeout(Duration::from_secs(10), async {
            loop {
                match projection
                    .note_reads()
                    .list_notes(
                        SpaceContext::new(human.auth().clone(), scope.clone(), budget()).unwrap(),
                        ReadRequest::Open {
                            query: notarium_core::ports::NoteQuery {
                                folder: None,
                                recursive: true,
                                classes: BTreeSet::from([DocClass::UserDoc]),
                                lifecycle: notarium_core::model::LifecycleMask::Active,
                                filter: make_unrestricted_filter(),
                                tag: None,
                                sort: notarium_core::query::SortSpec::default(),
                                limit: PageLimit::new(1).unwrap(),
                            },
                            causal: CausalBasis::Await(AwaitWatermarks::default()),
                        },
                    )
                    .await
                {
                    Ok(_) => break,
                    Err(_) => sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await;
        ready.expect("projection slot must become ready");
    }

    let make_run = |tag: u8| {
        human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xB2, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, tag]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap()
    };

    // Phase 0: wrong HistoryIncarnation MUST fail with ZERO taint.
    let mut bad_scope = foreign.history.clone();
    bad_scope.incarnation = HistoryIncarnation::from_bytes([0xEE; 16]);
    let inc_auth = make_run(1);
    let inc_err = fixture
        .canonical
        .get_note(
            SpaceContext::new(inc_auth.clone(), bad_scope.clone(), budget()).unwrap(),
            GetNote {
                note: NoteId::from_bytes([0xB3; 16]),
                revision: None,
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await;
    assert!(matches!(
        inc_err,
        Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
    ));
    assert!(
        !inc_auth.taint().is_tainted(),
        "pg={pg}: Phase-0 HistoryIncarnationMismatch must not taint"
    );

    let sub_inc_auth = make_run(2);
    let sub_inc_err = event_bus
        .subscribe(
            SpaceContext::new(sub_inc_auth.clone(), bad_scope.clone(), budget()).unwrap(),
            ChangeCursor {
                scope: bad_scope,
                after: SpaceSeq::ZERO,
            },
        )
        .await;
    assert!(
        matches!(
            sub_inc_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
        ),
        "pg={pg}: subscribe Phase-0 incarnation mismatch must return HistoryIncarnationMismatch, got {:?}",
        sub_inc_err.err()
    );
    assert!(
        !sub_inc_auth.taint().is_tainted(),
        "pg={pg}: subscribe Phase-0 incarnation mismatch must not taint"
    );

    // Phase 1 post-boundary: missing note, InvalidCutoff on read_changes & subscribe,
    // post-boundary CursorStale on list_child_folders, resolve_folder_alias miss,
    // hydrate_live_visible_chat_hits miss, and zero-hit search MUST all commit BranchTaint
    // on foreign Space (while get_job/list_jobs reject in Phase 0 for pinned AgentRun);
    // paired primary-Space controls MUST stay untainted.
    let missing_note = NoteId::from_bytes([0xB4; 16]);
    for (label, is_foreign, scope) in [
        ("primary", false, personal.scope().clone()),
        ("foreign", true, foreign.history.clone()),
    ] {
        let auth_get = make_run(if is_foreign { 10 } else { 20 });
        let get_err = fixture
            .canonical
            .get_note(
                SpaceContext::new(auth_get.clone(), scope.clone(), budget()).unwrap(),
                GetNote {
                    note: missing_note.clone(),
                    revision: None,
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await;
        assert!(matches!(
            get_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        assert_eq!(
            auth_get.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} get_note ResourceNotFound taint mismatch"
        );

        let auth_meta = make_run(if is_foreign { 11 } else { 21 });
        let meta_err = fixture
            .canonical
            .get_note_metadata(
                SpaceContext::new(auth_meta.clone(), scope.clone(), budget()).unwrap(),
                GetNote {
                    note: missing_note.clone(),
                    revision: None,
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await;
        assert!(matches!(
            meta_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        assert_eq!(
            auth_meta.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} get_note_metadata ResourceNotFound taint mismatch"
        );

        let auth_chg = make_run(if is_foreign { 12 } else { 22 });
        let chg_err = fixture
            .canonical
            .read_changes(
                SpaceContext::new(auth_chg.clone(), scope.clone(), budget()).unwrap(),
                ChangeRead::Log {
                    after: ChangeCursor {
                        scope: scope.clone(),
                        after: SpaceSeq::ZERO,
                    },
                    through: SpaceSeq::new(999_999).unwrap(),
                    limit: PageLimit::new(10).unwrap(),
                },
            )
            .await;
        assert!(matches!(
            chg_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidCutoff
        ));
        assert_eq!(
            auth_chg.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} read_changes InvalidCutoff taint mismatch"
        );

        let auth_sub = make_run(if is_foreign { 13 } else { 23 });
        let sub_err = event_bus
            .subscribe(
                SpaceContext::new(auth_sub.clone(), scope.clone(), budget()).unwrap(),
                ChangeCursor {
                    scope: scope.clone(),
                    after: SpaceSeq::new(999_999).unwrap(),
                },
            )
            .await;
        assert!(matches!(
            sub_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidCutoff
        ));
        assert_eq!(
            auth_sub.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} EventBusPort::subscribe InvalidCutoff taint mismatch"
        );

        // AgentRuns are not direct-human job actors: `get_job` and `list_jobs`
        // reject in Phase 0 (`ResourceNotFound`) with zero taint even on foreign Spaces.
        let auth_job = make_run(if is_foreign { 14 } else { 24 });
        let job_err = fixture
            .canonical
            .get_job(
                SpaceContext::new(auth_job.clone(), scope.clone(), budget()).unwrap(),
                JobId::from_bytes([0xB5; 16]),
            )
            .await;
        assert!(matches!(
            job_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        assert!(
            !auth_job.taint().is_tainted(),
            "pg={pg}: {label} AgentRun get_job rejected in Phase 0 must keep BranchTaint false"
        );

        let auth_jobs = make_run(if is_foreign { 15 } else { 25 });
        let jobs_err = fixture
            .canonical
            .list_jobs(
                SpaceContext::new(auth_jobs.clone(), scope.clone(), budget()).unwrap(),
                ReadRequest::Open {
                    query: JobQuery {
                        states: Vec::new(),
                        limit: PageLimit::new(10).unwrap(),
                    },
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await;
        assert!(matches!(
            jobs_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        assert!(
            !auth_jobs.taint().is_tainted(),
            "pg={pg}: {label} AgentRun list_jobs rejected in Phase 0 must keep BranchTaint false"
        );

        // `resolve_folder_path` returning `None` and `list_child_folders` returning
        // empty both cross Phase 1 on foreign Space and commit BranchTaint.
        let auth_folder = make_run(if is_foreign { 17 } else { 27 });
        let folder_miss = fixture
            .canonical
            .resolve_folder_path(
                SpaceContext::new(auth_folder.clone(), scope.clone(), budget()).unwrap(),
                None,
                "no-such-folder-name".into(),
            )
            .await
            .unwrap();
        assert!(folder_miss.is_none());
        assert_eq!(
            auth_folder.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} resolve_folder_path miss taint mismatch"
        );

        let auth_children = make_run(if is_foreign { 18 } else { 28 });
        let children = fixture
            .canonical
            .list_child_folders(
                SpaceContext::new(auth_children.clone(), scope.clone(), budget()).unwrap(),
                ChildFoldersRequest::Open {
                    at_seq: None,
                    folder: None,
                    content: ChildFolderContent::All,
                    limit: PageLimit::new(10).unwrap(),
                },
            )
            .await
            .unwrap();
        assert!(children.items.is_empty());
        assert_eq!(
            auth_children.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} list_child_folders empty taint mismatch"
        );

        let auth_children_stale = make_run(if is_foreign { 31 } else { 41 });
        let stale_children = fixture
            .canonical
            .list_child_folders(
                SpaceContext::new(auth_children_stale.clone(), scope.clone(), budget()).unwrap(),
                ChildFoldersRequest::Continue {
                    cursor: ChildFoldersCursor {
                        scope: scope.clone(),
                        folder: fixture
                            .canonical
                            .read_space(&scope.space_id)
                            .await
                            .unwrap()
                            .root_folder_id,
                        content: ChildFolderContent::All,
                        after: FolderId::from_bytes([0; 16]),
                        cut_seq: SpaceSeq::new(999_999).unwrap(),
                    },
                    limit: PageLimit::new(10).unwrap(),
                },
            )
            .await;
        assert!(
            matches!(
                stale_children,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale
            ),
            "pg={pg}: {label} future at_seq must return CursorStale, got {:?}",
            stale_children.err()
        );
        assert_eq!(
            auth_children_stale.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} post-boundary CursorStale on list_child_folders taint mismatch"
        );

        let auth_alias = make_run(if is_foreign { 32 } else { 42 });
        let alias_miss = fixture
            .canonical
            .resolve_folder_alias(
                SpaceContext::new(auth_alias.clone(), scope.clone(), budget()).unwrap(),
                None,
                "no-such-folder-alias",
            )
            .await
            .unwrap();
        assert!(alias_miss.is_none());
        assert_eq!(
            auth_alias.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} resolve_folder_alias miss taint mismatch"
        );

        let auth_chat_hits = make_run(if is_foreign { 33 } else { 43 });
        let (chat_hits, chat_trunc) = fixture
            .canonical
            .hydrate_live_visible_chat_hits(
                &SpaceContext::new(auth_chat_hits.clone(), scope.clone(), budget()).unwrap(),
                &[(
                    ChatThreadId::from_bytes([0xB9; 16]),
                    ThreadEntrySeq::new(1).unwrap(),
                )],
                PageLimit::new(5).unwrap(),
            )
            .await
            .unwrap();
        assert!(chat_hits.is_empty() && !chat_trunc);
        assert_eq!(
            auth_chat_hits.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} hydrate_live_visible_chat_hits empty taint mismatch"
        );

        let auth_search = make_run(if is_foreign { 16 } else { 26 });
        let search_res = search
            .search(
                SpaceContext::new(auth_search.clone(), scope, budget()).unwrap(),
                SearchQuery {
                    exclude_space_service: false,
                    text: "zzznonexistenttoken999".into(),
                    filter: make_unrestricted_filter(),
                    classes: BTreeSet::from([DocClass::UserDoc]),
                    top_k: PageLimit::new(5).unwrap(),
                    model: None,
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                    include_chats: false,
                    folder: None,
                },
            )
            .await
            .unwrap();
        assert!(search_res.hits.is_empty());
        assert_eq!(
            auth_search.taint().is_tainted(),
            is_foreign,
            "pg={pg}: {label} SearchEngine zero-hit taint mismatch"
        );
    }

    search.shutdown().await;
    proj_harness.shutdown().await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_egress_approved_abilities_isolation_and_batch_queries() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_egress_approved_abilities_isolation_and_batch_queries(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_egress_approved_abilities_isolation_and_batch_queries() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_egress_approved_abilities_isolation_and_batch_queries(true)).await;
}

async fn exercise_egress_approved_abilities_isolation_and_batch_queries(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "egress_abilities_iso").await;
    let human = fresh_human(&fixture).await;
    let owner_id = human.auth().principal().clone();
    let personal = fixture.personal_scope().await;
    let personal_rec = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap();

    // Use the bootstrapped Instance Space and create an Instance Skill ability note.
    let inst_space_id = human
        .auth()
        .instance_space()
        .expect("bootstrapped instance space")
        .clone();
    let instance_rec = fixture.canonical.read_space(&inst_space_id).await.unwrap();
    let inst_ctx =
        SpaceContext::new(human.auth().clone(), instance_rec.scope.clone(), budget()).unwrap();
    let inst_ab_folder = match fixture
        .canonical
        .resolve_folder_path(inst_ctx.clone(), None, ".abilities".into())
        .await
        .unwrap()
    {
        Some(existing) => existing.reference.folder_id,
        None => {
            let fid = FolderId::from_bytes([0xC1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
            fixture
                .canonical
                .create_folder(CreateFolderSpec {
                    scope: instance_rec.scope.clone(),
                    active_epoch: instance_rec.active_epoch,
                    folder_id: fid.clone(),
                    parent: Some(instance_rec.root_folder_id.clone()),
                    slug: ".abilities".into(),
                    display_name: ".abilities".into(),
                    is_project: false,
                    project_slug: None,
                    actor: owner_id.clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
            fid
        }
    };
    let inst_skill_note = NoteId::from_bytes([0xC1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    let inst_created = fixture
        .canonical
        .create_note(
            inst_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: instance_rec.scope.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xC1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                    hash: ContentDigest::from_bytes([0xC1; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: inst_skill_note.clone(),
                    parent: Some(inst_ab_folder),
                    slug: "inst-keeper-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: inst-keeper-skill\ndescription: Instance skill\n---\nInstructions.\n"
                        .into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let inst_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: inst_space_id.clone(),
                note_id: inst_skill_note.clone(),
            },
        },
        revision: inst_created.revision.clone(),
        scope: AbilityScope::Instance,
    };

    // Create a primary UserDoc note + 20 Space-level abilities in `personal`.
    let primary_doc = NoteId::from_bytes([0xC2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let personal_scope =
        SpaceContext::new(human.auth().clone(), personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xC2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xC2; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: primary_doc.clone(),
                    parent: Some(personal_rec.root_folder_id.clone()),
                    slug: "primary-udoc".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Primary Doc\n\nSafe content.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let personal_ab_dir = FolderId::from_bytes([0xC2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    let (_, abilities_revision, _) = fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal_scope.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: personal_ab_dir.clone(),
            parent: Some(personal_rec.root_folder_id.clone()),
            slug: ".abilities".into(),
            display_name: ".abilities".into(),
            is_project: false,
            project_slug: None,
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let mut batch_abilities = vec![inst_ref.clone()];
    let mut pinned_notes = BTreeSet::from([NoteRef {
        space_id: inst_space_id.clone(),
        note_id: inst_skill_note.clone(),
    }]);
    for i in 0u8..20 {
        let nid = NoteId::from_bytes([0xC3, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let created = fixture
            .canonical
            .create_note(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xC3, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xC3 + (i % 16); 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: nid.clone(),
                        parent: Some(personal_ab_dir.clone()),
                        slug: format!("batch-skill-{i:02}"),
                        class: DocClass::Skill,
                        carrier: format!(
                            "---\nkind: skill\nname: batch-skill-{i:02}\ndescription: Batch skill {i}\n---\nBody {i}.\n"
                        ),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap()
            .value;
        pinned_notes.insert(NoteRef {
            space_id: personal_scope.scope().space_id.clone(),
            note_id: nid.clone(),
        });
        batch_abilities.push(AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: personal_scope.scope().space_id.clone(),
                    note_id: nid,
                },
            },
            revision: created.revision,
            scope: AbilityScope::Space(personal_scope.scope().space_id.clone()),
        });
    }

    // Mint a ScheduledRun Keeper with Instance + Personal grants, then strip
    // `DocClass::Skill` from the disclosure auth (`ctx.auth()`), keeping unnarrowed
    // Keeper in `ApprovedAbilitiesPin.auth`.
    let keeper_run = AgentRunId::from_bytes([0xC4; 16]);
    let keeper_cred = AuthenticatedCredential::ScheduledRun {
        schedule: ScheduleId::from_bytes([0xC5; 16]),
        run: keeper_run.clone(),
        lease: LeaseEpoch::new(1).unwrap(),
    };
    let keeper_grant_id = GrantId::from_bytes([0xC6; 16]);
    let mut full_spaces = BTreeMap::new();
    full_spaces.insert(
        personal_scope.scope().space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
            write_classes: BTreeSet::from([DocClass::UserDoc]),
            project_root: None,
        },
    );
    full_spaces.insert(
        inst_space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: BTreeSet::from([DocClass::Skill]),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
    );
    let unnarrowed_keeper = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner_id.clone(),
            keeper_grant_id.clone(),
            full_spaces,
            false,
        )
        .with_credential(keeper_cred.clone())
        .with_instance_space(Some(inst_space_id.clone())),
    )
    .for_keeper(
        keeper_run.clone(),
        personal_scope.scope().space_id.clone(),
        None,
        pinned_notes,
    )
    .unwrap();
    // Strip `DocClass::Skill` (and Instance Space) from the disclosure auth
    // while keeping the exact same `keeper_run` / `ScheduledRun` / `grant` identity.
    let stripped_spaces = BTreeMap::from([(
        personal_scope.scope().space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: BTreeSet::from([DocClass::UserDoc]),
            write_classes: BTreeSet::from([DocClass::UserDoc]),
            project_root: None,
        },
    )]);
    let skill_stripped_keeper = EngineAuthContext::for_human(
        VerifiedHuman::attest(owner_id.clone(), keeper_grant_id, stripped_spaces, false)
            .with_credential(keeper_cred)
            .with_instance_space(Some(inst_space_id.clone())),
    )
    .for_keeper(
        keeper_run,
        personal_scope.scope().space_id.clone(),
        None,
        BTreeSet::new(),
    )
    .unwrap();

    // 1. Disclosing `primary_doc` while verifying 21 approved abilities (1 Instance + 20 Space)
    //    MUST succeed even though `skill_stripped_keeper` lacks `DocClass::Skill`!
    let doc_snap = fixture
        .canonical
        .get_note(
            personal_scope.clone(),
            GetNote {
                note: primary_doc,
                revision: None,
                causal: CausalBasis::Await(AwaitWatermarks::default()),
            },
        )
        .await
        .unwrap();
    let mut ok_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(skill_stripped_keeper.clone(), budget()),
            ProviderEgressRequest {
                origins: vec![doc_snap.document.origin()],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: batch_abilities.clone(),
                    auth: Some(unnarrowed_keeper.clone()),
                    shadow_check_mutes: None,
                }),
            },
            Cancellation::default(),
        )
        .await
        .expect("pg/sqlite: Instance + 20 Space approved_abilities must pass acquire_egress under Skill-stripped Keeper");
    assert!(
        ok_lease
            .verified_spaces()
            .iter()
            .any(|s| s.id == personal_scope.scope().space_id),
        "pg={pg}: verified_spaces must include primary personal Space"
    );
    assert!(
        !ok_lease
            .verified_spaces()
            .iter()
            .any(|s| s.id == inst_space_id),
        "pg={pg}: verified_spaces must strictly exclude ability-only Instance Space"
    );
    ok_lease.close().await.unwrap();

    // 2. Non-vacuous `DisclosureSpaces` vs `AbilitySpaces` isolation proof:
    //    Bind a `KeeperLog` thread on a Keeper that DOES hold `Viewer(Skill)` on
    //    `inst_space_id`. With `extra_spaces: {inst_space_id}` (positive control),
    //    `acquire_egress` MUST succeed; with `extra_spaces: empty` and
    //    `approved_abilities: [inst_ref]` (loading `inst_space_id` into `AbilitySpaces`
    //    only), `verify_chat_branch_egress_scopes_tx` MUST fail specifically with
    //    `ValidationReason::SourceMismatch`.
    let iso_thread = ChatThreadId::from_bytes([0xC7; 16]);
    let keeper_with_log = unnarrowed_keeper
        .clone()
        .with_verified_keeper_log(iso_thread.clone())
        .unwrap();
    let keeper_log_ctx = SpaceContext::new(
        keeper_with_log.clone(),
        personal_scope.scope().clone(),
        budget(),
    )
    .unwrap();
    fixture
        .canonical
        .create_chat(
            keeper_log_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xC7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xC7; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: iso_thread.clone(),
                    kind: ChatThreadKind::KeeperLog,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Isolation Keeper Log".into(),
                },
            },
        )
        .await
        .unwrap();
    let mut scope_with_inst = BranchEgressScope::default();
    scope_with_inst
        .folder_scopes
        .insert(notarium_core::ports::FolderEgressScope {
            space_id: inst_space_id.clone(),
            project: None,
        });
    let chat_entry = fixture
        .canonical
        .append_chat(
            keeper_log_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xC7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xC8; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: iso_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("keeper log touching instance".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(scope_with_inst),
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
    let chat_origin = fixture
        .canonical
        .read_chat_contents(
            keeper_log_ctx,
            notarium_core::ports::ChatContentRead {
                thread: iso_thread,
                leaf: chat_entry.seq,
                entries: vec![chat_entry.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();
    let mut positive_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(keeper_with_log.clone(), budget()),
            ProviderEgressRequest {
                origins: vec![chat_origin.clone()],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::from([inst_space_id.clone()]),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: vec![inst_ref.clone()],
                    auth: None,
                    shadow_check_mutes: None,
                }),
            },
            Cancellation::default(),
        )
        .await
        .expect("pg/sqlite: paired positive control with extra_spaces={inst} must succeed");
    positive_lease.close().await.unwrap();
    let overlap_err = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(keeper_with_log, budget()),
            ProviderEgressRequest {
                origins: vec![chat_origin],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: vec![inst_ref.clone()],
                    auth: None,
                    shadow_check_mutes: None,
                }),
            },
            Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            overlap_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::SourceMismatch
        ),
        "pg={pg}: AbilitySpaces must never satisfy DisclosureSpaces for chat BranchEgressScope (expected SourceMismatch), got {:?}",
        overlap_err.err()
    );

    // 2b. Atomic schedule-shadowing check inside `acquire_egress` (`shadow_check_mutes: Some`):
    //     a Space Role slug-linking `[[inst-keeper-skill]]` passes when unshadowed and fails
    //     closed with `AccessDenied` once a shadowing Space skill `inst-keeper-skill` is created.
    let role_note = NoteId::from_bytes([0xC2, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    let role_created = fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xC2, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9,
                    ]),
                    hash: ContentDigest::from_bytes([0xCA; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: role_note.clone(),
                    parent: Some(personal_ab_dir.clone()),
                    slug: "shadow-check-role".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: role\nname: shadow-check-role\ndescription: Role with slug link\nskills:\n  - inst-keeper-skill\n---\nRole body.\n"
                        .into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let role_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: personal_scope.scope().space_id.clone(),
                note_id: role_note.clone(),
            },
        },
        revision: role_created.revision,
        scope: AbilityScope::Space(personal_scope.scope().space_id.clone()),
    };
    let shadow_keeper = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner_id.clone(),
            GrantId::from_bytes([0xCB; 16]),
            unnarrowed_keeper.spaces().clone(),
            false,
        )
        .with_credential(AuthenticatedCredential::ScheduledRun {
            schedule: ScheduleId::from_bytes([0xCC; 16]),
            run: AgentRunId::from_bytes([0xCD; 16]),
            lease: LeaseEpoch::new(1).unwrap(),
        })
        .with_instance_space(Some(inst_space_id.clone())),
    )
    .for_keeper(
        AgentRunId::from_bytes([0xCD; 16]),
        personal_scope.scope().space_id.clone(),
        None,
        BTreeSet::from([
            NoteRef {
                space_id: personal_scope.scope().space_id.clone(),
                note_id: role_note,
            },
            NoteRef {
                space_id: inst_space_id.clone(),
                note_id: inst_skill_note,
            },
        ]),
    )
    .unwrap();
    let mut unshadowed_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(shadow_keeper.clone(), budget()),
            ProviderEgressRequest {
                origins: vec![doc_snap.document.origin()],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: vec![role_ref.clone(), inst_ref.clone()],
                    auth: None,
                    shadow_check_mutes: Some(BTreeSet::new()),
                }),
            },
            Cancellation::default(),
        )
        .await
        .expect("pg/sqlite: unshadowed role+instance skill must pass atomic shadow check");
    unshadowed_lease.close().await.unwrap();
    // Create a higher-precedence Space skill shadowing `inst-keeper-skill`.
    let shadow_note = NoteId::from_bytes([0xC2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10]);
    fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xC2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10,
                    ]),
                    hash: ContentDigest::from_bytes([0xCE; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: shadow_note,
                    parent: Some(personal_ab_dir.clone()),
                    slug: "inst-keeper-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: inst-keeper-skill\ndescription: Shadowing Space skill\n---\nShadowed.\n"
                        .into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let shadowed_err = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(shadow_keeper, budget()),
            ProviderEgressRequest {
                origins: vec![doc_snap.document.origin()],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: vec![role_ref, inst_ref.clone()],
                    auth: None,
                    shadow_check_mutes: Some(BTreeSet::new()),
                }),
            },
            Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            shadowed_err,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "pg={pg}: higher-precedence shadowing Space skill must fail closed in acquire_egress, got {:?}",
        shadowed_err.err()
    );

    // 2c. Optional shadow-check-only Instance Space: a primary-Space-only Keeper
    //     with `shadow_check_mutes: Some(...)` MUST still pass `acquire_egress` even
    //     when the Instance Space is archived/inactive.
    let primary_only_abilities: Vec<AbilityRef> = batch_abilities
        .iter()
        .filter(|item| match &item.identity {
            AbilityIdentity::Note { note } => note.space_id == personal_scope.scope().space_id,
            AbilityIdentity::System { .. } => false,
        })
        .cloned()
        .collect();
    fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE spaces SET lifecycle_state='archived' WHERE space_id='{}'",
            inst_space_id.as_str()
        ))
        .await
        .expect("archive instance space");
    let mut optional_inst_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(skill_stripped_keeper.clone(), budget()),
            ProviderEgressRequest {
                origins: vec![doc_snap.document.origin()],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: primary_only_abilities,
                    auth: Some(unnarrowed_keeper.clone()),
                    shadow_check_mutes: Some(BTreeSet::new()),
                }),
            },
            Cancellation::default(),
        )
        .await
        .expect("pg/sqlite: primary-Space-only Keeper with shadow_check_mutes must succeed when Instance Space is archived");
    optional_inst_lease.close().await.unwrap();
    fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE spaces SET lifecycle_state='active' WHERE space_id='{}'",
            inst_space_id.as_str()
        ))
        .await
        .expect("restore instance space active");

    // 3. Non-Keeper principal passing `approved_abilities: Some(...)` must fail closed.
    let human_ab_err = fixture
        .canonical
        .acquire_egress(
            human,
            ProviderEgressRequest {
                origins: Vec::new(),
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: vec![inst_ref],
                    auth: None,
                    shadow_check_mutes: None,
                }),
            },
            Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            human_ab_err,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "pg={pg}: non-Keeper principal with approved_abilities must fail AccessDenied, got {:?}",
        human_ab_err.err()
    );

    // 4. Trashing the Space catalog invalidates the entire batch even
    // though all 20 notes keep their original revisions.
    fixture
        .canonical
        .set_folder_lifecycle(
            personal_scope.scope(),
            personal_rec.active_epoch,
            &personal_ab_dir,
            &abilities_revision,
            notarium_core::model::Lifecycle::Trashed,
            &owner_id,
            None,
        )
        .await
        .unwrap();
    let trashed_batch_err = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(skill_stripped_keeper, budget()),
            ProviderEgressRequest {
                origins: vec![doc_snap.document.origin()],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(ApprovedAbilitiesPin {
                    abilities: batch_abilities,
                    auth: Some(unnarrowed_keeper),
                    shadow_check_mutes: None,
                }),
            },
            Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            trashed_batch_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: trashing .abilities must fail closed in batch acquire_egress, got {:?}",
        trashed_batch_err.err()
    );

    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_abandoned_claim_repeated_recovery() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_abandoned_claim_repeated_recovery(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_abandoned_claim_repeated_recovery() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_abandoned_claim_repeated_recovery(true)).await;
}

async fn exercise_abandoned_claim_repeated_recovery(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "abandoned_repeat").await;
    let owner = fresh_human(&fixture).await;
    let actor = owner.auth().principal().clone();
    let personal = fixture.personal_scope().await;

    // 6 consecutive abandoned runs on the SAME thread (exceeding the old cap of 5)
    // must all recover cleanly via `reclaim_local_abandoned_run` with zero wedge.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &owner, &listener, 0xD1, true).await;
    approve_disclosure(
        &fixture,
        &owner,
        &local,
        1,
        ProviderAttachmentTarget::Space(personal.scope().space_id.clone()),
        BTreeSet::from([DocClass::UserDoc]),
    )
    .await;
    approve_disclosure(
        &fixture,
        &owner,
        &local,
        2,
        ProviderAttachmentTarget::Personal {
            owner: actor.clone(),
            space: personal.scope().space_id.clone(),
        },
        BTreeSet::from([DocClass::UserDoc]),
    )
    .await;
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let thread = ChatThreadId::from_bytes([0xD3; 16]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xD3; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Repeated Abandonment Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let options = ChatRunOptions {
        provider: Some(local.resource.id.clone()),
        model: Some(local.model.clone()),
        role: None,
        limits: Default::default(),
    };
    let internal_err = || {
        PortError::Internal(
            OperationalFailure::new(
                ContentDigest::from_bytes([0xD4; 32]),
                CommitEffect::NotCommitted,
                RetryAdvice::Never,
                false,
            )
            .unwrap(),
        )
    };
    let mut leaf = ThreadEntrySeq::ZERO;
    for round in 1u8..=6 {
        let submitted = supervisor
            .enqueue_input(
                owner.clone(),
                SubmitUserChatInput {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, round, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xD5 + round; 32]),
                    },
                    id: PendingInputId::from_bytes([
                        0xD5, round, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    thread: thread.clone(),
                    expected_leaf: leaf,
                    body: format!("round {round} prompt"),
                    mentions_agent: false,
                },
                options.clone(),
            )
            .await
            .unwrap_or_else(|e| {
                panic!("round {round}: enqueue_input must reclaim abandoned claim without wedging: {e:?}")
            });
        let SubmitUserChatOutcome::Appended(entry) = submitted.outcome else {
            panic!("round {round}: expected Appended after reclaiming abandoned claim");
        };
        let (mut wire, _) = timeout(Duration::from_secs(10), read_request(&listener))
            .await
            .unwrap();
        // Queue one pending input and fail `list_pending_chat_inputs` so the run
        // exits leaving `active_run_id` stranded canonically.
        let queued = supervisor
            .enqueue_input(
                owner.clone(),
                SubmitUserChatInput {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, round, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                        hash: ContentDigest::from_bytes([0xE0 + round; 32]),
                    },
                    id: PendingInputId::from_bytes([
                        0xD5, round, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    thread: thread.clone(),
                    expected_leaf: entry.value.seq,
                    body: format!("round {round} stranded pending"),
                    mentions_agent: false,
                },
                options.clone(),
            )
            .await
            .unwrap();
        assert!(matches!(queued.outcome, SubmitUserChatOutcome::Queued(_)));
        {
            let mut faults = fixture.projections.list_pending_faults.lock().unwrap();
            for _ in 0..14 {
                faults.push_back(Some(internal_err()));
            }
        }
        send_ollama(
            &mut wire,
            json!({"role":"assistant","content":format!("Reply {round}")}),
            "stop",
        )
        .await;
        drop(wire);
        timeout(Duration::from_secs(15), async {
            while supervisor.active_task_count() > 0 {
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
        let after = fixture
            .canonical
            .read_chat(
                personal.clone(),
                ChatRead {
                    thread: thread.clone(),
                    leaf: entry.value.seq,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(50).unwrap(),
                },
            )
            .await
            .unwrap();
        assert!(
            after.thread.active_run.is_some(),
            "round {round}: setup must leave active_run stranded"
        );
        leaf = after.thread.head;
    }

    // 7th launch via `start()` must ALSO reclaim cleanly and complete without fault!
    let final_run = supervisor
        .start(
            owner.clone(),
            StartChatRun {
                scope: personal.scope().clone(),
                thread: thread.clone(),
                expected_leaf: leaf,
                options: options.clone(),
            },
        )
        .await
        .expect("7th launch after 6 consecutive abandonments must reclaim cleanly");
    assert!(final_run.as_str().starts_with("run_"));
    let (mut wire_final, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    send_ollama(
        &mut wire_final,
        json!({"role":"assistant","content":"Final clean reply."}),
        "stop",
    )
    .await;
    drop(wire_final);
    timeout(Duration::from_secs(15), async {
        while supervisor.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let final_branch = fixture
        .canonical
        .read_chat(
            personal.clone(),
            ChatRead {
                thread,
                leaf,
                before: None,
                after: None,
                max_entries: PageLimit::new(50).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(
        final_branch.thread.active_run.is_none(),
        "pg={pg}: final clean run must clear active_run_id after 6 consecutive abandoned recoveries"
    );
    assert_eq!(
        fixture.revocations.pending_credential_count(),
        0,
        "pg={pg}: reclaim_local_abandoned_run must retire all cancelled PendingCredentials from RevocationHub"
    );

    // Uncertain non-committed `claim_active_run` handoff (`DrainingWithPredecessor` ->
    // `Changed` handback via `swap_active_run`): when predecessor drains a queued
    // follow-up input, the candidate's `claim_active_run` returns `CommitEffect::Unknown`
    // without committing and its first `finish_run_if_queue_empty` fails, forcing
    // `LaunchOutcome::DrainingWithPredecessor`. The detached DrainOnly worker then
    // observes `Changed` (predecessor still owns `active_run_id`), hands back via
    // `swap_active_run`, and the predecessor drains cleanly to idle.
    let hb_thread = ChatThreadId::from_bytes([0xD5; 16]);
    fixture
        .canonical
        .create_chat(
            SpaceContext::new(owner.auth().clone(), personal.scope().clone(), budget()).unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xD5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: hb_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Uncertain Handback Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let hb_first = supervisor
        .enqueue_input(
            owner.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xD6; 32]),
                },
                id: PendingInputId::from_bytes([0xD5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                thread: hb_thread.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                body: "first turn for uncertain handback".into(),
                mentions_agent: true,
            },
            options.clone(),
        )
        .await
        .unwrap();
    let SubmitUserChatOutcome::Appended(hb_first_entry) = hb_first.outcome else {
        panic!("expected initial entry appended");
    };
    let predecessor_run = hb_first
        .run
        .as_ref()
        .expect("expected initial run for uncertain handback")
        .clone();
    let (mut hb_wire, _) = timeout(Duration::from_secs(10), read_request(&listener))
        .await
        .unwrap();
    let hb_queued = supervisor
        .enqueue_input(
            owner.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xD7; 32]),
                },
                id: PendingInputId::from_bytes([0xD5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                thread: hb_thread.clone(),
                expected_leaf: hb_first_entry.value.seq,
                body: "queued follow-up triggering uncertain claim".into(),
                mentions_agent: true,
            },
            options,
        )
        .await
        .unwrap();
    assert!(matches!(
        hb_queued.outcome,
        SubmitUserChatOutcome::Queued(_)
    ));
    fixture
        .projections
        .observed_finish_outcomes
        .lock()
        .unwrap()
        .clear();
    // Arm 2 non-committed `Unknown` claim failures (initial `claim_active_run` + `retry_claim`)
    // and expire the candidate's `InlineLaunch` `finish_run_if_queue_empty` deadline so
    // `launch_locked` MUST return `LaunchOutcome::DrainingWithPredecessor`, spawning a
    // `DrainOnly` worker that observes `Changed`, calls `swap_active_run`, and drains `predecessor_run`.
    *fixture
        .projections
        .fail_claim_unknown_without_commit
        .lock()
        .unwrap() = 2;
    *fixture
        .projections
        .fail_finish_other_run_sleep_deadline
        .lock()
        .unwrap() = Some(predecessor_run.clone());
    send_ollama(
        &mut hb_wire,
        json!({"role":"assistant","content":"First turn complete."}),
        "stop",
    )
    .await;
    drop(hb_wire);
    timeout(Duration::from_secs(15), async {
        while supervisor.active_task_count() > 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        *fixture
            .projections
            .fail_claim_unknown_without_commit
            .lock()
            .unwrap(),
        0,
        "pg={pg}: both claim_active_run and retry_claim faults must be consumed"
    );
    assert!(
        fixture
            .projections
            .fail_finish_other_run_sleep_deadline
            .lock()
            .unwrap()
            .is_none(),
        "pg={pg}: candidate InlineLaunch finish_run_if_queue_empty deadline fault must be consumed"
    );
    let observed = fixture
        .projections
        .observed_finish_outcomes
        .lock()
        .unwrap()
        .clone();
    let changed_pos = observed
        .iter()
        .position(|(run_id, outcome)| {
            *run_id != predecessor_run && *outcome == FinishChatRunOutcome::Changed
        })
        .unwrap_or_else(|| {
            panic!("pg={pg}: DrainOnly candidate must observe Changed before handback; observed={observed:?}")
        });
    let cleared_pos = observed
        .iter()
        .skip(changed_pos + 1)
        .position(|(run_id, outcome)| {
            *run_id == predecessor_run && *outcome == FinishChatRunOutcome::Cleared
        });
    assert!(
        cleared_pos.is_some(),
        "pg={pg}: swap_active_run must hand back to predecessor_run and drain it to Cleared; observed={observed:?}"
    );
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "pg={pg}: DrainOnly candidate must NOT dial the LLM provider"
    );
    let hb_head = fixture
        .canonical
        .read_chat(
            SpaceContext::new(owner.auth().clone(), personal.scope().clone(), budget()).unwrap(),
            ChatRead {
                thread: hb_thread.clone(),
                leaf: ThreadEntrySeq::ZERO,
                before: None,
                after: None,
                max_entries: PageLimit::new(50).unwrap(),
            },
        )
        .await
        .unwrap();
    let hb_final = fixture
        .canonical
        .read_chat(
            SpaceContext::new(owner.auth().clone(), personal.scope().clone(), budget()).unwrap(),
            ChatRead {
                thread: hb_thread,
                leaf: hb_head.thread.head,
                before: None,
                after: None,
                max_entries: PageLimit::new(50).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        hb_final
            .entries
            .iter()
            .filter(|e| e.kind == ChatEntryKind::Model)
            .count(),
        1,
        "pg={pg}: only the first turn may produce a Model entry"
    );
    assert!(
        hb_final.thread.active_run.is_none(),
        "pg={pg}: DrainingWithPredecessor -> Changed handback must settle cleanly with active_run=None"
    );
    assert_eq!(
        fixture.revocations.pending_credential_count(),
        0,
        "pg={pg}: uncertain handback must retire all PendingCredentials"
    );

    supervisor.shutdown();
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_authored_link_single_note_self_claim_and_in_app_error_collapse() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_authored_link_and_in_app_error_collapse(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_authored_link_single_note_self_claim_and_in_app_error_collapse() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_authored_link_and_in_app_error_collapse(true)).await;
}

async fn exercise_authored_link_and_in_app_error_collapse(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "authored_link_collapse").await;
    let human = fresh_human(&fixture).await;
    let actor = human.auth().principal().clone();
    let personal = fixture.personal_scope().await;
    let personal_rec = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap();

    // Set up loopback provider consented ONLY for `DocClass::UserDoc` (NOT AgentMemory, NOT Skill).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &human, &listener, 0xE0, true).await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        1,
        ProviderAttachmentTarget::Space(personal.scope().space_id.clone()),
        BTreeSet::from([DocClass::UserDoc]),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        2,
        ProviderAttachmentTarget::Personal {
            owner: actor.clone(),
            space: personal.scope().space_id.clone(),
        },
        BTreeSet::from([DocClass::UserDoc]),
    )
    .await;

    let proj_id = FolderId::from_bytes([0xE1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: proj_id.clone(),
            parent: Some(personal_rec.root_folder_id.clone()),
            slug: "alpha-proj".into(),
            display_name: "Alpha Project".into(),
            is_project: true,
            project_slug: Some("alpha-proj".into()),
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let personal_space_slug = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.history.space_id == personal.scope().space_id)
        .unwrap()
        .slug;
    let proj_handle = format!("{personal_space_slug}/alpha-proj");

    // Source note (UserDoc) with frontmatter `slug` and `aliases`, plus a prior title alias.
    let src_id = NoteId::from_bytes([0xE1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xE1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                    hash: ContentDigest::from_bytes([0xE1; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: src_id.clone(),
                    parent: Some(proj_id.clone()),
                    slug: "source-leaf".into(),
                    class: DocClass::UserDoc,
                    carrier: "---\nslug: my-fm-self-slug\naliases:\n  - FM Self Alias\n---\n# Initial Source Title\n\nBody.\n"
                        .into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    // Rename source note once so "Initial Source Title" / "source-leaf" becomes a `note_aliases` entry.
    fixture
        .canonical
        .rename_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xE2; 32]),
                },
                preconditions: Preconditions::default(),
                input: RenameNote {
                    note: src_id.clone(),
                    slug: "renamed-source-leaf".into(),
                    title: Some("Renamed Source Title".into()),
                    plan: None,
                },
            },
        )
        .await
        .unwrap();

    // Hidden sibling note (unconsented AgentMemory) with title "Hidden Secret Target".
    let hidden_id = NoteId::from_bytes([0xE1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4]);
    fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4,
                    ]),
                    hash: ContentDigest::from_bytes([0xE3; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: hidden_id.clone(),
                    parent: Some(proj_id.clone()),
                    slug: "hidden-secret-target".into(),
                    class: DocClass::AgentMemory,
                    carrier: "# Hidden Secret Target\n\nSecret memory.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    let run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE2; 16]),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let in_app_ctx = |tag: u8| McpInvocationContext {
        account: AccountContext::new(run_auth.clone(), budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project: None,
        },
        request_key: CommandKey::from_bytes([0xE3, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    };

    // 1. Linking `src_id` with `toTitle: "Hidden Secret Target"` MUST succeed with
    //    ZERO egress witness for `hidden_id` (no cross-note oracle or witness pollution).
    let link_other = local
        .registry
        .call_tool(
            in_app_ctx(1),
            "link",
            json!({
                "from": src_id,
                "relation": "references",
                "toTitle": "Hidden Secret Target",
            }),
        )
        .await
        .expect(
            "pg/sqlite: authored toTitle matching another note must succeed without inspecting it",
        );
    assert_eq!(link_other.structured_content["ok"], json!(true));
    assert!(
        !link_other
            .egress
            .disclosed_notes
            .iter()
            .any(|note| note.note_id == hidden_id),
        "pg={pg}: authored toTitle must never record another note in disclosed_notes"
    );

    // 2. All 6 self-claim forms on `src_id` (including `note_aliases.old_title_norm`)
    //    MUST fail `InvalidQuery` via both MCP and direct atomic canonical `link` / `link_many`.
    for (idx, self_name) in [
        "renamed-source-leaf",
        "Renamed Source Title",
        "my-fm-self-slug",
        "FM Self Alias",
        "source-leaf",
        "Initial Source Title",
    ]
    .into_iter()
    .enumerate()
    {
        let mcp_err = local
            .registry
            .call_tool(
                in_app_ctx(10 + idx as u8),
                "link",
                json!({
                    "from": src_id,
                    "relation": "references",
                    "toTitle": self_name,
                }),
            )
            .await;
        assert!(
            matches!(
                mcp_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidQuery
            ),
            "pg={pg}: MCP link(toTitle={self_name:?}) must fail InvalidQuery, got {:?}",
            mcp_err.err()
        );

        let canon_err = fixture
            .canonical
            .link(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xE4, idx as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xE4 + idx as u8; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: Link {
                        source: src_id.clone(),
                        target: LinkTarget::AuthoredName(self_name.to_owned()),
                        relation: "references".into(),
                        target_title: None,
                    },
                },
            )
            .await;
        assert!(
            matches!(
                canon_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidQuery
            ),
            "pg={pg}: direct canonical link(AuthoredName({self_name:?})) must fail InvalidQuery atomically, got {:?}",
            canon_err.err()
        );
    }

    // Direct canonical `link_many` atomic rejection + idempotent replay after later rename.
    let replay_key = CommandKey::from_bytes([0xE5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let replay_hash = ContentDigest::from_bytes([0xE5; 32]);
    let first_commit = fixture
        .canonical
        .link_many(
            personal.clone(),
            LinkBatch {
                items: vec![
                    Mutation {
                        identity: CommandIdentity {
                            scope: personal.scope().clone(),
                            actor: actor.clone(),
                            key: CommandKey::from_bytes([
                                0xE5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                            ]),
                            hash: ContentDigest::from_bytes([0xE6; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: Link {
                            source: src_id.clone(),
                            target: LinkTarget::AuthoredName("my-fm-self-slug".into()),
                            relation: "references".into(),
                            target_title: None,
                        },
                    },
                    Mutation {
                        identity: CommandIdentity {
                            scope: personal.scope().clone(),
                            actor: actor.clone(),
                            key: replay_key.clone(),
                            hash: replay_hash,
                        },
                        preconditions: Preconditions::default(),
                        input: Link {
                            source: src_id.clone(),
                            target: LinkTarget::AuthoredName("Future Self Title".into()),
                            relation: "references".into(),
                            target_title: None,
                        },
                    },
                ],
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        first_commit.items[0],
        Err(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::InvalidQuery
    ));
    let committed_future = first_commit.items[1]
        .as_ref()
        .expect("non-self authored link in link_many must commit")
        .receipt
        .clone();
    // Rename `src_id` to claim "Future Self Title", then replay the exact CommandKey:
    // idempotency replay MUST return the original receipt!
    fixture
        .canonical
        .rename_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xE5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xE7; 32]),
                },
                preconditions: Preconditions::default(),
                input: RenameNote {
                    note: src_id.clone(),
                    slug: "future-self-title".into(),
                    title: Some("Future Self Title".into()),
                    plan: None,
                },
            },
        )
        .await
        .unwrap();
    let replayed = fixture
        .canonical
        .link(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: replay_key,
                    hash: replay_hash,
                },
                preconditions: Preconditions::default(),
                input: Link {
                    source: src_id.clone(),
                    target: LinkTarget::AuthoredName("Future Self Title".into()),
                    relation: "references".into(),
                    target_title: None,
                },
            },
        )
        .await
        .expect(
            "pg/sqlite: idempotent replay after later self-rename must return original receipt",
        );
    assert_eq!(replayed.receipt, committed_future);

    // 3. Direct `InAppProvider` tools:
    //    (a) unconsented secondary Space (`narrow_auth_for_provider` strips the
    //        unconsented Space, hiding every target across `get_note`, `link`,
    //        `edit_note`, `move_note`, `remember_about_project` as `ResourceNotFound`);
    //    (b) unconsented `AgentMemory` class (`narrow_auth_for_provider` strips
    //        `AgentMemory`, hiding `hidden_id` across reads and mutators as `ResourceNotFound`);
    //    (b2) real post-narrowing `ToolCallContext::collapse_hidden`: on a consented
    //        secondary Space (`consented_shared`) with `UserDoc` disclosure, a paired
    //        positive control `get_note` succeeds (proving `narrow_auth_for_provider`
    //        kept the Space and `UserDoc`), then a second `get_note` pauses inside
    //        `begin_agent_call` (via `PauseBeginTelemetry`) AFTER narrowing and BEFORE
    //        `selection_cache` is populated while `consented_shared`'s attachment is
    //        revoked, verifying raw `select_provider` returns `Provider(Unavailable)`
    //        and `corpus::admit_provider_note_read` -> `ToolCallContext::collapse_hidden`
    //        collapses it to `ResourceNotFound`;
    //    (c) project-scoped `InAppProvider` AND Shared-Space-anchored `Personal`
    //        `InAppProvider` calling `remember_about_user` MUST both return
    //        `ResourceNotFound` (not `SpaceReadOnly`) with zero taint;
    //    (d) `InAppProvider` `Personal` `AgentRun` bound to its own `chat_episode`
    //        passing a foreign `session` (`EpisodeId`) with a foreign Space `project_hint`
    //        MUST fail `ResourceNotFound` with zero taint;
    //    (e) `InAppProvider` colliding abilities in a consented foreign Space MUST fail
    //        `ValidationReason::InvalidState` with witnessed `egress.notes` and committed
    //        foreign taint;
    //    (f) paired positive controls: `get_ability("system:research")` without `Skill`
    //        consent and `ExternalMcp search(class=encrypted-note)` preserve
    //        `ClassEgressForbidden`.
    let unconsented_space = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xE9).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xE9; 16]),
                    kind: SpaceKind::Shared,
                    name: "Unconsented Secondary".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = fresh_human(&fixture).await;
    let unconsented_rec = fixture
        .canonical
        .read_space(&unconsented_space.history.space_id)
        .await
        .unwrap();
    let unconsented_proj =
        FolderId::from_bytes([0xE9, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: unconsented_space.history.clone(),
            active_epoch: unconsented_rec.active_epoch,
            folder_id: unconsented_proj.clone(),
            parent: Some(unconsented_rec.root_folder_id.clone()),
            slug: "hidden-proj".into(),
            display_name: "Hidden Project".into(),
            is_project: true,
            project_slug: Some("hidden-proj".into()),
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let unconsented_note = NoteId::from_bytes([0xE9, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    let unconsented_scope = SpaceContext::new(
        human.auth().clone(),
        unconsented_space.history.clone(),
        budget(),
    )
    .unwrap();
    fixture
        .canonical
        .create_note(
            unconsented_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: unconsented_space.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xE9, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xE9; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: unconsented_note.clone(),
                    parent: Some(unconsented_proj),
                    slug: "unconsented-note".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Unconsented Note\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let unconsented_proj_handle = format!("{}/hidden-proj", unconsented_space.slug);
    let multi_space_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE9; 16]),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let unconsented_ctx = |tag: u8| McpInvocationContext {
        account: AccountContext::new(multi_space_run_auth.clone(), budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project: None,
        },
        request_key: CommandKey::from_bytes([0xE9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    };
    for (idx, (tool, args)) in [
        ("get_note", json!({ "ref": unconsented_note })),
        (
            "link",
            json!({ "from": unconsented_note, "relation": "references", "toTitle": "Other" }),
        ),
        (
            "link",
            json!({ "from": src_id, "relation": "references", "to": unconsented_note }),
        ),
        (
            "edit_note",
            json!({ "ref": unconsented_note, "operation": "replace", "content": "# Y\n" }),
        ),
        (
            "move_note",
            json!({ "ref": unconsented_note, "toFolder": "hidden-proj" }),
        ),
        (
            "remember_about_project",
            json!({
                "project": unconsented_proj_handle,
                "observation": "unconsented obs",
                "versionToken": RevisionId::from_bytes([0xED; 16]),
            }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let err = local
            .registry
            .call_tool(unconsented_ctx(1 + idx as u8), tool, args)
            .await;
        assert!(
            matches!(err, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "pg={pg}: unconsented secondary-space InAppProvider {tool} must collapse via ToolCallContext::collapse_hidden to ResourceNotFound, got {:?}",
            err.err()
        );
    }

    for (idx, (tool, args)) in [
        ("get_note", json!({ "ref": hidden_id })),
        (
            "link",
            json!({ "from": hidden_id, "relation": "references", "toTitle": "Other" }),
        ),
        (
            "link",
            json!({ "from": src_id, "relation": "references", "to": hidden_id }),
        ),
        (
            "edit_note",
            json!({ "ref": hidden_id, "operation": "replace", "content": "# X\n" }),
        ),
        (
            "move_note",
            json!({ "ref": hidden_id, "toFolder": "alpha-proj" }),
        ),
        (
            "remember_about_project",
            json!({
                "project": proj_handle,
                "observation": "test obs",
                "versionToken": RevisionId::from_bytes([0xEE; 16]),
            }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let err = local
            .registry
            .call_tool(in_app_ctx(30 + idx as u8), tool, args)
            .await;
        assert!(
            matches!(err, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "pg={pg}: InAppProvider {tool} on unconsented AgentMemory must collapse to ResourceNotFound, got {:?}",
            err.err()
        );
    }

    // Shared-Space-anchored Personal `InAppProvider` calling `remember_about_user`
    // must fail `ResourceNotFound` with zero taint BEFORE `inspect_memory_target`.
    let consented_shared = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xEC).await,
                input: CreateSpace {
                    // Sort after the primary disclosure for deterministic error settlement.
                    id: SpaceId::from_bytes([0xFF; 16]),
                    kind: SpaceKind::Shared,
                    name: "Consented Shared Target".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = fresh_human(&fixture).await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0xC1,
        ProviderAttachmentTarget::Space(consented_shared.history.space_id.clone()),
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0xC6,
        ProviderAttachmentTarget::Personal {
            owner: actor.clone(),
            space: consented_shared.history.space_id.clone(),
        },
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    )
    .await;
    let shared_rec = fixture
        .canonical
        .read_space(&consented_shared.history.space_id)
        .await
        .unwrap();
    let shared_user_note = NoteId::from_bytes([0xEC, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    let shared_scope_ctx = SpaceContext::new(
        human.auth().clone(),
        consented_shared.history.clone(),
        budget(),
    )
    .unwrap();
    fixture
        .canonical
        .create_note(
            shared_scope_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: consented_shared.history.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xEC, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9,
                    ]),
                    hash: ContentDigest::from_bytes([0xEB; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: shared_user_note.clone(),
                    parent: None,
                    slug: "post-narrowing-collapse-target".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Collapse Target\n\nLive body.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    // Paired positive control: `InAppProvider` reads `shared_user_note` while `UserDoc`
    // disclosure is active, proving `narrow_auth_for_provider` keeps `consented_shared` + `UserDoc`.
    let post_narrow_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xEB; 16]),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let pos_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(post_narrow_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xEB, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_note",
            json!({ "ref": shared_user_note }),
        )
        .await;
    assert!(
        pos_res.is_ok(),
        "pg={pg}: paired positive control get_note on consented_shared must succeed before revocation, got {:?}",
        pos_res.err()
    );
    let shared_anchor_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xEC; 16]),
            consented_shared.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let shared_user_mem_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(shared_anchor_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xEC; 16]),
            },
            "remember_about_user",
            json!({ "observation": "shared-anchor user memory probe" }),
        )
        .await;
    assert!(
        matches!(
            shared_user_mem_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: Shared-Space-anchored Personal InAppProvider remember_about_user must fail ResourceNotFound (not SpaceReadOnly), got {:?}",
        shared_user_mem_err.err()
    );
    assert!(
        !shared_anchor_auth.taint().is_tainted(),
        "pg={pg}: Shared-Space-anchored remember_about_user rejection must leave zero taint"
    );

    // Foreign-session episode probe from `InAppProvider` `Personal` `AgentRun`:
    // bind an episode to a project in `consented_shared` and a separate own `chat_episode`;
    // calling `list_abilities` with the foreign `session` must fail `ResourceNotFound`
    // with zero taint.
    let shared_proj = FolderId::from_bytes([0xEC, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: consented_shared.history.clone(),
            active_epoch: shared_rec.active_epoch,
            folder_id: shared_proj.clone(),
            parent: Some(shared_rec.root_folder_id.clone()),
            slug: "shared-ep-proj".into(),
            display_name: "Shared Episode Project".into(),
            is_project: true,
            project_slug: Some("shared-ep-proj".into()),
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let foreign_ep_id = EpisodeId::from_bytes([0xbc; 16]);
    let own_ep_id = EpisodeId::from_bytes([0xbd; 16]);
    fixture
        .control
        .start_or_resume_episode(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xED).await,
                input: notarium_core::ports::StartEpisode {
                    selector: notarium_core::ports::EpisodeSelector::New {
                        requested: foreign_ep_id.clone(),
                        name: Some("foreign-ep".into()),
                    },
                    project_hint: Some(notarium_core::model::FolderRef {
                        space_id: consented_shared.history.space_id.clone(),
                        folder_id: shared_proj.clone(),
                    }),
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let bound_personal_run = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xED; 16]),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(own_ep_id);
    let foreign_ep_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(bound_personal_run.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xED; 16]),
            },
            "list_abilities",
            json!({ "session": foreign_ep_id.to_string() }),
        )
        .await;
    assert!(
        matches!(
            foreign_ep_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: InAppProvider Personal AgentRun passing foreign session must fail ResourceNotFound, got {:?}",
        foreign_ep_err.err()
    );
    assert!(
        !bound_personal_run.taint().is_tainted(),
        "pg={pg}: rejected foreign session probe must leave zero taint"
    );

    // Colliding abilities in a consented foreign Space (`consented_shared`) under
    // `InAppProvider`: `get_ability` MUST return `ValidationReason::InvalidState` with
    // both colliding note witnesses recorded in `egress.notes` AND committed foreign taint.
    let shared_ab_dir = FolderId::from_bytes([0xEC, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: consented_shared.history.clone(),
            active_epoch: shared_rec.active_epoch,
            folder_id: shared_ab_dir.clone(),
            parent: Some(shared_rec.root_folder_id.clone()),
            slug: ".abilities".into(),
            display_name: ".abilities".into(),
            is_project: false,
            project_slug: None,
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    for (idx, slug) in ["dup-skill-a", "dup-skill-b"].into_iter().enumerate() {
        fixture
            .canonical
            .create_note(
                shared_scope_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: consented_shared.history.clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xEF,
                            1 + idx as u8,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            1,
                        ]),
                        hash: ContentDigest::from_bytes([0xEF - idx as u8; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: NoteId::from_bytes([
                            0xEF,
                            1 + idx as u8,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            0,
                            2,
                        ]),
                        parent: Some(shared_ab_dir.clone()),
                        slug: slug.into(),
                        class: DocClass::Skill,
                        carrier: "---\nkind: skill\nname: colliding-skill\ndescription: Colliding foreign skill\n---\nBody.\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }
    let collision_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xEF; 16]),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let (collision_err, collision_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(collision_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xEF; 16]),
            },
            "get_ability",
            json!({
                "ref": "colliding-skill",
                "space": consented_shared.slug,
            }),
        )
        .await
        .err()
        .expect("colliding abilities in consented foreign Space must fail closed");
    assert!(
        matches!(
            collision_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "pg={pg}: colliding abilities must return InvalidState, got {collision_err:?}"
    );
    assert!(
        collision_egress
            .class_scopes
            .iter()
            .any(|s| s.space_id == consented_shared.history.space_id && s.class == DocClass::Skill)
            && collision_egress.disclosed_notes.is_empty(),
        "pg={pg}: foreign ability collision must emit Skill class scope with no disclosed_notes on error, got {:?}",
        collision_egress
    );
    assert!(
        collision_run_auth.taint().has_external_read(),
        "pg={pg}: colliding abilities in foreign Space must commit external taint"
    );

    let mut proj_scoped_spaces = human.auth().spaces().clone();
    proj_scoped_spaces
        .get_mut(&personal.scope().space_id)
        .unwrap()
        .project_root = Some(proj_id.clone());
    let proj_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xEA; 16]),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            proj_scoped_spaces,
        )
        .unwrap();
    let user_mem_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(proj_run_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(notarium_core::model::FolderRef {
                        space_id: personal.scope().space_id.clone(),
                        folder_id: proj_id.clone(),
                    }),
                },
                request_key: CommandKey::from_bytes([0xEA; 16]),
            },
            "remember_about_user",
            json!({ "observation": "project-confined user memory probe" }),
        )
        .await;
    assert!(
        matches!(
            user_mem_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: project-scoped InAppProvider remember_about_user must collapse to ResourceNotFound (not SpaceReadOnly), got {:?}",
        user_mem_err.err()
    );

    let sys_err = local
        .registry
        .call_tool(
            in_app_ctx(40),
            "get_ability",
            json!({ "ref": "system:research" }),
        )
        .await;
    assert!(
        matches!(
            sys_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::ClassEgressForbidden
        ),
        "pg={pg}: paired control get_ability(system:research) without Skill consent must still fail ClassEgressForbidden, got {:?}",
        sys_err.err()
    );

    // 4. Unmaterialized `optional_shadow_instance` parity across SQLite and PostgreSQL:
    //    `acquire_egress` with `approved_abilities` (`shadow_check_mutes: Some(...)`) and
    //    an unmaterialized Instance Space on `auth.instance_space()` (not in `extra_spaces`)
    //    must succeed on BOTH dialects, whereas putting an unmaterialized Space in
    //    `extra_spaces` must fail `ResourceNotFound` on both dialects.
    {
        let ghost_instance = SpaceId::from_bytes([0xD8; 16]);
        let ghost_regular = SpaceId::from_bytes([0xD9; 16]);
        let mut spaces_with_ghost = human.auth().spaces().clone();
        spaces_with_ghost.insert(
            ghost_instance.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: BTreeSet::from([DocClass::Skill]),
                write_classes: BTreeSet::new(),
                project_root: None,
            },
        );
        spaces_with_ghost.insert(
            ghost_regular.clone(),
            SpaceGrant {
                role: SpaceRole::Viewer,
                read_classes: BTreeSet::from([DocClass::UserDoc]),
                write_classes: BTreeSet::new(),
                project_root: None,
            },
        );
        let ghost_run = AgentRunId::from_bytes([0xD8; 16]);
        let ghost_cred = AuthenticatedCredential::ScheduledRun {
            schedule: ScheduleId::from_bytes([0xD8; 16]),
            run: ghost_run.clone(),
            lease: LeaseEpoch::new(1).unwrap(),
        };
        let ghost_keeper_spaces = BTreeMap::from([
            (
                personal.scope().space_id.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    write_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            ),
            (
                ghost_instance.clone(),
                SpaceGrant {
                    role: SpaceRole::Viewer,
                    read_classes: BTreeSet::from([DocClass::Skill]),
                    write_classes: BTreeSet::new(),
                    project_root: None,
                },
            ),
        ]);
        let ghost_keeper = EngineAuthContext::for_human(
            VerifiedHuman::attest(
                actor.clone(),
                GrantId::from_bytes([0xD8; 16]),
                ghost_keeper_spaces,
                false,
            )
            .with_credential(ghost_cred)
            .with_instance_space(Some(ghost_instance.clone())),
        )
        .for_keeper(
            ghost_run,
            personal.scope().space_id.clone(),
            None,
            BTreeSet::new(),
        )
        .unwrap();
        let mut lease = fixture
            .canonical
            .acquire_egress(
                AccountContext::new(ghost_keeper.clone(), budget()),
                notarium_core::ports::ProviderEgressRequest {
                    origins: Vec::new(),
                    primary: personal.scope().clone(),
                    project: None,
                    extra_spaces: BTreeSet::new(),
                    project_folders: BTreeSet::new(),
                    approved_abilities: Some(notarium_core::ports::ApprovedAbilitiesPin {
                        abilities: Vec::new(),
                        auth: Some(ghost_keeper),
                        shadow_check_mutes: Some(BTreeSet::new()),
                    }),
                },
                notarium_core::ports::Cancellation::default(),
            )
            .await
            .expect(
                "pg/sqlite: unmaterialized optional_shadow_instance must succeed in acquire_egress",
            );
        lease.close().await.unwrap();

        let ghost_auth = EngineAuthContext::for_human(
            VerifiedHuman::attest(
                actor.clone(),
                GrantId::from_bytes([0xD9; 16]),
                spaces_with_ghost,
                true,
            )
            .with_instance_space(Some(ghost_instance)),
        );
        let missing_regular = fixture
            .canonical
            .acquire_egress(
                AccountContext::new(ghost_auth, budget()),
                notarium_core::ports::ProviderEgressRequest {
                    origins: Vec::new(),
                    primary: personal.scope().clone(),
                    project: None,
                    extra_spaces: BTreeSet::from([ghost_regular]),
                    project_folders: BTreeSet::new(),
                    approved_abilities: None,
                },
                notarium_core::ports::Cancellation::default(),
            )
            .await;
        assert!(
            matches!(
                missing_regular,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: unmaterialized non-Instance Space in extra_spaces must fail ResourceNotFound, got {:?}",
            missing_regular.err()
        );
    }

    // 5. `>64` colliding project-confined abilities on the primary Space under a
    //    project-pinned `InAppProvider` must fail `InvalidState` with NO error
    //    witnesses (neither Space-wide `skill_spaces` nor per-note `notes`).
    {
        let pinned_proj_ref = notarium_core::model::FolderRef {
            space_id: consented_shared.history.space_id.clone(),
            folder_id: shared_proj.clone(),
        };
        let proj_ab_dir = FolderId::from_bytes([0xD7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: consented_shared.history.clone(),
                active_epoch: shared_rec.active_epoch,
                folder_id: proj_ab_dir.clone(),
                parent: Some(shared_proj.clone()),
                slug: ".abilities".into(),
                display_name: ".abilities".into(),
                is_project: false,
                project_slug: None,
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        for idx in 0..66u8 {
            fixture
                .canonical
                .create_note(
                    shared_scope_ctx.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: consented_shared.history.clone(),
                            actor: actor.clone(),
                            key: CommandKey::from_bytes([
                                0xD7, 1, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                            ]),
                            hash: ContentDigest::from_bytes([idx; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: CreateNote {
                            note: NoteId::from_bytes([
                                0xD7, 2, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                            ]),
                            parent: Some(proj_ab_dir.clone()),
                            slug: format!("many-dup-{idx:02}"),
                            class: DocClass::Skill,
                            carrier: "---\nkind: skill\nname: many-colliding-skill\ndescription: Project dup\n---\nBody.\n".into(),
                            folder_page: false,
                        },
                    },
                )
                .await
                .unwrap();
        }
        let mut pinned_shared_spaces = human.auth().spaces().clone();
        pinned_shared_spaces
            .get_mut(&consented_shared.history.space_id)
            .unwrap()
            .project_root = Some(shared_proj.clone());
        let pinned_many_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD7; 16]),
                consented_shared.history.space_id.clone(),
                ChatAudience::Personal,
                pinned_shared_spaces,
            )
            .unwrap();
        let (many_err, many_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(pinned_many_auth, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: Some(pinned_proj_ref),
                    },
                    request_key: CommandKey::from_bytes([0xD7; 16]),
                },
                "get_ability",
                json!({
                    "ref": "many-colliding-skill",
                    "project": format!("{}/shared-ep-proj", consented_shared.slug),
                }),
            )
            .await
            .err()
            .expect(">64 colliding abilities must fail closed");
        assert!(
            matches!(
                many_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidState
            ),
            "pg={pg}: >64 colliding abilities must fail InvalidState, got {many_err:?}"
        );
        assert!(
            !many_egress
                .class_scopes
                .contains(&notarium_core::ports::ClassEgressScope {
                    space_id: consented_shared.history.space_id.clone(),
                    project: None,
                    class: DocClass::Skill,
                })
                && many_egress.disclosed_notes.is_empty(),
            "pg={pg}: primary project-pinned >64 collision must stay project-confined with no disclosed_notes, got {:?}",
            many_egress
        );
    }

    // 6. Foreign `chat_episode` `project_hint` that becomes `ProjectUnavailable`
    //    must commit external taint + `space_projects`/`skill_spaces` witnesses on
    //    `list_notes` (`selected_project_for_episode`) and `list_abilities` Stage 2.
    {
        let gone_proj = FolderId::from_bytes([0xD6; 16]);
        let (_, gone_rev, _) = fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: consented_shared.history.clone(),
                active_epoch: shared_rec.active_epoch,
                folder_id: gone_proj.clone(),
                parent: Some(shared_rec.root_folder_id.clone()),
                slug: "ephemeral-gone-proj".into(),
                display_name: "Ephemeral Gone Proj".into(),
                is_project: true,
                project_slug: Some("ephemeral-gone-proj".into()),
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let gone_ep_id = EpisodeId::from_bytes([0xbe; 16]);
        fixture
            .control
            .start_or_resume_episode(
                human.clone(),
                AccountMutation {
                    identity: identity(&fixture, &human, 0xD6).await,
                    input: notarium_core::ports::StartEpisode {
                        selector: notarium_core::ports::EpisodeSelector::New {
                            requested: gone_ep_id.clone(),
                            name: Some("gone-proj-ep".into()),
                        },
                        project_hint: Some(notarium_core::model::FolderRef {
                            space_id: consented_shared.history.space_id.clone(),
                            folder_id: gone_proj.clone(),
                        }),
                        active_role: None,
                        expected_project_hint: Default::default(),
                    },
                },
            )
            .await
            .unwrap();
        // Trash `gone_proj` so `get_episode` reports `EpisodeDiagnostic::ProjectUnavailable`.
        fixture
            .canonical
            .set_folder_lifecycle(
                &consented_shared.history,
                shared_rec.active_epoch,
                &gone_proj,
                &gone_rev,
                notarium_core::model::Lifecycle::Trashed,
                &actor,
                None,
            )
            .await
            .unwrap();

        for (tag, tool, expect_skill_witness) in
            [(1u8, "list_notes", false), (2u8, "list_abilities", true)]
        {
            let unavail_run = human
                .auth()
                .for_agent_run(
                    AgentRunId::from_bytes([0xD6, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                    personal.scope().space_id.clone(),
                    ChatAudience::Personal,
                    human.auth().spaces().clone(),
                )
                .unwrap()
                .with_chat_episode(gone_ep_id.clone());
            let (err, egress) = *local
                .registry
                .call_tool_with_egress_for_test(
                    McpInvocationContext {
                        account: AccountContext::new(unavail_run.clone(), budget()),
                        target: EgressTarget::InAppProvider {
                            provider: local.resource.id.clone(),
                            model: local.model.clone(),
                            primary_project: None,
                        },
                        request_key: CommandKey::from_bytes([
                            0xD6, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                    },
                    tool,
                    json!({ "session": gone_ep_id.to_string() }),
                )
                .await
                .err()
                .expect("ProjectUnavailable episode hint must fail ResourceNotFound");
            assert!(
                matches!(err, PortError::Domain(DomainError::ResourceNotFound)),
                "pg={pg}: {tool} with ProjectUnavailable episode hint must fail ResourceNotFound, got {err:?}"
            );
            assert!(
                unavail_run.taint().has_external_read(),
                "pg={pg}: {tool} observing foreign ProjectUnavailable must commit external taint"
            );
            assert!(
                egress.spaces().contains(&consented_shared.history.space_id),
                "pg={pg}: {tool} observing foreign ProjectUnavailable must record foreign Space scope, got {:?}",
                egress
            );
            if expect_skill_witness {
                assert!(
                    egress.class_scopes.iter().any(|s| {
                        s.space_id == consented_shared.history.space_id
                            && s.class == DocClass::Skill
                    }),
                    "pg={pg}: list_abilities observing foreign ProjectUnavailable must record Skill class scope, got {:?}",
                    egress
                );
            }
        }
        // Explicit `space` matching `ProjectUnavailable` episode's Space (`includeAllProjects: false`)
        // must fail closed with `ResourceNotFound` + `skill_spaces` witness rather than widening
        // to Space-wide abilities.
        let unavail_space_run = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD6, 0x09, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap()
            .with_chat_episode(gone_ep_id.clone());
        let (sp_err, sp_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(unavail_space_run.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xD6, 0x09, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                },
                "list_abilities",
                json!({
                    "space": consented_shared.slug,
                    "session": gone_ep_id.to_string(),
                }),
            )
            .await
            .err()
            .expect("explicit space matching ProjectUnavailable episode must fail closed");
        assert!(
            matches!(sp_err, PortError::Domain(DomainError::ResourceNotFound)),
            "pg={pg}: explicit space + ProjectUnavailable must fail ResourceNotFound, got {sp_err:?}"
        );
        assert!(
            unavail_space_run.taint().has_external_read()
                && sp_egress.class_scopes.iter().any(|s| {
                    s.space_id == consented_shared.history.space_id && s.class == DocClass::Skill
                }),
            "pg={pg}: explicit space + ProjectUnavailable must commit taint + Skill class scope, got {sp_egress:?}"
        );
        // Searching `class: "skill"` in a consented foreign project MUST emit
        // `skill_spaces(consented_shared)` + external taint on BOTH:
        //  (a) a post-boundary domain error (`Err(ResourceNotFound)`), and
        //  (b) a zero-hit `Ok` search.
        let skill_err_run = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD6, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let (skill_search_err, skill_err_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(skill_err_run.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xD6, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                },
                "search",
                json!({
                    "project": format!("{}/shared-ep-proj", consented_shared.slug),
                    "class": "skill",
                    "query": "zzz-absent-foreign-skill-query-99999",
                }),
            )
            .await
            .err()
            .expect("unindexed foreign Skill search should fail ResourceNotFound");
        assert!(
            matches!(
                skill_search_err,
                PortError::Domain(DomainError::ResourceNotFound)
            ),
            "pg={pg}: expected ResourceNotFound on unindexed foreign Skill search, got {skill_search_err:?}"
        );
        assert!(
            skill_err_run.taint().has_external_read()
                && skill_err_egress.class_scopes.iter().any(|s| {
                    s.space_id == consented_shared.history.space_id && s.class == DocClass::Skill
                })
                && skill_err_egress.disclosed_notes.is_empty(),
            "pg={pg}: post-boundary foreign Skill search error must emit Skill class scope + taint, got {skill_err_egress:?}"
        );

        let zero_hit_proj = Arc::new(ProjectionFixtures::default());
        zero_hit_proj.install(crate::engine::ProjectionFixture {
            view_owner: NoteRef {
                space_id: consented_shared.history.space_id.clone(),
                note_id: NoteId::from_bytes([0xD6, 0x0B, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            },
            notes: Vec::new(),
        });
        let zero_hit_registry = ToolRegistry::new(
            Arc::new(ControlPlane::new(local.provider.clone())),
            Arc::new(SystemAbilityCatalog::new(Arc::new(
                fixture.canonical.clone(),
            ))),
            Arc::new(TestEngine(fixture.canonical.clone(), zero_hit_proj)),
            fixture.control.clone(),
        );
        let skill_ok_run = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD6, 0x0B, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let skill_search_res = zero_hit_registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(skill_ok_run.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xD6, 0x0B, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                },
                "search",
                json!({
                    "project": format!("{}/shared-ep-proj", consented_shared.slug),
                    "class": "skill",
                    "query": "zzz-absent-foreign-skill-query-99999",
                }),
            )
            .await
            .expect("zero-hit foreign Skill search must succeed");
        assert!(
            skill_search_res.structured_content["results"]
                .as_array()
                .is_some_and(Vec::is_empty),
            "pg={pg}: expected zero hits for absent foreign Skill search"
        );
        assert!(
            skill_ok_run.taint().has_external_read()
                && skill_search_res.egress.class_scopes.iter().any(|s| {
                    s.space_id == consented_shared.history.space_id && s.class == DocClass::Skill
                }),
            "pg={pg}: zero-hit foreign Skill search must commit taint + Skill class scope, got {:?}",
            skill_search_res.egress
        );
    }

    // 7. Primary-Space mutation preflight rejections leave empty error egress
    //    (foreign Spaces emit Space-level witnesses), and `RememberAboutUser`
    //    proposal boundary enforces `admit_user_boundary`.
    let env = AuthoredLinkEnv {
        pg,
        fixture: &fixture,
        human: &human,
        actor: &actor,
        personal: &personal,
        personal_rec: &personal_rec,
        listener: &listener,
        local: &local,
        proj_id: &proj_id,
        proj_handle: &proj_handle,
        src_id: &src_id,
        consented_shared: &consented_shared,
        shared_proj: &shared_proj,
        shared_user_note: &shared_user_note,
        post_narrow_auth: &post_narrow_auth,
    };
    let (witness_auth, tainted_ok_run, prop_binding_1, inst_space_id) =
        Box::pin(exercise_authored_link_sec7_a_to_e(&env)).await;
    let emphasis_target = Box::pin(exercise_authored_link_sec7_f1_to_f3(
        &env,
        &witness_auth,
        &tainted_ok_run,
        &prop_binding_1,
    ))
    .await;
    let foreign_note_id = Box::pin(exercise_authored_link_sec7_f4(&env)).await;
    Box::pin(exercise_ability_and_egress_regressions(
        pg,
        &fixture,
        &local,
        &personal,
        actor.clone(),
        consented_shared.history.space_id.clone(),
        consented_shared.slug.clone(),
        inst_space_id.clone(),
        proj_handle.clone(),
        proj_id.clone(),
        witness_auth.clone(),
        src_id.clone(),
        emphasis_target.clone(),
        foreign_note_id.clone(),
    ))
    .await;
    Box::pin(exercise_authored_link_sec7_f5(&env)).await;
    Box::pin(exercise_authored_link_post_narrowing_and_incarnation(&env)).await;

    fixture.close().await;
}

struct AuthoredLinkEnv<'a> {
    pg: bool,
    fixture: &'a RuntimeFixture,
    human: &'a AccountContext,
    actor: &'a PrincipalId,
    personal: &'a SpaceContext,
    personal_rec: &'a notarium_canonical::SpaceRecord,
    listener: &'a TcpListener,
    local: &'a super::runtime_ability_cases::LoopbackProvider,
    proj_id: &'a FolderId,
    proj_handle: &'a str,
    src_id: &'a NoteId,
    consented_shared: &'a notarium_core::ports::AccessibleSpace,
    shared_proj: &'a FolderId,
    shared_user_note: &'a NoteId,
    post_narrow_auth: &'a EngineAuthContext,
}

fn authored_link_w_ctx(
    local: &super::runtime_ability_cases::LoopbackProvider,
    auth: EngineAuthContext,
    tag: u8,
) -> McpInvocationContext {
    McpInvocationContext {
        account: AccountContext::new(auth, budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project: None,
        },
        request_key: CommandKey::from_bytes([0xD5, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    }
}

#[inline(never)]
async fn exercise_authored_link_sec7_a_to_e(
    env: &AuthoredLinkEnv<'_>,
) -> (
    EngineAuthContext,
    EngineAuthContext,
    notarium_agents::mcp::PersonalToolInvocation,
    SpaceId,
) {
    let AuthoredLinkEnv {
        pg,
        fixture,
        human,
        actor,
        personal,
        local,
        proj_id,
        proj_handle,
        src_id,
        consented_shared,
        ..
    } = *env;
    {
        let witness_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD5; 16]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let make_w_ctx = |auth: EngineAuthContext, tag: u8| authored_link_w_ctx(local, auth, tag);
        // (a) Primary `create_note` PathConflict (regular and `folderPage: true`)
        //     emits an exact destination `FolderEgressWitness` without widening.
        let (cn_err, cn_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 1),
                "create_note",
                json!({
                    "title": "Future Self Title",
                    "project": proj_handle,
                    "body": "dup",
                }),
            )
            .await
            .err()
            .expect("duplicate slug create_note must fail PathConflict");
        assert!(
            matches!(cn_err, PortError::Domain(DomainError::PathConflict { .. })),
            "pg={pg}: duplicate create_note must fail PathConflict, got {cn_err:?}"
        );
        assert!(
            cn_egress.folder_scopes.iter().any(|f| {
                f.space_id == personal.scope().space_id && f.project.as_ref() == Some(proj_id)
            }) && cn_egress.disclosed_notes.is_empty(),
            "pg={pg}: primary create_note PathConflict must record project folder scope with empty disclosed_notes, got {cn_egress:?}"
        );
        local
            .registry
            .call_tool(
                make_w_ctx(witness_auth.clone(), 11),
                "create_note",
                json!({
                    "title": "Project Cover",
                    "project": proj_handle,
                    "folderPage": true,
                    "body": "# Cover\n",
                }),
            )
            .await
            .expect("first folderPage create_note must succeed");
        let (fp_err, fp_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 12),
                "create_note",
                json!({
                    "title": "Project Cover Duplicate",
                    "project": proj_handle,
                    "folderPage": true,
                    "body": "# Cover 2\n",
                }),
            )
            .await
            .err()
            .expect("second folderPage create_note must fail PathConflict");
        assert!(
            matches!(fp_err, PortError::Domain(DomainError::PathConflict { .. })),
            "pg={pg}: duplicate folderPage create_note must fail PathConflict, got {fp_err:?}"
        );
        assert!(
            fp_egress.folder_scopes.iter().any(|f| {
                f.space_id == personal.scope().space_id && f.project.as_ref() == Some(proj_id)
            }) && fp_egress.disclosed_notes.is_empty(),
            "pg={pg}: primary folderPage PathConflict must record project folder scope with empty disclosed_notes, got {fp_egress:?}"
        );

        // (b) Primary `edit_note` AbilityWriteForbidden on a Skill note proves the note's
        //     live `Skill` class to the provider, so it must record an exact `Skill`
        //     `NoteEgressWitness` (without widening to Space-wide `space_metadata` or `skill_spaces`).
        let dup_skill_id = NoteId::from_bytes([0xEF, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        let skill_write_run = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                consented_shared.history.space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let (ab_err, ab_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(skill_write_run, 2),
                "edit_note",
                json!({
                    "ref": dup_skill_id,
                    "operation": "replace",
                    "content": "# Modified\n",
                }),
            )
            .await
            .err()
            .expect("edit_note on Skill note without ability_write must fail");
        assert!(
            matches!(
                ab_err,
                PortError::Domain(DomainError::AbilityWriteForbidden)
            ),
            "pg={pg}: edit_note on Skill note must fail AbilityWriteForbidden, got {ab_err:?}"
        );
        assert!(
            ab_egress.class_scopes.iter().any(|s| {
                s.space_id == consented_shared.history.space_id && s.class == DocClass::Skill
            }) && ab_egress.disclosed_notes.is_empty(),
            "pg={pg}: primary edit_note AbilityWriteForbidden must record Skill class scope with empty disclosed_notes, got {ab_egress:?}"
        );

        // (c) Primary `link` SpaceReadOnly on Viewer grant leaves empty error egress
        let mut viewer_spaces = human.auth().spaces().clone();
        viewer_spaces
            .get_mut(&personal.scope().space_id)
            .unwrap()
            .role = SpaceRole::Viewer;
        viewer_spaces
            .get_mut(&personal.scope().space_id)
            .unwrap()
            .write_classes
            .clear();
        let viewer_run = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD5, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                viewer_spaces,
            )
            .unwrap();
        let (lk_err, lk_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(viewer_run, 3),
                "link",
                json!({
                    "from": src_id,
                    "relation": "references",
                    "toTitle": "Some Target",
                }),
            )
            .await
            .err()
            .expect("Viewer link must fail SpaceReadOnly");
        assert!(
            matches!(lk_err, PortError::Domain(DomainError::SpaceReadOnly)),
            "pg={pg}: Viewer link must fail SpaceReadOnly, got {lk_err:?}"
        );
        assert!(
            lk_egress.is_empty(),
            "pg={pg}: primary link SpaceReadOnly must leave empty error egress, got {lk_egress:?}"
        );

        // (d) Primary `rename_folder` PathConflict records exact colliding parent FolderEgressWitness
        let fold_a = FolderId::from_bytes([0xD5, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let fold_b = FolderId::from_bytes([0xD5, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        let pers_rec = fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap();
        for (fid, slug) in [(&fold_a, "rf-alpha"), (&fold_b, "rf-beta")] {
            fixture
                .canonical
                .create_folder(CreateFolderSpec {
                    scope: personal.scope().clone(),
                    active_epoch: pers_rec.active_epoch,
                    folder_id: fid.clone(),
                    parent: Some(pers_rec.root_folder_id.clone()),
                    slug: slug.into(),
                    display_name: slug.into(),
                    is_project: false,
                    project_slug: None,
                    actor: actor.clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
        }
        let (rf_err, rf_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 4),
                "rename_folder",
                json!({
                    "folder": "rf-alpha",
                    "name": "rf-beta",
                }),
            )
            .await
            .err()
            .expect("rename_folder onto existing sibling must fail PathConflict");
        assert!(
            matches!(rf_err, PortError::Domain(DomainError::PathConflict { .. })),
            "pg={pg}: colliding rename_folder must fail PathConflict, got {rf_err:?}"
        );
        assert!(
            rf_egress
                .folder_scopes
                .contains(&notarium_core::ports::FolderEgressScope {
                    space_id: personal.scope().space_id.clone(),
                    project: None,
                })
                && rf_egress.disclosed_notes.is_empty(),
            "pg={pg}: primary rename_folder PathConflict must record folder scope with empty disclosed_notes, got {rf_egress:?}"
        );

        // (e) Tainted Personal `InAppProvider` proposals for `remember_about_user`
        //     must route through `admit_user_boundary` in `proposals.rs`:
        //     - paired positive control: Space-wide Personal `AgentRun` on a real claimed
        //       Personal thread without `versionToken` -> returns `approvalRequired` proposal
        //     - `versionToken` when `AgentMemory` is unconsented -> `ResourceNotFound`
        //     - project-pinned Personal `AgentRun` on a real claimed thread -> `ResourceNotFound`.
        let prop_thread_1 =
            ChatThreadId::from_bytes([0xD5, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_chat(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                        hash: ContentDigest::from_bytes([0xD5; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateChat {
                        thread: prop_thread_1.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: actor.clone(),
                        project_folder: None,
                        title: "User Memory Proposal Thread".into(),
                    },
                },
            )
            .await
            .unwrap();
        let tainted_ok_run_id =
            AgentRunId::from_bytes([0xD5, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        let tainted_ok_run = human
            .auth()
            .for_agent_run(
                tainted_ok_run_id.clone(),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        fixture
            .canonical
            .claim_active_run(
                SpaceContext::new(tainted_ok_run.clone(), personal.scope().clone(), budget())
                    .unwrap(),
                notarium_core::ports::ClaimChatRun {
                    thread: prop_thread_1.clone(),
                    run: tainted_ok_run_id,
                    expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap();
        notarium_core::auth::PendingTaint::external().commit(&tainted_ok_run);
        let prop_binding_1 = notarium_agents::mcp::PersonalToolInvocation {
            source: personal.scope().clone(),
            thread: prop_thread_1,
            leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
            owner: human.clone(),
        };
        let create_in = |path: &str| json!({ "project": proj_handle, "path": path, "folderPage": true, "body": "Cover" });
        let child = local
            .registry
            .call_tool(
                make_w_ctx(witness_auth.clone(), 152),
                "create_note",
                create_in("child"),
            )
            .await
            .expect("an occupied project cover permits a child cover");
        let cover = &child.structured_content["noteId"];
        let move_to = |path: &str| json!({ "ref": cover, "toFolder": path });
        for (tag, tool, args, conflict) in [
            (153, "create_note", create_in(""), true),
            (154, "move_note", move_to("alpha-proj"), true),
            (155, "move_note", move_to("alpha-proj/child"), false),
            (156, "move_note", move_to("alpha-proj/fresh"), false),
            (157, "create_note", create_in("fresh"), false),
        ] {
            let result = local
                .registry
                .call_personal_tool_with_egress_for_test(
                    make_w_ctx(tainted_ok_run.clone(), tag),
                    prop_binding_1.clone(),
                    tool,
                    args,
                )
                .await;
            if conflict {
                let (error, egress) = *result.err().expect("another cover owns the destination");
                assert_eq!(error, fp_err, "pg={pg}: {tool} must match direct creation");
                assert!(
                    egress.folder_scopes.iter().any(|f| {
                        f.space_id == personal.scope().space_id
                            && f.project.as_ref() == Some(proj_id)
                    }) && egress.disclosed_notes.is_empty(),
                    "pg={pg}: {tool} cover PathConflict must record project folder scope with empty disclosed_notes on Err, got {egress:?}"
                );
            } else {
                let value = result.expect("same cover or missing child must be allowed");
                assert_eq!(value.structured_content["outcome"], "approvalRequired");
            }
        }
        let prop_ok = local
            .registry
            .call_personal_tool(
                make_w_ctx(tainted_ok_run.clone(), 5),
                prop_binding_1.clone(),
                "remember_about_user",
                json!({ "observation": "valid tainted user memory proposal" }),
            )
            .await
            .expect("pg/sqlite: paired positive control remember_about_user proposal must succeed");
        assert_eq!(
            prop_ok.structured_content["outcome"], "approvalRequired",
            "pg={pg}: positive control must emit approvalRequired proposal"
        );
        let (prop_ver_err, _) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 6),
                prop_binding_1.clone(),
                "remember_about_user",
                json!({
                    "observation": "unconsented AgentMemory versionToken probe",
                    "versionToken": RevisionId::from_bytes([0xD5; 16]),
                }),
            )
            .await
            .err()
            .expect("unconsented AgentMemory versionToken proposal must fail");
        assert!(
            matches!(
                prop_ver_err,
                PortError::Domain(DomainError::ResourceNotFound)
            ),
            "pg={pg}: remember_about_user proposal with versionToken and unconsented AgentMemory must fail ResourceNotFound, got {prop_ver_err:?}"
        );
        // Foreign proposal rejection commits external taint and a single
        // Space-level `space_metadata` witness with no per-note witnesses.
        // Start from a `TAINT_SECRET_CONTENT`-only run so we prove the call
        // transitions `has_external_read()` from `false` to `true`.
        let prop_thread_secret =
            ChatThreadId::from_bytes([0xD5, 5, 16, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        fixture
            .canonical
            .create_chat(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, 5, 16, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                        hash: ContentDigest::from_bytes([0xD1; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::CreateChat {
                        thread: prop_thread_secret.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: actor.clone(),
                        project_folder: None,
                        title: "Secret-only foreign proposal run".into(),
                    },
                },
            )
            .await
            .unwrap();
        let secret_fprop_run_id =
            AgentRunId::from_bytes([0xD5, 5, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        let secret_fprop_run = human
            .auth()
            .for_agent_run(
                secret_fprop_run_id.clone(),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        fixture
            .canonical
            .claim_active_run(
                SpaceContext::new(secret_fprop_run.clone(), personal.scope().clone(), budget())
                    .unwrap(),
                notarium_core::ports::ClaimChatRun {
                    thread: prop_thread_secret.clone(),
                    run: secret_fprop_run_id,
                    expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap();
        secret_fprop_run
            .taint()
            .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
        assert!(
            !secret_fprop_run.taint().has_external_read(),
            "pg={pg}: secret-only run must start without TAINT_EXTERNAL_SPACE"
        );
        let prop_binding_secret = notarium_agents::mcp::PersonalToolInvocation {
            source: personal.scope().clone(),
            thread: prop_thread_secret,
            leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
            owner: human.clone(),
        };
        let (fprop_err, fprop_egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(secret_fprop_run.clone(), 16),
                prop_binding_secret,
                "edit_note",
                json!({
                    "ref": dup_skill_id,
                    "operation": "replace",
                    "content": "# Foreign Proposal Reject\n",
                }),
            )
            .await
            .err()
            .expect("foreign Skill edit_note proposal without ability_write must fail");
        assert!(
            matches!(
                fprop_err,
                PortError::Domain(DomainError::AbilityWriteForbidden)
            ),
            "pg={pg}: foreign Skill edit_note proposal must fail AbilityWriteForbidden, got {fprop_err:?}"
        );
        assert!(
            secret_fprop_run.taint().has_external_read(),
            "pg={pg}: foreign proposal rejection must transition has_external_read() to true"
        );
        assert!(
            fprop_egress.class_scopes.iter().any(|s| {
                s.space_id == consented_shared.history.space_id && s.class == DocClass::Skill
            }) && fprop_egress.disclosed_notes.is_empty(),
            "pg={pg}: foreign Skill proposal rejection must emit Skill class scope with empty disclosed_notes, got {fprop_egress:?}"
        );

        // Project-targeted proposal addressing `<instance-slug>/<proj>` must fail
        // `ResourceNotFound` without emitting an unconsented `space_projects` witness
        // for the Instance Space (which would brick Turn 2 with ClassEgressForbidden).
        let inst_space_id = human
            .auth()
            .instance_space()
            .cloned()
            .expect("human auth must expose bootstrapped Instance Space");
        let inst_slug = fixture
            .control
            .list_spaces(human.clone(), ControlPageRequest::new(100, None).unwrap())
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|card| card.space.id == inst_space_id)
            .expect("Instance Space card")
            .slug;
        let (inst_prop_err, inst_prop_egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 17),
                prop_binding_1.clone(),
                "create_note",
                json!({
                    "project": format!("{inst_slug}/anything"),
                    "title": "Instance Project Probe",
                    "body": "should fail cleanly",
                }),
            )
            .await
            .err()
            .expect("proposal targeting Instance Space project handle must fail");
        assert!(
            matches!(
                inst_prop_err,
                PortError::Domain(DomainError::ResourceNotFound)
            ),
            "pg={pg}: Instance Space project proposal must fail ResourceNotFound, got {inst_prop_err:?}"
        );
        assert!(
            inst_prop_egress.is_empty(),
            "pg={pg}: Instance Space project proposal rejection must not emit folder_scopes, got {inst_prop_egress:?}"
        );

        // Primary `edit_note` proposal failing on stale `versionToken` (`RevisionConflict`)
        // proves the note's live existence/revision mismatch to the provider, so it
        // must record the note's exact `NoteEgressWitness` without exposing body text.
        let (edit_prop_conflict, edit_prop_egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 18),
                prop_binding_1.clone(),
                "edit_note",
                json!({
                    "ref": src_id,
                    "operation": "replace",
                    "content": "# Stale Proposal\n",
                    "versionToken": RevisionId::from_bytes([0xD9; 16]),
                }),
            )
            .await
            .err()
            .expect("edit_note proposal with stale versionToken must fail RevisionConflict");
        assert!(
            matches!(
                edit_prop_conflict,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "pg={pg}: expected RevisionConflict on stale edit_note proposal, got {edit_prop_conflict:?}"
        );
        assert!(
            edit_prop_egress
                .class_scopes
                .iter()
                .any(|s| s.space_id == personal.scope().space_id)
                && edit_prop_egress.disclosed_notes.is_empty(),
            "pg={pg}: edit_note proposal RevisionConflict must record class scope with empty disclosed_notes on Err, got {edit_prop_egress:?}"
        );

        let prop_thread_2 =
            ChatThreadId::from_bytes([0xD5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_chat(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                        hash: ContentDigest::from_bytes([0xD6; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateChat {
                        thread: prop_thread_2.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: actor.clone(),
                        project_folder: Some(proj_id.clone()),
                        title: "Project Pinned User Memory Thread".into(),
                    },
                },
            )
            .await
            .unwrap();
        let mut pinned_pers_spaces = human.auth().spaces().clone();
        pinned_pers_spaces
            .get_mut(&personal.scope().space_id)
            .unwrap()
            .project_root = Some(proj_id.clone());
        let tainted_proj_run_id =
            AgentRunId::from_bytes([0xD5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        let tainted_proj_run = human
            .auth()
            .for_agent_run(
                tainted_proj_run_id.clone(),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                pinned_pers_spaces,
            )
            .unwrap();
        fixture
            .canonical
            .claim_active_run(
                SpaceContext::new(tainted_proj_run.clone(), personal.scope().clone(), budget())
                    .unwrap(),
                notarium_core::ports::ClaimChatRun {
                    thread: prop_thread_2.clone(),
                    run: tainted_proj_run_id,
                    expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap();
        notarium_core::auth::PendingTaint::external().commit(&tainted_proj_run);
        let tainted_proj_user_mem = local
            .registry
            .call_personal_tool(
                McpInvocationContext {
                    account: AccountContext::new(tainted_proj_run, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: Some(notarium_core::model::FolderRef {
                            space_id: personal.scope().space_id.clone(),
                            folder_id: proj_id.clone(),
                        }),
                    },
                    request_key: CommandKey::from_bytes([
                        0xD5, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                notarium_agents::mcp::PersonalToolInvocation {
                    source: personal.scope().clone(),
                    thread: prop_thread_2,
                    leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                    owner: human.clone(),
                },
                "remember_about_user",
                json!({ "observation": "tainted project-pinned user memory proposal probe" }),
            )
            .await;
        assert!(
            matches!(
                tainted_proj_user_mem,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: tainted project-pinned Personal remember_about_user proposal must fail ResourceNotFound, got {:?}",
            tainted_proj_user_mem.err()
        );
        (witness_auth, tainted_ok_run, prop_binding_1, inst_space_id)
    }
}

#[inline(never)]
async fn exercise_authored_link_sec7_f1_to_f3(
    env: &AuthoredLinkEnv<'_>,
    witness_auth: &EngineAuthContext,
    tainted_ok_run: &EngineAuthContext,
    prop_binding_1: &notarium_agents::mcp::PersonalToolInvocation,
) -> NoteId {
    let AuthoredLinkEnv {
        pg,
        fixture,
        human,
        actor,
        personal,
        personal_rec,
        local,
        proj_id,
        proj_handle,
        src_id,
        consented_shared,
        shared_proj,
        shared_user_note,
        ..
    } = *env;
    let make_w_ctx = |auth: EngineAuthContext, tag: u8| authored_link_w_ctx(local, auth, tag);
    {
        // (f) Primary-Space batch rollback (`create_notes`, `link_many`), cross-project
        //     `move_note` post-move witness validity, `project_root`-pinned secondary
        //     foreign Space stripping, `remember_about_user` preflight witness omission,
        //     and transient/domain error witness isolation across `whoami`,
        //     `get_my_projects`, `list_abilities`, and `search`.
        // (f1) Primary `create_notes` hitting a write-locked nested subfolder
        //      `"locked-sub/child"` rolls back pre-failure item witnesses cleanly.
        let locked_folder_id =
            FolderId::from_bytes([0xD5, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: personal.scope().clone(),
                active_epoch: personal_rec.active_epoch,
                folder_id: locked_folder_id.clone(),
                parent: Some(proj_id.clone()),
                slug: "locked-sub".into(),
                display_name: "Locked Sub".into(),
                is_project: false,
                project_slug: None,
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        fixture
            .canonical
            .set_folder_write_lock(personal.clone(), locked_folder_id.clone(), true)
            .await
            .unwrap();
        let batch_res = local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 80),
                "create_notes",
                json!({
                    "project": proj_handle,
                    "notes": [{
                        "title": "Nested Lock Probe",
                        "body": "x",
                        "path": "locked-sub/child"
                    }],
                }),
            )
            .await
            .expect("create_notes batch returns per-item result JSON");
        assert_eq!(
            batch_res.structured_content["results"][0]["ok"],
            json!(false)
        );
        assert_eq!(
            batch_res.structured_content["results"][0]["error"],
            json!("space_read_only")
        );
        assert!(
            batch_res.egress.disclosed_notes.is_empty()
                && batch_res.egress.folder_scopes.iter().any(|f| {
                    f.space_id == personal.scope().space_id && f.project.as_ref() == Some(proj_id)
                }),
            "pg={pg}: primary create_notes hitting write-locked folder must emit project folder scope without disclosed_notes, got {:?}",
            batch_res.egress
        );
        // A locked destination fails before its link targets are resolved.
        let mixed_create = local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 84),
                "create_notes",
                json!({
                    "project": proj_handle,
                    "notes": [
                        { "title": "Mixed Batch Good Note", "body": "ok" },
                        {
                            "title": "Mixed Batch Locked Note",
                            "body": "no",
                            "path": "locked-sub/child",
                            "links": [{ "relation": "references", "to": src_id }]
                        }
                    ],
                }),
            )
            .await
            .expect("mixed create_notes batch must succeed for valid item");
        assert_eq!(
            mixed_create.structured_content["results"][0]["ok"],
            json!(true)
        );
        assert_eq!(
            mixed_create.structured_content["results"][1]["ok"],
            json!(false)
        );
        let _created_good_id = mixed_create.structured_content["results"][0]["noteId"]
            .as_str()
            .map(NoteId::parse)
            .unwrap()
            .unwrap();
        assert!(
            mixed_create.egress.disclosed_notes.is_empty()
                && mixed_create.egress.folder_scopes.iter().any(|f| {
                    f.space_id == personal.scope().space_id && f.project.as_ref() == Some(proj_id)
                })
                && mixed_create.egress.class_scopes.iter().any(|c| {
                    c.space_id == personal.scope().space_id
                        && c.project.as_ref() == Some(proj_id)
                        && c.class == DocClass::UserDoc
                }),
            "pg={pg}: mixed create_notes must record project folder/class scopes with empty disclosed_notes, got {:?}",
            mixed_create.egress
        );
        // Create a target note titled `"emphasis*"`: in `mixed_links`, item 1
        // resolves and witnesses `emphasis_target` via `corpus::note_metadata`
        // before `format_link_line("*rel", ..., Some("emphasis*"))` rejects it,
        // so a formatting rejection must retain that exact witness.
        let emphasis_target = local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 86),
                "create_note",
                json!({
                    "project": proj_handle,
                    "title": "emphasis*",
                    "body": "target for link rollback proof",
                }),
            )
            .await
            .expect("create emphasis target note")
            .structured_content["noteId"]
            .as_str()
            .map(NoteId::parse)
            .unwrap()
            .unwrap();
        let mixed_links = local
                .registry
                .call_tool_with_egress_for_test(
                    make_w_ctx(witness_auth.clone(), 85),
                    "link_many",
                    json!({
                        "links": [
                            { "from": src_id, "relation": "references", "toTitle": "Mixed Batch Good Note" },
                            { "from": src_id, "relation": "*rel", "to": emphasis_target }
                        ]
                    }),
                )
                .await
                .expect("mixed link_many batch must succeed for valid item");
        assert_eq!(
            mixed_links.structured_content["results"][0]["ok"],
            json!(true)
        );
        assert_eq!(
            mixed_links.structured_content["results"][1]["ok"],
            json!(false)
        );
        assert!(
            mixed_links.egress.class_scopes.iter().any(|c| {
                c.space_id == personal.scope().space_id && c.class == DocClass::UserDoc
            }) && mixed_links.egress.disclosed_notes.is_empty(),
            "pg={pg}: mixed link_many must record UserDoc class scope with empty disclosed_notes, got {:?}",
            mixed_links.egress
        );

        // Cross-project `move_note` must emit ONLY the post-move `NoteEgressWitness`
        // so Turn 2 `acquire_egress` does not fail with `SourceMismatch` on a stale
        // pre-move project witness; rejected `move_note` must emit empty egress.
        let proj_b_id = FolderId::from_bytes([0xD5, 8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: personal.scope().clone(),
                active_epoch: personal_rec.active_epoch,
                folder_id: proj_b_id.clone(),
                parent: None,
                slug: "move-dest-proj".into(),
                display_name: "Move Dest Proj".into(),
                is_project: true,
                project_slug: Some("move-dest-proj".into()),
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let move_res = local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 87),
                "move_note",
                json!({
                    "ref": emphasis_target,
                    "toFolder": "move-dest-proj",
                }),
            )
            .await
            .expect("cross-project move_note must succeed");
        assert!(
            move_res.egress.class_scopes.iter().any(|c| {
                c.space_id == personal.scope().space_id
                    && c.project.as_ref() == Some(&proj_b_id)
                    && c.class == DocClass::UserDoc
            }) && move_res.egress.disclosed_notes.is_empty(),
            "pg={pg}: cross-project move_note must record destination project class scope with empty disclosed_notes, got {:?}",
            move_res.egress
        );
        let move_thread =
            ChatThreadId::from_bytes([0xD5, 8, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        fixture
            .canonical
            .create_chat(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, 8, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                        hash: ContentDigest::from_bytes([0xD7; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::CreateChat {
                        thread: move_thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: actor.clone(),
                        project_folder: None,
                        title: "Move Turn-2 Egress Check".into(),
                    },
                },
            )
            .await
            .unwrap();
        let move_run_id =
            AgentRunId::from_bytes([0xD5, 8, 2, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        let move_run_auth = human
            .auth()
            .for_agent_run(
                move_run_id.clone(),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let move_run_ctx =
            SpaceContext::new(move_run_auth.clone(), personal.scope().clone(), budget()).unwrap();
        fixture
            .canonical
            .claim_active_run(
                move_run_ctx.clone(),
                notarium_core::ports::ClaimChatRun {
                    thread: move_thread.clone(),
                    run: move_run_id,
                    expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap();
        let move_entry = fixture
            .canonical
            .append_chat(
                move_run_ctx,
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, 8, 2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                        hash: ContentDigest::from_bytes([0xD8; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::AppendChat {
                        thread: move_thread.clone(),
                        parent: notarium_core::ids::ThreadEntrySeq::ZERO,
                        kind: notarium_core::ports::ChatEntryKind::Model,
                        body: notarium_core::ports::ChatInputBody::Text("moved".into()),
                        referenced_notes: Vec::new(),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: Some(move_res.egress.clone()),
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        tainted: false,
                    },
                },
            )
            .await
            .unwrap();
        let move_entry_digest = ContentDigest::from_bytes(*blake3::hash(b"moved").as_bytes());
        let mut turn2_lease = fixture
            .canonical
            .acquire_egress(
                AccountContext::new(move_run_auth, budget()),
                notarium_core::ports::ProviderEgressRequest {
                    origins: vec![notarium_core::classes::ProviderOrigin::Chat {
                        space: personal.scope().space_id.clone(),
                        thread: move_thread,
                        entry: move_entry.value.seq,
                        digest: move_entry_digest,
                        project: None,
                    }],
                    primary: personal.scope().clone(),
                    project: None,
                    extra_spaces: BTreeSet::new(),
                    project_folders: BTreeSet::new(),
                    approved_abilities: None,
                },
                Cancellation::default(),
            )
            .await
            .expect("pg/sqlite: Turn-2 acquire_egress must succeed after cross-project move_note");
        turn2_lease.close().await.unwrap();
        let (move_locked_err, move_locked_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 88),
                "move_note",
                json!({
                    "ref": emphasis_target,
                    "toFolder": "alpha-proj/locked-sub",
                }),
            )
            .await
            .err()
            .expect("move_note into write-locked folder must fail");
        assert!(
            matches!(
                move_locked_err,
                PortError::Domain(DomainError::SpaceReadOnly)
            ),
            "pg={pg}: expected SpaceReadOnly on move_note into locked folder, got {move_locked_err:?}"
        );
        assert!(
            move_locked_egress.folder_scopes.iter().any(|f| {
                f.space_id == personal.scope().space_id && f.project.as_ref() == Some(proj_id)
            }) && move_locked_egress.disclosed_notes.is_empty(),
            "pg={pg}: move_note into write-locked folder in a writable Space must record locked project folder scope with empty disclosed_notes, got {move_locked_egress:?}"
        );

        // A missing second link still reveals the first admitted target.
        let missing_link_target = NoteId::from_bytes([0xFE; 16]);
        let (create_fail_err, create_fail_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 89),
                "create_note",
                json!({
                    "project": proj_handle,
                    "title": "Create Rollback Probe",
                    "body": "fails on second missing link after witnessing first link target",
                    "links": [
                        { "relation": "references", "to": emphasis_target },
                        { "relation": "references", "to": missing_link_target },
                    ],
                }),
            )
            .await
            .err()
            .expect("create_note with missing second link must fail after witnessing first target");
        assert!(
            matches!(
                create_fail_err,
                PortError::Domain(DomainError::ResourceNotFound)
            ),
            "pg={pg}: expected ResourceNotFound on create_note with missing second link, got {create_fail_err:?}"
        );
        assert!(
            create_fail_egress
                .class_scopes
                .iter()
                .any(|c| c.space_id == personal.scope().space_id && c.class == DocClass::UserDoc)
                && create_fail_egress.disclosed_notes.is_empty(),
            "pg={pg}: failed direct create_note must record admitted class scope with empty disclosed_notes, got {create_fail_egress:?}"
        );
        *fixture.projections.fail_next_link_domain.lock().unwrap() =
            Some(DomainError::RevisionConflict {
                current: RevisionId::from_bytes([0xEE; 16]),
                lineage: None,
            });
        let (link_fail_err, link_fail_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 95),
                "link",
                json!({
                    "from": src_id,
                    "relation": "references",
                    "to": emphasis_target,
                }),
            )
            .await
            .err()
            .expect("direct link failing inside engine.link must fail");
        assert!(
            matches!(
                link_fail_err,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ),
            "pg={pg}: expected RevisionConflict on direct link engine failure, got {link_fail_err:?}"
        );
        assert!(
            link_fail_egress
                .class_scopes
                .iter()
                .any(|c| c.space_id == personal.scope().space_id && c.class == DocClass::UserDoc)
                && link_fail_egress.disclosed_notes.is_empty(),
            "pg={pg}: failed direct link RevisionConflict must record admitted class scope with empty disclosed_notes, got {link_fail_egress:?}"
        );
        // A commit rejection cannot undo target resolution during planning.
        *fixture
            .projections
            .fail_link_many_item_domain
            .lock()
            .unwrap() = Some((1, DomainError::ResourceNotFound));
        let lm_exec_mixed = local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 97),
                "link_many",
                json!({
                    "links": [
                        { "from": src_id, "relation": "mentions", "toTitle": "Exec Batch Item 0" },
                        { "from": src_id, "relation": "mentions", "to": emphasis_target }
                    ]
                }),
            )
            .await
            .expect("mixed engine link_many must return partial results");
        assert_eq!(
            lm_exec_mixed.structured_content["results"][0]["ok"],
            json!(true)
        );
        assert_eq!(
            lm_exec_mixed.structured_content["results"][1]["ok"],
            json!(false)
        );
        assert!(
            lm_exec_mixed
                .egress
                .class_scopes
                .iter()
                .any(|c| c.space_id == personal.scope().space_id && c.class == DocClass::UserDoc)
                && lm_exec_mixed.egress.disclosed_notes.is_empty(),
            "pg={pg}: link_many item failing inside engine.link_many must retain admitted class scope with empty disclosed_notes, got {:?}",
            lm_exec_mixed.egress
        );

        // (a) Proposal size prebound (`CreateNote` normalized carrier > 261_888 B)
        //     must fail `BudgetExceeded` BEFORE probing any link targets (0 egress).
        let prebound_body = "x".repeat(261_900);
        let (prop_prebound_err, prop_prebound_egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 98),
                prop_binding_1.clone(),
                "create_note",
                json!({
                    "project": proj_handle,
                    "title": "Prebound Proposal Envelope",
                    "body": prebound_body,
                    "links": [{ "relation": "references", "to": emphasis_target }],
                }),
            )
            .await
            .err()
            .expect("prebound oversized proposal must fail BudgetExceeded");
        assert!(
            matches!(
                prop_prebound_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "pg={pg}: prebound oversized proposal must fail BudgetExceeded, got {prop_prebound_err:?}"
        );
        assert!(
            prop_prebound_egress.is_empty(),
            "pg={pg}: prebound proposal BudgetExceeded must emit zero egress, got {prop_prebound_egress:?}"
        );

        // (b) Post-plan `CreateNote` `BudgetExceeded` (normalized carrier <= 261_888 B
        //     passes prebound, planning witnesses `emphasis_target`, then encoded
        //     `ProposedDiffEnvelopeV1` exceeds 261_888 B) MUST preserve `emphasis_target`
        //     in `egress.notes`.
        let post_plan_body = "x".repeat(261_000);
        let (prop_budget_err, prop_budget_egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 131),
                prop_binding_1.clone(),
                "create_note",
                json!({
                    "project": proj_handle,
                    "title": "Post-Plan Oversized Proposal Envelope",
                    "body": post_plan_body,
                    "links": [{ "relation": "references", "to": emphasis_target }],
                }),
            )
            .await
            .err()
            .expect("post-plan oversized proposal envelope must fail BudgetExceeded");
        assert!(
            matches!(
                prop_budget_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "pg={pg}: post-plan oversized proposal envelope must fail BudgetExceeded, got {prop_budget_err:?}"
        );
        assert!(
            prop_budget_egress
                .class_scopes
                .iter()
                .any(|c| c.space_id == personal.scope().space_id && c.class == DocClass::UserDoc)
                && prop_budget_egress.disclosed_notes.is_empty(),
            "pg={pg}: post-plan proposal BudgetExceeded must retain admitted class scope with empty disclosed_notes, got {prop_budget_egress:?}"
        );

        // (c) Untainted direct primary `create_note` is NEVER capped by the 256 KiB
        //     proposal envelope limit (both >262 KiB body and 128 duplicate long tags),
        //     and a tainted `create_note` proposal with 128 duplicate 700-CJK-char tags
        //     (raw JSON ~269 KiB, normalized carrier ~2.2 KiB) MUST succeed, as must a
        //     `create_notes` proposal containing one valid draft plus several invalid oversized drafts.
        let dup_cjk_tag = "\u{4E2D}".repeat(700);
        let dup_tags: Vec<String> = vec![dup_cjk_tag; 128];
        let direct_large = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 132),
                prop_binding_1.clone(),
                "create_note",
                json!({
                    "project": proj_handle,
                    "title": "Direct Large Primary Note",
                    "body": "y".repeat(263_000),
                    "tags": dup_tags,
                }),
            )
            .await
            .expect("untainted direct primary create_note >256 KiB must succeed");
        assert_eq!(
            direct_large.structured_content["outcome"],
            json!("created"),
            "pg={pg}: untainted primary create_note must execute directly, got {:?}",
            direct_large.structured_content
        );
        let dedup_prop = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 133),
                prop_binding_1.clone(),
                "create_note",
                json!({
                    "project": proj_handle,
                    "title": "Deduped Tags Proposal",
                    "body": "compact body",
                    "tags": dup_tags,
                }),
            )
            .await
            .expect(
                "tainted proposal with 128 duplicate long tags must succeed after normalization",
            );
        assert_eq!(
            dedup_prop.structured_content["outcome"],
            json!("approvalRequired")
        );
        let portable_limits = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 147),
                prop_binding_1.clone(),
                "create_note",
                json!({
                    "project": proj_handle,
                    "body": "Portable limits",
                    "fileName": format!("{}.MD", "é".repeat(126)),
                    "path": format!("parent/{}", "a".repeat(255)),
                }),
            )
            .await
            .expect("252-byte stem plus .md and a 255-byte folder component must fit");
        assert_eq!(
            portable_limits.structured_content["outcome"],
            json!("approvalRequired")
        );
        // Both spellings place the destination at depth 256 below the Space root.
        let relative = ["x"; 255].join("/");
        let absolute = format!("alpha-proj/{relative}");
        for (tag, tool, args) in [
            (
                148,
                "create_note",
                json!({ "project": proj_handle, "body": "Relative", "path": relative }),
            ),
            (
                149,
                "create_note",
                json!({ "project": proj_handle, "body": "Absolute", "path": absolute }),
            ),
            (
                150,
                "move_note",
                json!({ "ref": src_id, "toFolder": absolute }),
            ),
        ] {
            let result = local
                .registry
                .call_personal_tool(
                    make_w_ctx(tainted_ok_run.clone(), tag),
                    prop_binding_1.clone(),
                    tool,
                    args,
                )
                .await
                .expect("a destination at the depth limit must fit");
            assert_eq!(result.structured_content["outcome"], "approvalRequired");
        }
        let too_deep = format!("{relative}/x");
        let (error, egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 151),
                prop_binding_1.clone(),
                "create_note",
                json!({ "project": proj_handle, "body": "Too deep", "path": too_deep }),
            )
            .await
            .err()
            .expect("a project plus 256 more folders cannot be confirmed");
        assert!(matches!(
            error,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidPathComponent
        ));
        assert!(
            egress.disclosed_notes.is_empty() && !egress.folder_scopes.is_empty(),
            "post-resolution depth rejection reveals anchor depth and must emit anchor folder scope without disclosed_notes, got {egress:?}"
        );
        let batch_mixed_prop = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 134),
                prop_binding_1.clone(),
                "create_notes",
                json!({
                    "project": proj_handle,
                    "notes": [
                        { "title": "Compact Valid Draft", "body": "ok" },
                        { "title": "Invalid Huge Draft", "body": "z".repeat(265_000), "fileName": "index.md" },
                        { "title": "Long Stem", "body": "z".repeat(265_000), "fileName": "a".repeat(253) },
                        { "title": "Long Component", "body": "z".repeat(265_000), "path": "b".repeat(256) },
                        { "title": "Deep Path", "body": "z".repeat(265_000), "path": too_deep },
                    ],
                }),
            )
            .await
            .expect("invalid drafts must not consume the proposal budget for a valid sibling");
        assert_eq!(
            batch_mixed_prop.structured_content["outcome"],
            json!("approvalRequired")
        );
        let (batch_all_huge_err, batch_all_huge_egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(tainted_ok_run.clone(), 135),
                prop_binding_1.clone(),
                "create_notes",
                json!({
                    "project": proj_handle,
                    "notes": [
                        { "title": "Huge Draft 1", "body": "z".repeat(262_000) },
                        { "title": "Huge Draft 2", "body": "z".repeat(262_000) },
                    ],
                }),
            )
            .await
            .err()
            .expect("create_notes proposal where every valid draft exceeds 256 KiB must fail BudgetExceeded");
        assert!(
            matches!(
                batch_all_huge_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ) && batch_all_huge_egress.is_empty(),
            "pg={pg}: all-oversized create_notes proposal must fail BudgetExceeded with zero egress, got err={batch_all_huge_err:?} egress={batch_all_huge_egress:?}"
        );

        // (d) `InAppProvider` direct `create_note` MUST journal `create_path_suffix`
        //     so a same-key retry after `NotCommitted` preserves the original path
        //     interpretation even if a self-named subfolder is created in between.
        let proj_path = proj_handle
            .split_once('/')
            .map(|(_, slug)| slug.to_owned())
            .unwrap();
        let in_app_replay_args = json!({
            "project": proj_handle,
            "path": proj_path,
            "title": "InApp Replay Root Path",
            "body": "InApp create_path_suffix journal test",
        });
        fixture.projections.fail_next_create_note_not_committed();
        let in_app_attempt1 = local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 136),
                "create_note",
                in_app_replay_args.clone(),
            )
            .await;
        assert!(
            in_app_attempt1.is_err(),
            "pg={pg}: first InAppProvider create_note attempt must fail NotCommitted after journaling"
        );
        // Create a self-named subfolder `<proj_path>/<proj_path>` before replaying key 136.
        fixture
            .canonical
            .ensure_folder_path(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD8, 137, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0x89; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::EnsureFolderPath {
                        base: Some(proj_id.clone()),
                        path: proj_path.clone(),
                    },
                },
            )
            .await
            .unwrap();
        let in_app_attempt2 = local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 136),
                "create_note",
                in_app_replay_args,
            )
            .await
            .expect("InAppProvider same-key retry must succeed using journaled create_path_suffix");
        let in_app_note_id = NoteId::parse(
            in_app_attempt2.structured_content["noteId"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let in_app_meta = fixture
            .canonical
            .get_note_metadata(
                personal.clone(),
                GetNote {
                    note: in_app_note_id,
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            in_app_meta.parent,
            Some(proj_id.clone()),
            "pg={pg}: InAppProvider replay must preserve project-root destination even after self-named subfolder creation"
        );

        // (e) Untainted Personal-chat direct primary `create_note` must NOT call
        //     `session::resolve_project` in `needs_proposal`, so a same-key retry
        //     after renaming the primary project still succeeds via journaled
        //     `create_project` identity.
        let rename_proj_id =
            FolderId::from_bytes([0xD8, 138, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: personal.scope().clone(),
                active_epoch: personal_rec.active_epoch,
                folder_id: rename_proj_id.clone(),
                parent: Some(personal_rec.root_folder_id.clone()),
                slug: "ephemeral-rename-proj".into(),
                display_name: "Ephemeral Rename Proj".into(),
                is_project: true,
                project_slug: Some("ephemeral-rename-proj".into()),
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let rename_proj_handle = format!("{}/ephemeral-rename-proj", personal_rec.slug);
        let rename_replay_args = json!({
            "project": rename_proj_handle,
            "title": "Primary Replay After Project Rename",
            "body": "Must succeed via journaled project id even after rename_project",
        });
        fixture.projections.fail_next_create_note_not_committed();
        let rename_attempt1 = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 138),
                prop_binding_1.clone(),
                "create_note",
                rename_replay_args.clone(),
            )
            .await;
        assert!(
            rename_attempt1.is_err(),
            "pg={pg}: first personal direct create_note attempt must fail NotCommitted"
        );
        local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 139),
                "rename_project",
                json!({
                    "project": format!("{}/ephemeral-rename-proj", personal_rec.slug),
                    "displayName": "Ephemeral Renamed Proj",
                    "slug": "ephemeral-renamed-proj",
                }),
            )
            .await
            .expect("rename_project on primary project must succeed");
        let rename_attempt2 = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 138),
                prop_binding_1.clone(),
                "create_note",
                rename_replay_args,
            )
            .await
            .expect("personal direct create_note same-key retry must succeed after primary project rename");
        assert_eq!(
            rename_attempt2.structured_content["outcome"],
            json!("created")
        );

        // (e2) Combined-invalid link syntax (`*rel` + `lbl*` spanning `[[...]]`)
        //      must be rejected in pure syntax validation: `create_notes` must
        //      isolate it per-item regardless of order (never aborting the whole
        //      batch via `?`), and `link` must reject it with `InvalidPathComponent`
        //      before probing foreign vs nonexistent targets (zero taint/egress).
        let bad_link_draft = json!({
            "title": "Combined Invalid Link Draft",
            "body": "Body",
            "links": [{ "relation": "*rel", "toTitle": "lbl*" }],
        });
        for (idx, notes) in [
            (
                140u8,
                json!([
                    bad_link_draft.clone(),
                    { "title": "Valid Batch Sibling A", "body": "Valid body A" }
                ]),
            ),
            (
                141u8,
                json!([
                    { "title": "Valid Batch Sibling B", "body": "Valid body B" },
                    bad_link_draft
                ]),
            ),
        ] {
            let batch_res = local
                .registry
                .call_personal_tool_with_egress_for_test(
                    make_w_ctx(witness_auth.clone(), idx),
                    prop_binding_1.clone(),
                    "create_notes",
                    json!({
                        "project": format!("{}/ephemeral-renamed-proj", personal_rec.slug),
                        "notes": notes,
                    }),
                )
                .await
                .expect("create_notes must isolate combined-invalid link item regardless of order");
            let items = batch_res.structured_content["results"]
                .as_array()
                .expect("create_notes results array");
            assert_eq!(items.len(), 2);
            let ok_count = items.iter().filter(|r| r["ok"] == json!(true)).count();
            let err_count = items.iter().filter(|r| r["ok"] == json!(false)).count();
            assert_eq!(
                (ok_count, err_count),
                (1, 1),
                "pg={pg}: create_notes must create valid sibling and isolate combined-invalid link item: {items:?}"
            );
        }
        let missing_note_id =
            NoteId::from_bytes([0xD8, 142, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
        for (idx, target_from) in [(142u8, shared_user_note.clone()), (143u8, missing_note_id)] {
            let link_auth = witness_auth.with_staged_taint();
            let (link_err, link_egress) = *local
                .registry
                .call_personal_tool_with_egress_for_test(
                    make_w_ctx(link_auth.clone(), idx),
                    prop_binding_1.clone(),
                    "link",
                    json!({
                        "from": target_from,
                        "relation": "*rel",
                        "toTitle": "lbl*",
                    }),
                )
                .await
                .err()
                .expect("combined-invalid link syntax must fail InvalidPathComponent");
            assert!(
                matches!(
                    link_err,
                    PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                        if diagnostic.reason == ValidationReason::InvalidPathComponent
                ),
                "pg={pg}: combined-invalid link syntax must fail InvalidPathComponent before target lookup, got {link_err:?}"
            );
            assert!(
                !link_auth.taint().has_external_read() && link_egress.is_empty(),
                "pg={pg}: combined-invalid link must not taint or emit egress"
            );
        }

        // (e3) Untainted Personal-chat direct `delete_note` and `link` must
        //      survive same-key replay after the note is trashed (`needs_proposal`
        //      consults the caller's own committed `note_route` / `link-route`
        //      journal when `locate_note_preflight` returns `ResourceNotFound`).
        let replay_target_created = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 144),
                prop_binding_1.clone(),
                "create_note",
                json!({
                    "project": format!("{}/ephemeral-renamed-proj", personal_rec.slug),
                    "title": "Personal Delete And Link Replay Target",
                    "body": "Body before link and trash",
                }),
            )
            .await
            .expect("create target note for personal delete/link replay");
        let replay_target_id = NoteId::parse(
            replay_target_created.structured_content["noteId"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let link_args = json!({
            "from": replay_target_id,
            "relation": "relates_to",
            "toTitle": "Replay Target Anchor",
        });
        let link_first = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 145),
                prop_binding_1.clone(),
                "link",
                link_args.clone(),
            )
            .await
            .expect("initial personal direct link must succeed");
        let del_args = json!({ "ref": replay_target_id });
        let del_first = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 146),
                prop_binding_1.clone(),
                "delete_note",
                del_args.clone(),
            )
            .await
            .expect("initial personal direct delete_note must succeed");
        assert_eq!(del_first.structured_content["outcome"], json!("trashed"));
        let del_replay = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 146),
                prop_binding_1.clone(),
                "delete_note",
                del_args,
            )
            .await
            .expect("same-key replay of personal direct delete_note must succeed after trash");
        assert_eq!(del_replay.structured_content["outcome"], json!("trashed"));
        assert!(link_first.structured_content["versionToken"].is_string());
        let link_replay = local
            .registry
            .call_personal_tool_with_egress_for_test(
                make_w_ctx(witness_auth.clone(), 145),
                prop_binding_1.clone(),
                "link",
                link_args,
            )
            .await
            .expect("same-key replay of personal direct link must succeed after note trash");
        assert_eq!(link_replay.structured_content["ok"], json!(true));

        // (f2) `project_root`-pinned secondary foreign Space is stripped by
        //      `for_in_app_provider` before catalog access (`ResourceNotFound`,
        //      zero taint, NO `space_projects` witness), whereas an unpinned
        //      consented foreign Space miss crosses into `catalog.project_by_slug`,
        //      commits external read taint, and emits `space_projects` witness.
        let mut pinned_foreign_grants = human.auth().spaces().clone();
        pinned_foreign_grants
            .get_mut(&consented_shared.history.space_id)
            .unwrap()
            .project_root = Some(shared_proj.clone());
        let pinned_foreign_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD5, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                pinned_foreign_grants,
            )
            .unwrap();
        let (miss_err, miss_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(pinned_foreign_auth.clone(), 81),
                "list_notes",
                json!({
                    "project": format!("{}/nonexistent-pinned-proj", consented_shared.slug)
                }),
            )
            .await
            .err()
            .expect("project_root-pinned foreign project miss must fail ResourceNotFound");
        assert!(
            matches!(miss_err, PortError::Domain(DomainError::ResourceNotFound)),
            "pg={pg}: expected ResourceNotFound on pinned foreign miss, got {miss_err:?}"
        );
        assert!(
            !pinned_foreign_auth.taint().is_tainted(),
            "pg={pg}: pinned secondary foreign Space denied pre-catalog must stay untainted"
        );
        assert!(
            miss_egress.folder_scopes.is_empty() && miss_egress.is_empty(),
            "pg={pg}: project_root-pinned foreign miss must NOT emit foreign folder_scopes, got {:?}",
            miss_egress
        );
        let unpinned_foreign_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD5, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 12]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let (unpinned_err, unpinned_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(unpinned_foreign_auth.clone(), 83),
                "list_notes",
                json!({
                    "project": format!("{}/nonexistent-unpinned-proj", consented_shared.slug)
                }),
            )
            .await
            .err()
            .expect("unpinned foreign project miss must fail ResourceNotFound");
        assert!(
            matches!(
                unpinned_err,
                PortError::Domain(DomainError::ResourceNotFound)
            ),
            "pg={pg}: expected ResourceNotFound on unpinned foreign miss, got {unpinned_err:?}"
        );
        assert!(
            unpinned_foreign_auth.taint().has_external_read(),
            "pg={pg}: unpinned foreign project miss must commit external read taint"
        );
        assert!(
            unpinned_egress
                .folder_scopes
                .contains(&notarium_core::ports::FolderEgressScope {
                    space_id: consented_shared.history.space_id.clone(),
                    project: None,
                }),
            "pg={pg}: unpinned foreign project miss must record Space-wide folder_scopes, got {:?}",
            unpinned_egress
        );

        // (f3) Primary `remember_about_user` hitting `SpaceReadOnly` on a
        //      Viewer Personal Space leaves empty error egress.
        let mut viewer_personal_grants = human.auth().spaces().clone();
        let pg_grant = viewer_personal_grants
            .get_mut(&personal.scope().space_id)
            .unwrap();
        pg_grant.role = SpaceRole::Viewer;
        pg_grant.write_classes.clear();
        let viewer_personal_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD5, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 11]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                viewer_personal_grants,
            )
            .unwrap();
        let (mem_ro_err, mem_ro_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(viewer_personal_auth, 82),
                "remember_about_user",
                json!({ "observation": "viewer space read only witness" }),
            )
            .await
            .err()
            .expect("Viewer Personal remember_about_user must fail SpaceReadOnly");
        assert!(
            matches!(mem_ro_err, PortError::Domain(DomainError::SpaceReadOnly)),
            "pg={pg}: expected SpaceReadOnly on Viewer remember_about_user, got {mem_ro_err:?}"
        );
        assert!(
            mem_ro_egress.is_empty(),
            "pg={pg}: primary remember_about_user SpaceReadOnly must leave empty error egress, got {mem_ro_egress:?}"
        );
        emphasis_target
    }
}

#[inline(never)]
async fn exercise_authored_link_sec7_f4(env: &AuthoredLinkEnv<'_>) -> NoteId {
    let AuthoredLinkEnv {
        pg,
        fixture,
        human,
        actor,
        personal,
        local,
        consented_shared,
        shared_proj,
        ..
    } = *env;
    let make_w_ctx = |auth: EngineAuthContext, tag: u8| authored_link_w_ctx(local, auth, tag);
    {
        // (f4) `whoami` and `get_my_projects` transient errors roll back
        //      pre-error witnesses deterministically (always failing on the
        //      lexicographically second Space so at least one prior Space
        //      disclosure succeeds first), while foreign domain `BudgetExceeded`
        //      errors retain prior witnesses and emit the failing foreign
        //      Space witness + external taint; `list_abilities` transient errors
        //      on a consented foreign Space roll back both egress and taint.
        struct TransientFailCatalog {
            inner: Arc<dyn notarium_core::ports::ControlCatalogPort>,
            fail_space: SpaceId,
            succeeded_disclosures: Arc<std::sync::atomic::AtomicUsize>,
            domain_budget_error: bool,
            fail_abilities_space: Option<SpaceId>,
            fail_space_lookup_after: Option<(SpaceId, usize, Arc<std::sync::atomic::AtomicUsize>)>,
        }
        impl notarium_core::ports::ControlCatalogPort for TransientFailCatalog {
            fn disclosure(
                &self,
                ctx: AccountContext,
                source: notarium_core::ports::CatalogDisclosure,
            ) -> notarium_core::ports::PortFuture<
                '_,
                notarium_core::classes::CanonicalMetadataContent,
            > {
                let target_space = match &source {
                    notarium_core::ports::CatalogDisclosure::Space(h)
                    | notarium_core::ports::CatalogDisclosure::SpaceProjects(h) => &h.space_id,
                    notarium_core::ports::CatalogDisclosure::Folder(f) => &f.space_id,
                };
                if target_space == &self.fail_space {
                    let domain_budget_error = self.domain_budget_error;
                    return Box::pin(async move {
                        if domain_budget_error {
                            Err(PortError::Domain(DomainError::validation(
                                ValidationReason::BudgetExceeded,
                            )))
                        } else {
                            Err(PortError::Unavailable(
                                notarium_core::error::OperationalFailure::new(
                                    ContentDigest::from_bytes([0xFA; 32]),
                                    notarium_core::error::CommitEffect::NotCommitted,
                                    notarium_core::error::RetryAdvice::Never,
                                    false,
                                )
                                .unwrap(),
                            ))
                        }
                    });
                }
                let counter = Arc::clone(&self.succeeded_disclosures);
                let fut = self.inner.disclosure(ctx, source);
                Box::pin(async move {
                    let res = fut.await?;
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(res)
                })
            }
            fn space(
                &self,
                budget: CallBudget,
                space: SpaceId,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogSpace>
            {
                if let Some((ref target, threshold, ref counter)) = self.fail_space_lookup_after
                    && target == &space
                {
                    let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if n == threshold {
                        let domain_budget_error = self.domain_budget_error;
                        return Box::pin(async move {
                            if domain_budget_error {
                                Err(PortError::Domain(DomainError::validation(
                                    ValidationReason::BudgetExceeded,
                                )))
                            } else {
                                Err(PortError::Unavailable(
                                    notarium_core::error::OperationalFailure::new(
                                        ContentDigest::from_bytes([0xFD; 32]),
                                        notarium_core::error::CommitEffect::NotCommitted,
                                        notarium_core::error::RetryAdvice::Never,
                                        false,
                                    )
                                    .unwrap(),
                                ))
                            }
                        });
                    }
                }
                self.inner.space(budget, space)
            }
            fn agent_run_has_head(
                &self,
                budget: CallBudget,
                space: SpaceId,
                run: AgentRunId,
            ) -> notarium_core::ports::PortFuture<'_, bool> {
                self.inner.agent_run_has_head(budget, space, run)
            }
            fn projects(
                &self,
                ctx: SpaceContext,
                visibility: notarium_core::ports::ProjectVisibility,
                page: ControlPageRequest,
            ) -> notarium_core::ports::PortFuture<
                '_,
                notarium_core::ports::ControlPage<notarium_core::ports::ProjectInfo>,
            > {
                if ctx.scope().space_id == self.fail_space {
                    return Box::pin(async {
                        Err(PortError::Unavailable(
                            notarium_core::error::OperationalFailure::new(
                                ContentDigest::from_bytes([0xFB; 32]),
                                notarium_core::error::CommitEffect::NotCommitted,
                                notarium_core::error::RetryAdvice::Never,
                                false,
                            )
                            .unwrap(),
                        ))
                    });
                }
                self.inner.projects(ctx, visibility, page)
            }
            fn project(
                &self,
                ctx: SpaceContext,
                folder: notarium_core::model::FolderRef,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ProjectInfo>
            {
                self.inner.project(ctx, folder)
            }
            fn root_project(
                &self,
                ctx: SpaceContext,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ProjectInfo>
            {
                self.inner.root_project(ctx)
            }
            fn project_by_slug(
                &self,
                ctx: SpaceContext,
                slug: String,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ProjectInfo>
            {
                self.inner.project_by_slug(ctx, slug)
            }
            fn list_space_abilities(
                &self,
                ctx: SpaceContext,
                project: Option<FolderId>,
            ) -> notarium_core::ports::PortFuture<
                '_,
                Vec<notarium_core::ports::catalog::AbilitySummary>,
            > {
                if self
                    .fail_abilities_space
                    .as_ref()
                    .is_some_and(|s| s == &ctx.scope().space_id)
                {
                    return Box::pin(async {
                        Err(PortError::Unavailable(
                            notarium_core::error::OperationalFailure::new(
                                ContentDigest::from_bytes([0xFC; 32]),
                                notarium_core::error::CommitEffect::NotCommitted,
                                notarium_core::error::RetryAdvice::Never,
                                false,
                            )
                            .unwrap(),
                        ))
                    });
                }
                self.inner.list_space_abilities(ctx, project)
            }
            fn ability_summary(
                &self,
                ctx: AccountContext,
                identity: notarium_core::ports::AbilityIdentity,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::catalog::AbilitySummary>
            {
                self.inner.ability_summary(ctx, identity)
            }
            fn pin_schedule_abilities_checked(
                &self,
                ctx: AccountContext,
                abilities: Vec<notarium_core::ports::AbilityRef>,
                muted: BTreeSet<notarium_core::ports::AbilityIdentity>,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ScheduleAbilityPin>
            {
                self.inner
                    .pin_schedule_abilities_checked(ctx, abilities, muted)
            }
            fn note(
                &self,
                ctx: AccountContext,
                note: NoteRef,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogNote>
            {
                self.inner.note(ctx, note)
            }
            fn visible_notes_batch(
                &self,
                ctx: AccountContext,
                notes: Vec<NoteRef>,
            ) -> notarium_core::ports::PortFuture<'_, BTreeSet<NoteRef>> {
                self.inner.visible_notes_batch(ctx, notes)
            }
            fn locate_notes(
                &self,
                ctx: AccountContext,
                note: NoteId,
            ) -> notarium_core::ports::PortFuture<'_, Vec<notarium_core::ports::CatalogNote>>
            {
                self.inner.locate_notes(ctx, note)
            }
            fn folder(
                &self,
                ctx: AccountContext,
                folder: notarium_core::model::FolderRef,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogFolder>
            {
                self.inner.folder(ctx, folder)
            }
            fn visible_folders_batch(
                &self,
                ctx: AccountContext,
                folders: Vec<notarium_core::model::FolderRef>,
            ) -> notarium_core::ports::PortFuture<'_, BTreeSet<notarium_core::model::FolderRef>>
            {
                self.inner.visible_folders_batch(ctx, folders)
            }
            fn authorize_folder_subtree_write(
                &self,
                ctx: SpaceContext,
                folder: FolderId,
                check: notarium_core::ports::FolderWriteCheck,
            ) -> notarium_core::ports::PortFuture<'_, bool> {
                self.inner
                    .authorize_folder_subtree_write(ctx, folder, check)
            }
            fn ensure_space(
                &self,
                budget: CallBudget,
                spec: notarium_core::ports::EnsureCatalogSpace,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogSpace>
            {
                self.inner.ensure_space(budget, spec)
            }
            fn change_lifecycle(
                &self,
                budget: CallBudget,
                identity: notarium_core::receipt::AccountCommandIdentity,
                scope: notarium_core::model::HistoryScope,
                lifecycle: notarium_core::auth::SpaceLifecycle,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogSpace>
            {
                self.inner
                    .change_lifecycle(budget, identity, scope, lifecycle)
            }
            fn inspect_memory_target(
                &self,
                ctx: AccountContext,
                target: notarium_core::ports::MemoryTarget,
                category: String,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::MemoryTargetSnapshot>
            {
                self.inner.inspect_memory_target(ctx, target, category)
            }
        }
        let deterministic_fail_space = std::cmp::max(
            personal.scope().space_id.clone(),
            consented_shared.history.space_id.clone(),
        );
        let succeeded_disclosures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transient_registry = ToolRegistry::new(
            Arc::new(ControlPlane::new(local.provider.clone())),
            Arc::new(TransientFailCatalog {
                inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
                    fixture.canonical.clone(),
                ))),
                fail_space: deterministic_fail_space,
                succeeded_disclosures: Arc::clone(&succeeded_disclosures),
                domain_budget_error: false,
                fail_abilities_space: Some(consented_shared.history.space_id.clone()),
                fail_space_lookup_after: None,
            }),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            fixture.control.clone(),
        );
        for (tag, tool) in [(90u8, "whoami"), (91u8, "get_my_projects")] {
            succeeded_disclosures.store(0, std::sync::atomic::Ordering::SeqCst);
            let run_auth = human
                .auth()
                .for_agent_run(
                    AgentRunId::from_bytes([0xD5, 9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                    personal.scope().space_id.clone(),
                    ChatAudience::Personal,
                    human.auth().spaces().clone(),
                )
                .unwrap();
            let (t_err, t_egress) = *transient_registry
                .call_tool_with_egress_for_test(make_w_ctx(run_auth.clone(), tag), tool, json!({}))
                .await
                .err()
                .expect("transient catalog failure must return error");
            assert!(
                matches!(t_err, PortError::Unavailable(_)),
                "pg={pg}: {tool} transient failure must return Unavailable, got {t_err:?}"
            );
            assert!(
                succeeded_disclosures.load(std::sync::atomic::Ordering::SeqCst) >= 1,
                "pg={pg}: {tool} rollback test must observe at least 1 succeeded disclosure before injecting Unavailable"
            );
            assert!(
                t_egress.is_empty(),
                "pg={pg}: {tool} transient error must roll back pre-error egress, got {t_egress:?}"
            );
            assert!(
                !run_auth.taint().has_external_read(),
                "pg={pg}: {tool} transient error must not commit external taint"
            );
        }

        // Foreign `list_abilities` transient error must roll back egress AND
        // avoid prematurely committing `TAINT_EXTERNAL_SPACE`.
        let ab_transient_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD5, 9, 92, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let (ab_t_err, ab_t_egress) = *transient_registry
            .call_tool_with_egress_for_test(
                make_w_ctx(ab_transient_auth.clone(), 92),
                "list_abilities",
                json!({ "space": consented_shared.slug }),
            )
            .await
            .err()
            .expect("foreign list_abilities transient failure must return error");
        assert!(
            matches!(ab_t_err, PortError::Unavailable(_)),
            "pg={pg}: foreign list_abilities transient failure must return Unavailable, got {ab_t_err:?}"
        );
        assert!(
            ab_t_egress.is_empty(),
            "pg={pg}: foreign list_abilities transient error must roll back all egress (including skill_spaces), got {ab_t_egress:?}"
        );
        assert!(
            !ab_transient_auth.taint().has_external_read(),
            "pg={pg}: foreign list_abilities transient error must not commit external taint"
        );

        // Foreign domain `BudgetExceeded` from `catalog.disclosure` in `whoami`
        // and `get_my_projects` must emit the foreign Space witness + external taint.
        let budget_fail_registry = ToolRegistry::new(
            Arc::new(ControlPlane::new(local.provider.clone())),
            Arc::new(TransientFailCatalog {
                inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
                    fixture.canonical.clone(),
                ))),
                fail_space: consented_shared.history.space_id.clone(),
                succeeded_disclosures: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                domain_budget_error: true,
                fail_abilities_space: None,
                fail_space_lookup_after: None,
            }),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            fixture.control.clone(),
        );
        for (tag, tool, expect_projects) in
            [(93u8, "whoami", false), (94u8, "get_my_projects", true)]
        {
            let b_auth = human
                .auth()
                .for_agent_run(
                    AgentRunId::from_bytes([0xD5, 9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                    personal.scope().space_id.clone(),
                    ChatAudience::Personal,
                    human.auth().spaces().clone(),
                )
                .unwrap();
            let (b_err, b_egress) = *budget_fail_registry
                .call_tool_with_egress_for_test(make_w_ctx(b_auth.clone(), tag), tool, json!({}))
                .await
                .err()
                .expect("foreign disclosure BudgetExceeded must fail");
            assert!(
                matches!(
                    b_err,
                    PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                        if diagnostic.reason == ValidationReason::BudgetExceeded
                ),
                "pg={pg}: {tool} foreign disclosure BudgetExceeded expected, got {b_err:?}"
            );
            assert!(
                b_auth.taint().has_external_read(),
                "pg={pg}: {tool} foreign disclosure BudgetExceeded must commit external taint"
            );
            let _ = expect_projects;
            assert!(
                b_egress
                    .folder_scopes
                    .contains(&notarium_core::ports::FolderEgressScope {
                        space_id: consented_shared.history.space_id.clone(),
                        project: None,
                    })
                    && b_egress
                        .folder_scopes
                        .contains(&notarium_core::ports::FolderEgressScope {
                            space_id: personal.scope().space_id.clone(),
                            project: None,
                        }),
                "pg={pg}: {tool} foreign BudgetExceeded must retain primary and foreign Space folder_scopes, got {b_egress:?}"
            );
        }

        // Foreign `search` and page-1 `list_notes` transient errors must roll back
        // egress AND avoid committing external taint; foreign `search` domain
        // `BudgetExceeded` retains the project witness alongside Space metadata and taint.
        let foreign_proj_handle = format!("{}/shared-ep-proj", consented_shared.slug);
        let foreign_transient_registry = ToolRegistry::new(
            Arc::new(ControlPlane::new(local.provider.clone())),
            Arc::new(TransientFailCatalog {
                inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
                    fixture.canonical.clone(),
                ))),
                fail_space: consented_shared.history.space_id.clone(),
                succeeded_disclosures: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                domain_budget_error: false,
                fail_abilities_space: None,
                fail_space_lookup_after: None,
            }),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            fixture.control.clone(),
        );
        for (tag, tool, args) in [
            (
                99u8,
                "search",
                json!({ "query": "shared", "project": foreign_proj_handle }),
            ),
            (
                100u8,
                "list_notes",
                json!({ "project": foreign_proj_handle }),
            ),
        ] {
            let ft_auth = human
                .auth()
                .for_agent_run(
                    AgentRunId::from_bytes([0xD5, 9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                    personal.scope().space_id.clone(),
                    ChatAudience::Personal,
                    human.auth().spaces().clone(),
                )
                .unwrap();
            let (ft_err, ft_egress) = *foreign_transient_registry
                .call_tool_with_egress_for_test(make_w_ctx(ft_auth.clone(), tag), tool, args)
                .await
                .err()
                .expect("foreign transient failure must return error");
            assert!(
                matches!(ft_err, PortError::Unavailable(_)),
                "pg={pg}: foreign {tool} transient failure must return Unavailable, got {ft_err:?}"
            );
            assert!(
                ft_egress.is_empty(),
                "pg={pg}: foreign {tool} transient failure must roll back all egress, got {ft_egress:?}"
            );
            assert!(
                !ft_auth.taint().has_external_read(),
                "pg={pg}: foreign {tool} transient failure must not commit external taint"
            );
        }
        let search_budget_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xD5, 9, 101, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        // Fail after the project disclosure so the exact witness is already staged.
        *fixture.projections.fail_next_search.lock().unwrap() =
            Some(DomainError::validation(ValidationReason::BudgetExceeded));
        let (sb_err, sb_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(search_budget_auth.clone(), 101),
                "search",
                json!({ "query": "shared", "project": foreign_proj_handle }),
            )
            .await
            .err()
            .expect("foreign search domain BudgetExceeded must fail");
        assert!(
            matches!(
                sb_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "pg={pg}: foreign search domain BudgetExceeded expected, got {sb_err:?}"
        );
        assert!(
            search_budget_auth.taint().has_external_read(),
            "pg={pg}: foreign search domain BudgetExceeded must commit external taint"
        );
        assert!(
            sb_egress
                .folder_scopes
                .contains(&notarium_core::ports::FolderEgressScope {
                    space_id: consented_shared.history.space_id.clone(),
                    project: Some(shared_proj.clone()),
                })
                && sb_egress.disclosed_notes.is_empty(),
            "pg={pg}: foreign search domain BudgetExceeded must retain the project folder scope with empty disclosed_notes, got {sb_egress:?}"
        );

        let (invalid, egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                make_w_ctx(search_budget_auth, 105),
                "search",
                json!({"query":"word ".repeat(65), "project":foreign_proj_handle}),
            )
            .await
            .err()
            .expect("search term limit");
        assert_eq!(
            invalid,
            PortError::Domain(DomainError::validation(ValidationReason::InvalidQuery))
        );
        assert!(
            egress
                .folder_scopes
                .contains(&notarium_core::ports::FolderEgressScope {
                    space_id: consented_shared.history.space_id.clone(),
                    project: Some(shared_proj.clone()),
                })
        );

        // Foreign `get_note` post-body failure (`readable_space` after `corpus::note_document`):
        // transient `Unavailable` must leave empty egress + clean caller taint;
        // domain `BudgetExceeded` must retain the read target alongside Space metadata and taint.
        let foreign_note_id =
            NoteId::from_bytes([0xD5, 9, 102, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_note(
                SpaceContext::new(
                    human.auth().clone(),
                    consented_shared.history.clone(),
                    budget(),
                )
                .unwrap(),
                Mutation {
                    identity: CommandIdentity {
                        scope: consented_shared.history.clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, 9, 102, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                        ]),
                        hash: ContentDigest::from_bytes([0xDE; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::CreateNote {
                        note: foreign_note_id.clone(),
                        parent: Some(shared_proj.clone()),
                        slug: "foreign-get-note-rollback".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Foreign Rollback\n\nBody text.\n".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        for (tag, is_domain) in [(102u8, false), (103u8, true)] {
            let space_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let gn_registry = ToolRegistry::new(
                Arc::new(ControlPlane::new(local.provider.clone())),
                Arc::new(TransientFailCatalog {
                    inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
                        fixture.canonical.clone(),
                    ))),
                    fail_space: SpaceId::from_bytes([0xFE; 16]),
                    succeeded_disclosures: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    domain_budget_error: is_domain,
                    fail_abilities_space: None,
                    fail_space_lookup_after: Some((
                        consented_shared.history.space_id.clone(),
                        1,
                        Arc::clone(&space_calls),
                    )),
                }),
                Arc::new(TestEngine(
                    fixture.canonical.clone(),
                    fixture.projections.clone(),
                )),
                fixture.control.clone(),
            );
            let gn_auth = human
                .auth()
                .for_agent_run(
                    AgentRunId::from_bytes([0xD5, 9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]),
                    personal.scope().space_id.clone(),
                    ChatAudience::Personal,
                    human.auth().spaces().clone(),
                )
                .unwrap();
            let (gn_err, gn_egress) = *gn_registry
                .call_tool_with_egress_for_test(
                    make_w_ctx(gn_auth.clone(), tag),
                    "get_note",
                    json!({ "ref": foreign_note_id }),
                )
                .await
                .err()
                .expect("foreign get_note post-body injected failure must fail");
            assert!(
                space_calls.load(std::sync::atomic::Ordering::SeqCst) >= 2,
                "pg={pg}: get_note test must hit post-body readable_space after preflight space lookup"
            );
            if is_domain {
                assert!(
                    matches!(
                        gn_err,
                        PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                            if diagnostic.reason == ValidationReason::BudgetExceeded
                    ),
                    "pg={pg}: expected BudgetExceeded on foreign get_note post-body domain failure, got {gn_err:?}"
                );
                assert!(
                    gn_auth.taint().has_external_read(),
                    "pg={pg}: foreign get_note post-body domain error must commit external taint"
                );
                assert!(
                    gn_egress.class_scopes.iter().any(|c| {
                        c.space_id == consented_shared.history.space_id
                            && c.class == DocClass::UserDoc
                    }) && gn_egress.disclosed_notes.is_empty(),
                    "pg={pg}: foreign get_note post-body domain error must preserve UserDoc class scope with empty disclosed_notes, got {gn_egress:?}"
                );
            } else {
                assert!(
                    matches!(gn_err, PortError::Unavailable(_)),
                    "pg={pg}: expected Unavailable on foreign get_note post-body transient failure, got {gn_err:?}"
                );
                assert!(
                    !gn_auth.taint().has_external_read(),
                    "pg={pg}: foreign get_note post-body transient error must not commit external taint"
                );
                assert!(
                    gn_egress.is_empty(),
                    "pg={pg}: foreign get_note post-body transient error must roll back all egress, got {gn_egress:?}"
                );
            }
        }
        foreign_note_id
    }
}

#[inline(never)]
async fn exercise_authored_link_sec7_f5(env: &AuthoredLinkEnv<'_>) {
    let AuthoredLinkEnv {
        pg,
        fixture,
        actor,
        personal,
        listener,
        local,
        ..
    } = *env;
    {
        // (f5) Live `AgentRunSupervisor::enqueue_input` active-run handoff
        //      isolates ambient caller taint on replay and merges only
        //      canonical `branch.thread.taint_mask`:
        //      - clean active run + ambient-tainted replay -> reply stays `0`
        //      - `TAINT_SECRET_CONTENT`-only active run + ambient
        //        `TAINT_EXTERNAL_SPACE` replay -> reply stays `TAINT_SECRET_CONTENT`
        //        (never fabricating `TAINT_EXTERNAL_SPACE`).
        let clean_submit_thread =
            ChatThreadId::from_bytes([0xD5, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let tainted_submit_thread =
            ChatThreadId::from_bytes([0xD5, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        for (idx, (tid, title)) in [
            (&clean_submit_thread, "Clean Submit Thread"),
            (&tainted_submit_thread, "Tainted Submit Thread"),
        ]
        .into_iter()
        .enumerate()
        {
            fixture
                .canonical
                .create_chat(
                    personal.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: personal.scope().clone(),
                            actor: actor.clone(),
                            key: CommandKey::from_bytes([
                                0xD5, 10, idx as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                            ]),
                            hash: ContentDigest::from_bytes([0xDA + idx as u8; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: CreateChat {
                            thread: tid.clone(),
                            kind: ChatThreadKind::Personal,
                            owner: actor.clone(),
                            project_folder: None,
                            title: title.into(),
                        },
                    },
                )
                .await
                .unwrap();
        }
        let submit_owner = fresh_human(fixture).await;
        let secret_only_mask = notarium_core::auth::TAINT_SECRET_CONTENT;
        let secret_seed_auth = fresh_human(fixture).await.auth().clone();
        secret_seed_auth.taint().mark_bits(secret_only_mask);
        let seeded = fixture
            .canonical
            .append_chat(
                SpaceContext::new(secret_seed_auth, personal.scope().clone(), budget()).unwrap(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xD5, 10, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xDC; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: tainted_submit_thread.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("secret-only seed entry".into()),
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
        let submit_supervisor = AgentRunSupervisor::new_local(
            local.registry.clone(),
            fixture.revocations.clone(),
            ExclusiveDataRoot::attest_open_writer(),
        );
        let submit_options = ChatRunOptions {
            provider: Some(local.resource.id.clone()),
            model: Some(local.model.clone()),
            role: None,
            limits: Default::default(),
        };
        let clean_input = SubmitUserChatInput {
            identity: CommandIdentity {
                scope: personal.scope().clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes([0xD5, 10, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                hash: ContentDigest::from_bytes([0xDD; 32]),
            },
            id: PendingInputId::from_bytes([0xD5, 10, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
            thread: clean_submit_thread.clone(),
            expected_leaf: ThreadEntrySeq::ZERO,
            body: "clean active-run handoff input".into(),
            mentions_agent: true,
        };
        fixture
            .projections
            .fail_chat_submit_unknown_then_not_committed();
        let clean_lost = submit_supervisor
            .enqueue_input(
                submit_owner.clone(),
                clean_input.clone(),
                submit_options.clone(),
            )
            .await;
        assert!(
            clean_lost.is_err(),
            "pg={pg}: first clean submit with lost ack must return Unknown error"
        );
        let _clean_started = submit_supervisor
            .start(
                submit_owner.clone(),
                StartChatRun {
                    scope: personal.scope().clone(),
                    thread: clean_submit_thread.clone(),
                    expected_leaf: ThreadEntrySeq::new(1).unwrap(),
                    options: submit_options.clone(),
                },
            )
            .await
            .expect("start active run on clean_submit_thread");
        let (mut clean_wire, _) = timeout(Duration::from_secs(10), read_request(listener))
            .await
            .unwrap();
        let ambient_tainted_human = fresh_human(fixture).await.auth().clone();
        ambient_tainted_human.taint().mark_bits(
            notarium_core::auth::TAINT_EXTERNAL_SPACE | notarium_core::auth::TAINT_SECRET_CONTENT,
        );
        let clean_replay = submit_supervisor
            .enqueue_input(
                AccountContext::new(ambient_tainted_human, budget()),
                clean_input,
                submit_options.clone(),
            )
            .await
            .expect("replay clean input while active run is live must succeed");
        assert!(matches!(
            clean_replay.outcome,
            SubmitUserChatOutcome::Appended(_)
        ));
        send_ollama(
            &mut clean_wire,
            json!({"role":"assistant","content":"Clean handoff reply."}),
            "stop",
        )
        .await;
        drop(clean_wire);
        timeout(Duration::from_secs(15), async {
            while submit_supervisor.active_task_count() > 0 {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let clean_reader = fresh_human(fixture).await.auth().clone();
        let clean_branch = fixture
            .canonical
            .read_chat(
                SpaceContext::new(clean_reader.clone(), personal.scope().clone(), budget())
                    .unwrap(),
                ChatRead {
                    thread: clean_submit_thread.clone(),
                    leaf: ThreadEntrySeq::ZERO,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(10).unwrap(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            clean_branch.thread.taint_mask, 0,
            "pg={pg}: ambient-tainted replay against active clean run must keep thread taint_mask == 0"
        );
        assert_eq!(
            clean_reader.taint().bits(),
            0,
            "pg={pg}: reading clean thread after ambient-tainted replay must stay untainted"
        );

        let secret_input = SubmitUserChatInput {
            identity: CommandIdentity {
                scope: personal.scope().clone(),
                actor: actor.clone(),
                key: CommandKey::from_bytes([0xD5, 10, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                hash: ContentDigest::from_bytes([0xDE; 32]),
            },
            id: PendingInputId::from_bytes([0xD5, 10, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
            thread: tainted_submit_thread.clone(),
            expected_leaf: seeded.value.seq,
            body: "secret-only active-run handoff input".into(),
            mentions_agent: true,
        };
        fixture
            .projections
            .fail_chat_submit_unknown_then_not_committed();
        let secret_lost = submit_supervisor
            .enqueue_input(
                fresh_human(fixture).await,
                secret_input.clone(),
                submit_options.clone(),
            )
            .await;
        assert!(
            secret_lost.is_err(),
            "pg={pg}: first secret-thread submit with lost ack must return Unknown error"
        );
        let secret_leaf = ThreadEntrySeq::new(seeded.value.seq.get() + 1).unwrap();
        let _secret_started = submit_supervisor
            .start(
                fresh_human(fixture).await,
                StartChatRun {
                    scope: personal.scope().clone(),
                    thread: tainted_submit_thread.clone(),
                    expected_leaf: secret_leaf,
                    options: submit_options.clone(),
                },
            )
            .await
            .expect("start active run on tainted_submit_thread");
        let (mut secret_wire, _) = timeout(Duration::from_secs(10), read_request(listener))
            .await
            .unwrap();
        let ambient_ext_human = fresh_human(fixture).await.auth().clone();
        ambient_ext_human
            .taint()
            .mark_bits(notarium_core::auth::TAINT_EXTERNAL_SPACE);
        let secret_replay = submit_supervisor
            .enqueue_input(
                AccountContext::new(ambient_ext_human, budget()),
                secret_input,
                submit_options,
            )
            .await
            .expect("replay secret-tainted input while active run is live must succeed");
        assert!(matches!(
            secret_replay.outcome,
            SubmitUserChatOutcome::Appended(_)
        ));
        send_ollama(
            &mut secret_wire,
            json!({"role":"assistant","content":"Secret-only handoff reply."}),
            "stop",
        )
        .await;
        drop(secret_wire);
        timeout(Duration::from_secs(15), async {
            while submit_supervisor.active_task_count() > 0 {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let tainted_reader = fresh_human(fixture).await.auth().clone();
        let tainted_branch = fixture
            .canonical
            .read_chat(
                SpaceContext::new(tainted_reader.clone(), personal.scope().clone(), budget())
                    .unwrap(),
                ChatRead {
                    thread: tainted_submit_thread.clone(),
                    leaf: ThreadEntrySeq::ZERO,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(10).unwrap(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            tainted_branch.thread.taint_mask, secret_only_mask,
            "pg={pg}: active-run handoff must preserve canonical TAINT_SECRET_CONTENT without merging ambient TAINT_EXTERNAL_SPACE"
        );
        assert_eq!(
            tainted_reader.taint().bits(),
            secret_only_mask,
            "pg={pg}: reading secret-tainted thread must propagate exact canonical TAINT_SECRET_CONTENT"
        );
        submit_supervisor.shutdown();
    }
}

#[inline(never)]
async fn exercise_authored_link_post_narrowing_and_incarnation(env: &AuthoredLinkEnv<'_>) {
    let AuthoredLinkEnv {
        pg,
        fixture,
        human,
        actor,
        personal,
        local,
        consented_shared,
        shared_user_note,
        post_narrow_auth,
        ..
    } = *env;

    // Genuine post-narrowing `ToolCallContext::collapse_hidden`: pause inside
    // `begin_agent_call` strictly AFTER `narrow_auth_for_provider` and BEFORE
    // `get_note` populates `selection_cache`, revoke `consented_shared`'s
    // attachment, verify raw `select_provider` returns `Provider(Unavailable)`,
    // then release so `corpus::locate_note_preflight -> admit_provider_note_read`
    // hits `ToolCallContext::collapse_hidden` and collapses it to `ResourceNotFound`.
    struct PauseBeginTelemetry {
        inner: Arc<dyn AgentTelemetryPort>,
        entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }
    impl AgentTelemetryPort for PauseBeginTelemetry {
        fn telemetry_settings(
            &self,
            ctx: AccountContext,
        ) -> PortFuture<'_, notarium_core::ports::TelemetrySettings> {
            self.inner.telemetry_settings(ctx)
        }
        fn update_telemetry_settings(
            &self,
            ctx: AccountContext,
            request: AccountMutation<notarium_core::ports::TelemetrySettings>,
        ) -> PortFuture<
            '_,
            notarium_core::ports::ControlCommit<notarium_core::ports::TelemetrySettings>,
        > {
            self.inner.update_telemetry_settings(ctx, request)
        }
        fn begin_agent_call(
            &self,
            ctx: AccountContext,
            request: notarium_core::ports::BeginAgentCall,
        ) -> PortFuture<'_, ()> {
            let inner = Arc::clone(&self.inner);
            let entered = self.entered.lock().unwrap().take();
            let release = self.release.lock().unwrap().take();
            Box::pin(async move {
                if let Some(tx) = entered {
                    let _ = tx.send(());
                }
                if let Some(rx) = release {
                    let _ = rx.await;
                }
                inner.begin_agent_call(ctx, request).await
            })
        }
        fn finish_agent_call(
            &self,
            ctx: MaintenanceContext,
            request: notarium_core::ports::FinishAgentCall,
        ) -> PortFuture<'_, ()> {
            self.inner.finish_agent_call(ctx, request)
        }
        fn finish_external_agent_call(
            &self,
            account: AccountContext,
            maintenance: MaintenanceContext,
            request: notarium_core::ports::FinishExternalAgentCall,
        ) -> PortFuture<'_, Result<(), PortError>> {
            self.inner
                .finish_external_agent_call(account, maintenance, request)
        }
        fn record_agent_retrieval(
            &self,
            ctx: AccountContext,
            request: notarium_core::ports::AgentRetrieval,
        ) -> PortFuture<'_, ()> {
            self.inner.record_agent_retrieval(ctx, request)
        }
        fn get_agent_call(
            &self,
            ctx: AccountContext,
            call: RequestId,
        ) -> PortFuture<'_, notarium_core::ports::AgentCallInfo> {
            self.inner.get_agent_call(ctx, call)
        }
        fn list_agent_calls(
            &self,
            ctx: AccountContext,
            page: ControlPageRequest,
        ) -> PortFuture<'_, notarium_core::ports::ControlPage<notarium_core::ports::AgentCallInfo>>
        {
            self.inner.list_agent_calls(ctx, page)
        }
        fn cleanup_telemetry(
            &self,
            ctx: MaintenanceContext,
            limit: u16,
        ) -> PortFuture<'_, notarium_core::ports::TelemetryCleanup> {
            self.inner.cleanup_telemetry(ctx, limit)
        }
    }
    let (begin_entered_tx, begin_entered_rx) = tokio::sync::oneshot::channel();
    let (begin_release_tx, begin_release_rx) = tokio::sync::oneshot::channel();
    let paused_registry = Arc::new(ToolRegistry::new(
        Arc::new(ControlPlane::new(local.provider.clone())),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        Arc::new(PauseBeginTelemetry {
            inner: fixture.control.clone(),
            entered: std::sync::Mutex::new(Some(begin_entered_tx)),
            release: std::sync::Mutex::new(Some(begin_release_rx)),
        }),
    ));
    let collapse_task = tokio::spawn({
        let registry = paused_registry;
        let auth = post_narrow_auth.clone();
        let resource = local.resource.id.clone();
        let model = local.model.clone();
        let target_note = shared_user_note.clone();
        async move {
            registry
                .call_tool(
                    McpInvocationContext {
                        account: AccountContext::new(auth, budget()),
                        target: EgressTarget::InAppProvider {
                            provider: resource,
                            model,
                            primary_project: None,
                        },
                        request_key: CommandKey::from_bytes([
                            0xEB, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    "get_note",
                    json!({ "ref": target_note }),
                )
                .await
        }
    });
    timeout(Duration::from_secs(10), begin_entered_rx)
        .await
        .expect("get_note must reach begin_agent_call strictly after narrow_auth_for_provider")
        .unwrap();
    let att_id = RequestId::from_bytes([0xC1; 16]);
    let att_rev = local
        .provider
        .inspect_attachment(human.clone(), att_id.clone())
        .await
        .unwrap()
        .attachment
        .revision;
    local
        .provider
        .revoke_attachment(
            human.clone(),
            AccountMutation {
                identity: identity(fixture, human, 0xDF).await,
                input: notarium_core::ports::RevokeProviderAttachment {
                    id: att_id,
                    expected: att_rev,
                },
            },
        )
        .await
        .unwrap();
    let raw_select_err = local
        .provider
        .select_provider(
            SpaceContext::new(
                post_narrow_auth.clone(),
                consented_shared.history.clone(),
                budget(),
            )
            .unwrap(),
            notarium_core::ports::SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(local.resource.id.clone()),
                model: Some(local.model.clone()),
                project: None,
            },
        )
        .await;
    assert!(
        matches!(
            raw_select_err,
            Err(PortError::Domain(DomainError::Provider {
                error: notarium_core::ports::ProviderErrorCode::Unavailable
            }))
        ),
        "pg={pg}: raw select_provider after attachment revocation must return Provider(Unavailable), got {raw_select_err:?}"
    );
    begin_release_tx.send(()).unwrap();
    let collapsed_after_narrowing = collapse_task.await.unwrap();
    assert!(
        matches!(
            collapsed_after_narrowing,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: post-narrowing Provider(Unavailable) inside corpus::admit_provider_note_read must collapse via ToolCallContext::collapse_hidden to ResourceNotFound, got {:?}",
        collapsed_after_narrowing.err()
    );

    let ext_enc_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xE8; 16]),
            },
            "search",
            json!({ "query": "secret", "class": "encrypted-note" }),
        )
        .await;
    assert!(
        matches!(
            ext_enc_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::ClassEgressForbidden
        ),
        "pg={pg}: ExternalMcp search(class=encrypted-note) must preserve ClassEgressForbidden, got {:?}",
        ext_enc_err.err()
    );

    // Foreign `list_notes` cursor replayed after Space `HistoryIncarnation`
    // rotation must fail `HistoryIncarnationMismatch`, commit external taint,
    // and emit a `space_metadata` witness for the foreign Space.
    {
        let fresh_h = fresh_human(fixture).await;
        let inc_shared = fixture
            .control
            .create_space(
                fresh_h.clone(),
                AccountMutation {
                    identity: identity(fixture, &fresh_h, 0xE6).await,
                    input: CreateSpace {
                        id: SpaceId::from_bytes([0xE6; 16]),
                        kind: SpaceKind::Shared,
                        name: "Incarnation Rotation Shared".into(),
                    },
                },
            )
            .await
            .unwrap()
            .value;
        let fresh_h = fresh_human(fixture).await;
        approve_disclosure(
            fixture,
            &fresh_h,
            local,
            0xC9,
            ProviderAttachmentTarget::Space(inc_shared.history.space_id.clone()),
            BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
        )
        .await;
        approve_disclosure(
            fixture,
            &fresh_h,
            local,
            0xCD,
            ProviderAttachmentTarget::Personal {
                owner: actor.clone(),
                space: inc_shared.history.space_id.clone(),
            },
            BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
        )
        .await;
        let inc_rec = fixture
            .canonical
            .read_space(&inc_shared.history.space_id)
            .await
            .unwrap();
        let inc_proj = FolderId::from_bytes([0xE6, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: inc_shared.history.clone(),
                active_epoch: inc_rec.active_epoch,
                folder_id: inc_proj.clone(),
                parent: Some(inc_rec.root_folder_id.clone()),
                slug: "inc-proj".into(),
                display_name: "Inc Proj".into(),
                is_project: true,
                project_slug: Some("inc-proj".into()),
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let inc_scope_ctx =
            SpaceContext::new(fresh_h.auth().clone(), inc_shared.history.clone(), budget())
                .unwrap();
        for idx in 0..2u8 {
            fixture
                .canonical
                .create_note(
                    inc_scope_ctx.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: inc_shared.history.clone(),
                            actor: actor.clone(),
                            key: CommandKey::from_bytes([
                                0xE7, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                            ]),
                            hash: ContentDigest::from_bytes([0xE7 + idx; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: CreateNote {
                            note: NoteId::from_bytes([
                                0xE7, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                            ]),
                            parent: Some(inc_proj.clone()),
                            slug: format!("inc-page-{idx}"),
                            class: DocClass::UserDoc,
                            carrier: format!("# Inc Page {idx}\n"),
                            folder_page: false,
                        },
                    },
                )
                .await
                .unwrap();
        }
        fixture
            .projections
            .install(super::engine::ProjectionFixture {
                view_owner: NoteRef {
                    space_id: inc_shared.history.space_id.clone(),
                    note_id: NoteId::from_bytes([
                        0xE7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                },
                notes: vec![
                    NoteId::from_bytes([0xE7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                    NoteId::from_bytes([0xE7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                ],
            });
        let inc_proj_handle = format!("{}/inc-proj", inc_shared.slug);
        let page1_auth = fresh_h
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xE7, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                fresh_h.auth().spaces().clone(),
            )
            .unwrap();
        let page1 = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(page1_auth, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xE7, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                },
                "list_notes",
                json!({ "project": inc_proj_handle, "limit": 1 }),
            )
            .await
            .expect("foreign list_notes page 1 must succeed");
        let cursor = page1.structured_content["nextCursor"]
            .as_str()
            .expect("foreign list_notes page 1 must emit nextCursor")
            .to_owned();
        let latest_shared = fixture
            .canonical
            .read_space(&inc_shared.history.space_id)
            .await
            .unwrap();
        fixture
            .canonical
            .restore_cursors(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Restore),
                    budget: budget(),
                },
                vec![notarium_core::receipt::ChangeCursor {
                    scope: notarium_core::model::HistoryScope {
                        space_id: latest_shared.scope.space_id.clone(),
                        incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([0xE7; 16]),
                    },
                    after: latest_shared.last_seq,
                }],
            )
            .await
            .unwrap();
        let page2_auth = fresh_h
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xE7, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                fresh_h.auth().spaces().clone(),
            )
            .unwrap();
        let (inc_err, inc_egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(page2_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xE7, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                },
                "list_notes",
                json!({
                    "project": inc_proj_handle,
                    "cursor": cursor,
                    "limit": 1,
                }),
            )
            .await
            .err()
            .expect("foreign list_notes after incarnation rotation must fail");
        assert!(
            matches!(
                inc_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
            ),
            "pg={pg}: foreign list_notes after incarnation rotation must fail HistoryIncarnationMismatch, got {inc_err:?}"
        );
        assert!(
            !page2_auth.taint().has_external_read() && inc_egress.is_empty(),
            "pg={pg}: foreign list_notes HistoryIncarnationMismatch must discard egress and taint, got {inc_egress:?}"
        );
    }
}

pub(super) enum SettlementFault {
    SpaceBudget(SpaceId),
    LocateNoteTransient(NoteId),
}

struct HookedCatalog {
    inner: Arc<dyn notarium_core::ports::ControlCatalogPort>,
    hide_folder_space: Option<SpaceId>,
    fail_system_skill_budget: bool,
    fail_locate_note_transient: Option<NoteId>,
    settlement: Option<SettlementFault>,
}

pub(super) fn settlement_catalog(
    fixture: &RuntimeFixture,
    fault: SettlementFault,
) -> Arc<dyn notarium_core::ports::ControlCatalogPort> {
    let fail_locate_note_transient = match &fault {
        SettlementFault::LocateNoteTransient(note) => Some(note.clone()),
        _ => None,
    };
    Arc::new(HookedCatalog {
        inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        hide_folder_space: None,
        fail_system_skill_budget: false,
        fail_locate_note_transient,
        settlement: Some(fault),
    })
}

impl notarium_core::ports::ControlCatalogPort for HookedCatalog {
    fn disclosure(
        &self,
        ctx: AccountContext,
        source: notarium_core::ports::CatalogDisclosure,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::classes::CanonicalMetadataContent>
    {
        if let Some(ref hide_space) = self.hide_folder_space
            && let notarium_core::ports::CatalogDisclosure::Folder(ref f) = source
            && f.space_id == *hide_space
        {
            return Box::pin(async { Err(DomainError::ResourceNotFound.into()) });
        }
        if let Some(SettlementFault::SpaceBudget(ref target)) = self.settlement
            && matches!(
                source,
                CatalogDisclosure::Space(ref scope) | CatalogDisclosure::SpaceProjects(ref scope)
                    if scope.space_id == *target
            )
        {
            return Box::pin(async move {
                self.inner.disclosure(ctx, source).await?;
                Err(DomainError::validation(ValidationReason::BudgetExceeded).into())
            });
        }
        self.inner.disclosure(ctx, source)
    }
    fn space(
        &self,
        budget: CallBudget,
        space: SpaceId,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogSpace> {
        self.inner.space(budget, space)
    }
    fn agent_run_has_head(
        &self,
        budget: CallBudget,
        space: SpaceId,
        run: AgentRunId,
    ) -> notarium_core::ports::PortFuture<'_, bool> {
        self.inner.agent_run_has_head(budget, space, run)
    }
    fn projects(
        &self,
        ctx: SpaceContext,
        visibility: notarium_core::ports::ProjectVisibility,
        page: ControlPageRequest,
    ) -> notarium_core::ports::PortFuture<'_, ControlPage<notarium_core::ports::ProjectInfo>> {
        self.inner.projects(ctx, visibility, page)
    }
    fn project(
        &self,
        ctx: SpaceContext,
        folder: notarium_core::model::FolderRef,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ProjectInfo> {
        self.inner.project(ctx, folder)
    }
    fn root_project(
        &self,
        ctx: SpaceContext,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ProjectInfo> {
        self.inner.root_project(ctx)
    }
    fn project_by_slug(
        &self,
        ctx: SpaceContext,
        slug: String,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ProjectInfo> {
        self.inner.project_by_slug(ctx, slug)
    }
    fn list_space_abilities(
        &self,
        ctx: SpaceContext,
        project: Option<FolderId>,
    ) -> notarium_core::ports::PortFuture<'_, Vec<notarium_core::ports::AbilitySummary>> {
        self.inner.list_space_abilities(ctx, project)
    }
    fn list_project_abilities(
        &self,
        ctx: SpaceContext,
        projects: Vec<FolderId>,
    ) -> notarium_core::ports::PortFuture<'_, Vec<notarium_core::ports::AbilitySummary>> {
        self.inner.list_project_abilities(ctx, projects)
    }
    fn ability_summary(
        &self,
        ctx: AccountContext,
        identity: notarium_core::ports::AbilityIdentity,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::AbilitySummary> {
        if self.fail_system_skill_budget
            && matches!(
                &identity,
                notarium_core::ports::AbilityIdentity::System { name }
                    if name == "research-evidence"
            )
        {
            return Box::pin(async {
                Err(DomainError::validation(ValidationReason::BudgetExceeded).into())
            });
        }
        self.inner.ability_summary(ctx, identity)
    }
    fn ability_summaries(
        &self,
        ctx: AccountContext,
        identities: Vec<notarium_core::ports::AbilityIdentity>,
    ) -> notarium_core::ports::PortFuture<'_, Vec<notarium_core::ports::AbilitySummary>> {
        self.inner.ability_summaries(ctx, identities)
    }
    fn pin_schedule_abilities_checked(
        &self,
        ctx: AccountContext,
        abilities: Vec<notarium_core::ports::AbilityRef>,
        muted: BTreeSet<notarium_core::ports::AbilityIdentity>,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ScheduleAbilityPin> {
        self.inner
            .pin_schedule_abilities_checked(ctx, abilities, muted)
    }
    fn note(
        &self,
        ctx: AccountContext,
        note: notarium_core::model::NoteRef,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogNote> {
        self.inner.note(ctx, note)
    }
    fn visible_notes_batch(
        &self,
        ctx: AccountContext,
        notes: Vec<notarium_core::model::NoteRef>,
    ) -> notarium_core::ports::PortFuture<'_, BTreeSet<notarium_core::model::NoteRef>> {
        self.inner.visible_notes_batch(ctx, notes)
    }
    fn locate_notes(
        &self,
        ctx: AccountContext,
        note: NoteId,
    ) -> notarium_core::ports::PortFuture<'_, Vec<notarium_core::ports::CatalogNote>> {
        if self.fail_locate_note_transient.as_ref() == Some(&note) {
            return Box::pin(async {
                Err(PortError::Unavailable(
                    notarium_core::error::OperationalFailure::new(
                        ContentDigest::from_bytes([0xE7; 32]),
                        notarium_core::error::CommitEffect::NotCommitted,
                        notarium_core::error::RetryAdvice::After(Duration::from_millis(5)),
                        true,
                    )
                    .unwrap(),
                ))
            });
        }
        self.inner.locate_notes(ctx, note)
    }
    fn folder(
        &self,
        ctx: AccountContext,
        folder: notarium_core::model::FolderRef,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogFolder> {
        self.inner.folder(ctx, folder)
    }
    fn visible_folders_batch(
        &self,
        ctx: AccountContext,
        folders: Vec<notarium_core::model::FolderRef>,
    ) -> notarium_core::ports::PortFuture<'_, BTreeSet<notarium_core::model::FolderRef>> {
        self.inner.visible_folders_batch(ctx, folders)
    }
    fn authorize_folder_subtree_write(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        check: notarium_core::ports::FolderWriteCheck,
    ) -> notarium_core::ports::PortFuture<'_, bool> {
        self.inner
            .authorize_folder_subtree_write(ctx, folder, check)
    }
    fn ensure_space(
        &self,
        budget: CallBudget,
        spec: notarium_core::ports::EnsureCatalogSpace,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogSpace> {
        self.inner.ensure_space(budget, spec)
    }
    fn change_lifecycle(
        &self,
        budget: CallBudget,
        identity: notarium_core::receipt::AccountCommandIdentity,
        scope: notarium_core::model::HistoryScope,
        lifecycle: notarium_core::auth::SpaceLifecycle,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogSpace> {
        self.inner
            .change_lifecycle(budget, identity, scope, lifecycle)
    }
    fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: notarium_core::ports::MemoryTarget,
        category: String,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::MemoryTargetSnapshot> {
        self.inner.inspect_memory_target(ctx, target, category)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_session_role_catalog_budget() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_session_role_catalog_budget(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_session_role_catalog_budget() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_session_role_catalog_budget(true).await;
}

async fn exercise_session_role_catalog_budget(pg: bool) {
    let mut fixture = RuntimeFixture::open_named(pg, "session_role_budget").await;
    let writer = fixture.pat(BearerScope::Write, false).await;
    let bind = json!({"session":{"name":"research-session"}, "role":"system:research"});
    let first = call(&fixture, &writer, 1, "start_session", bind.clone())
        .await
        .unwrap()
        .structured_content;
    assert_eq!(
        first["activeRole"]["skills"][0]["name"],
        "research-evidence"
    );
    let resume = json!({"session":{"id":first["session"]["id"]}});

    // Bind through use_role so a lost response must replay a committed change.
    let unbound = call(&fixture, &writer, 6, "start_session", json!({}))
        .await
        .unwrap()
        .structured_content;
    let activate = json!({"session":unbound["session"]["id"], "role":"system:research"});
    let full = call(&fixture, &writer, 7, "use_role", activate.clone())
        .await
        .unwrap()
        .structured_content;
    assert_eq!(full["skills"][0]["name"], "research-evidence");
    assert!(full.get("skillsUnavailable").is_none());
    // A separate command for the same active role is a pure read.
    call(&fixture, &writer, 8, "use_role", activate.clone())
        .await
        .unwrap();

    // Only the attached skill lookup now exceeds the catalog budget.
    let original = fixture.registry.clone();
    fixture.registry = Arc::new(ToolRegistry::new(
        fixture.control_plane.clone(),
        Arc::new(HookedCatalog {
            inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
                fixture.canonical.clone(),
            ))),
            hide_folder_space: None,
            fail_system_skill_budget: true,
            fail_locate_note_transient: None,
            settlement: None,
        }),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    ));
    let fresh = json!({"session":{"name":"new-session"}, "role":"system:research"});
    assert!(matches!(
        call(&fixture, &writer, 2, "start_session", fresh.clone()).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
    for (key, args) in [(3, resume.clone()), (1, bind)] {
        let limited = call(&fixture, &writer, key, "start_session", args)
            .await
            .unwrap()
            .structured_content;
        assert_eq!(limited["session"]["id"], first["session"]["id"]);
        assert_eq!(
            limited["session"]["diagnostics"],
            json!(["role_unavailable"])
        );
        assert!(limited.get("activeRole").is_none());
    }

    for key in [8, 9] {
        assert!(matches!(
            call(&fixture, &writer, key, "use_role", activate.clone()).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
    }
    let limited = call(&fixture, &writer, 7, "use_role", activate.clone())
        .await
        .unwrap();
    let role_tokens: usize = ["name", "description", "instructions"]
        .iter()
        .map(|&field| {
            notarium_core::document::estimate_conservative_tokens(full[field].as_str().unwrap())
        })
        .sum();
    let mut expected = full.clone();
    expected["skillsUnavailable"] = json!(true);
    expected["skills"] = json!([]);
    expected["omittedSkills"] = json!([]);
    expected["usedTokens"] = json!(role_tokens);
    assert_eq!(limited.structured_content, expected);
    let text = &limited.content[0].text;
    assert!(text.contains(full["instructions"].as_str().unwrap()));
    assert!(text.contains(r#""skillsUnavailable": true"#));
    assert!(!text.contains("research-evidence"));
    assert!(!text.contains(full["skills"][0]["instructions"].as_str().unwrap()));

    fixture.registry = original;
    let recovered = call(&fixture, &writer, 7, "use_role", activate)
        .await
        .unwrap();
    assert_eq!(recovered.structured_content, full);
    let restored = call(&fixture, &writer, 4, "start_session", resume)
        .await
        .unwrap()
        .structured_content;
    assert_eq!(restored["activeRole"], first["activeRole"]);
    let opened = call(&fixture, &writer, 5, "start_session", fresh)
        .await
        .unwrap()
        .structured_content;
    assert_eq!(opened["session"]["state"], "new");
    fixture.close().await;
}

fn ability_probe_ctx(
    local: &super::runtime_ability_cases::LoopbackProvider,
    auth: EngineAuthContext,
    tag: u8,
) -> McpInvocationContext {
    McpInvocationContext {
        account: AccountContext::new(auth, budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project: None,
        },
        request_key: CommandKey::from_bytes([0xD5, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    }
}

fn ability_skill_run(
    skill_human: &AccountContext,
    personal: &SpaceContext,
    tag: u8,
) -> EngineAuthContext {
    skill_human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xD5, 9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            skill_human.auth().spaces().clone(),
        )
        .unwrap()
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
async fn exercise_ability_and_egress_regressions(
    pg: bool,
    fixture: &RuntimeFixture,
    local: &super::runtime_ability_cases::LoopbackProvider,
    personal: &SpaceContext,
    actor: PrincipalId,
    consented_shared_space: SpaceId,
    consented_shared_slug: String,
    inst_space_id: SpaceId,
    proj_handle: String,
    proj_id: FolderId,
    witness_auth: EngineAuthContext,
    src_id: NoteId,
    emphasis_target: NoteId,
    foreign_note_id: NoteId,
) {
    let (skill_human, inst_rec, inst_prop_run_id, inst_prop_binding) =
        Box::pin(exercise_ability_egress_step_1_to_3(
            pg,
            fixture,
            local,
            personal,
            &actor,
            &inst_space_id,
            &witness_auth,
            &src_id,
            &emphasis_target,
        ))
        .await;
    Box::pin(exercise_ability_egress_step_4(
        pg,
        fixture,
        local,
        personal,
        &actor,
        &skill_human,
    ))
    .await;
    Box::pin(exercise_ability_egress_step_5(
        pg,
        fixture,
        local,
        personal,
        &actor,
        &skill_human,
        &inst_rec,
        &inst_space_id,
    ))
    .await;
    Box::pin(exercise_ability_egress_step_6_to_7(
        pg,
        fixture,
        local,
        personal,
        &skill_human,
        &consented_shared_space,
        &consented_shared_slug,
        &src_id,
        &foreign_note_id,
        &inst_prop_run_id,
        &inst_prop_binding,
    ))
    .await;
    Box::pin(exercise_ability_egress_step_8(
        pg,
        fixture,
        local,
        personal,
        &actor,
        &skill_human,
        &inst_space_id,
        &proj_handle,
        &proj_id,
        &foreign_note_id,
        &inst_prop_run_id,
        &inst_prop_binding,
    ))
    .await;
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
async fn exercise_ability_egress_step_1_to_3(
    pg: bool,
    fixture: &RuntimeFixture,
    local: &super::runtime_ability_cases::LoopbackProvider,
    personal: &SpaceContext,
    actor: &PrincipalId,
    inst_space_id: &SpaceId,
    witness_auth: &EngineAuthContext,
    src_id: &NoteId,
    emphasis_target: &NoteId,
) -> (
    AccountContext,
    notarium_canonical::SpaceRecord,
    AgentRunId,
    notarium_agents::mcp::PersonalToolInvocation,
) {
    // 1. Direct `link_many` with `Target::Stable` emits both source and target witnesses.
    let lm_stable = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, witness_auth.clone(), 104),
            "link_many",
            json!({
                "links": [
                    { "from": src_id, "relation": "references", "to": emphasis_target }
                ]
            }),
        )
        .await
        .expect("direct link_many with Target::Stable must succeed");
    assert_eq!(
        lm_stable.structured_content["results"][0]["ok"],
        json!(true)
    );
    assert!(
        lm_stable
            .egress
            .class_scopes
            .iter()
            .any(|c| c.space_id == personal.scope().space_id && c.class == DocClass::UserDoc)
            && lm_stable.egress.disclosed_notes.is_empty(),
        "pg={pg}: direct link_many Target::Stable must record admitted UserDoc class scope with empty disclosed_notes, got {:?}",
        lm_stable.egress
    );

    // Ensure `DocClass::Skill` consent on `personal` (already consented on `consented_shared`;
    // `Instance` Space has no separate attachment and inherits primary `DocClass::Skill` consent).
    let skill_human = fresh_human(fixture).await;
    let skill_consent = ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
        classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    });
    let existing_atts = local
        .provider
        .list_attachments(
            skill_human.clone(),
            local.resource.id.clone(),
            ControlPageRequest::new(50, None).unwrap(),
        )
        .await
        .unwrap()
        .items;
    for (idx, att) in existing_atts
        .into_iter()
        .filter(|att| {
            matches!(
                &att.target,
                ProviderAttachmentTarget::Space(s) if s == &personal.scope().space_id
            ) || matches!(
                &att.target,
                ProviderAttachmentTarget::Personal { space, .. }
                    if space == &personal.scope().space_id
            )
        })
        .enumerate()
    {
        let updated = local
            .provider
            .request_attachment(
                skill_human.clone(),
                AccountMutation {
                    identity: identity(fixture, &skill_human, 0xD1 + idx as u8).await,
                    input: RequestProviderAttachment {
                        id: att.id,
                        expected: Some(att.revision),
                        resource: local.resource.id.clone(),
                        resource_consent_epoch: local.resource.consent_epoch,
                        credential_consent_epoch: None,
                        target: att.target,
                        consent: skill_consent.clone(),
                        expires_at_ms: None,
                    },
                },
            )
            .await
            .unwrap()
            .value;
        if updated.state != ProviderAttachmentState::Approved {
            local
                .provider
                .approve_attachment(
                    skill_human.clone(),
                    AccountMutation {
                        identity: identity(fixture, &skill_human, 0xD4 + idx as u8).await,
                        input: ApproveProviderAttachment {
                            id: updated.id,
                            expected: updated.revision,
                            resource_consent_epoch: updated.resource_consent_epoch,
                            credential_consent_epoch: updated.credential_consent_epoch,
                            consent: skill_consent.clone(),
                        },
                    },
                )
                .await
                .unwrap();
        }
    }
    let inst_rec = fixture.canonical.read_space(inst_space_id).await.unwrap();
    let inst_skill_id = NoteId::from_bytes([0xD5, 9, 105, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                inst_rec.scope.clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: inst_rec.scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 105, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA1; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: inst_skill_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "inst-witness-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: inst-witness-skill\ndescription: Instance skill\n---\nInstance instructions.\n"
                        .into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    // 2. Proposals (`edit_note` and `link`) targeting an `Instance` Skill note must
    //    fail `AbilityWriteForbidden` and emit `skill_spaces(Instance)` with ZERO external taint.
    //    Seed each personal run with `TAINT_SECRET_CONTENT` only (`is_tainted() == true` so
    //    `call_personal_tool` enters `proposals::prepare`, while `has_external_read() == false`).
    let inst_prop_thread =
        ChatThreadId::from_bytes([0xD5, 9, 105, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8]);
    let inst_prop_run_id =
        AgentRunId::from_bytes([0xD5, 9, 105, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 105, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10,
                    ]),
                    hash: ContentDigest::from_bytes([0xA5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: inst_prop_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Instance Proposal Probe".into(),
                },
            },
        )
        .await
        .unwrap();
    let inst_prop_claim_auth = skill_human
        .auth()
        .for_agent_run(
            inst_prop_run_id.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            skill_human.auth().spaces().clone(),
        )
        .unwrap();
    fixture
        .canonical
        .claim_active_run(
            SpaceContext::new(inst_prop_claim_auth, personal.scope().clone(), budget()).unwrap(),
            notarium_core::ports::ClaimChatRun {
                thread: inst_prop_thread.clone(),
                run: inst_prop_run_id.clone(),
                expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let inst_prop_binding = notarium_agents::mcp::PersonalToolInvocation {
        source: personal.scope().clone(),
        thread: inst_prop_thread,
        leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
        owner: skill_human.clone(),
    };
    for (tag, tool, payload) in [
        (
            105u8,
            "edit_note",
            json!({
                "ref": inst_skill_id,
                "operation": "append",
                "content": "\nextra",
            }),
        ),
        (
            106u8,
            "link",
            json!({
                "from": inst_skill_id,
                "relation": "references",
                "toTitle": "Anything",
            }),
        ),
    ] {
        let inst_run = skill_human
            .auth()
            .for_agent_run(
                inst_prop_run_id.clone(),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                skill_human.auth().spaces().clone(),
            )
            .unwrap();
        inst_run
            .taint()
            .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
        let (err, egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                ability_probe_ctx(local, inst_run.clone(), tag),
                inst_prop_binding.clone(),
                tool,
                payload,
            )
            .await
            .err()
            .expect("proposal targeting Instance Skill note must fail");
        assert!(
            matches!(err, PortError::Domain(DomainError::AbilityWriteForbidden)),
            "pg={pg}: {tool} proposal targeting Instance Skill must fail AbilityWriteForbidden, got {err:?}"
        );
        assert!(
            egress
                .class_scopes
                .contains(&notarium_core::ports::ClassEgressScope {
                    space_id: inst_space_id.clone(),
                    project: None,
                    class: DocClass::Skill,
                })
                && egress.disclosed_notes.is_empty(),
            "pg={pg}: {tool} proposal targeting Instance Skill must emit Skill class scope for Instance, got {egress:?}"
        );
        assert!(
            !inst_run.taint().has_external_read(),
            "pg={pg}: Instance Space witness must not mark TAINT_EXTERNAL_SPACE"
        );
    }

    // 3. `list_abilities` limit cap, empty `scope: "instance"`, and explicit `note:<inst>:<id>`.
    for (tag, bad_limit) in [(107u8, 0u16), (108u8, 51u16)] {
        let (lim_err, _) = *local
            .registry
            .call_tool_with_egress_for_test(
                ability_probe_ctx(local, ability_skill_run(&skill_human, personal, tag), tag),
                "list_abilities",
                json!({ "limit": bad_limit }),
            )
            .await
            .err()
            .expect("out-of-range list_abilities limit must fail");
        assert!(
            matches!(
                lim_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if matches!(
                        diagnostic.reason,
                        ValidationReason::InvalidQuery | ValidationReason::InvalidLimit
                    )
            ),
            "pg={pg}: list_abilities limit={bad_limit} must fail validation, got {lim_err:?}"
        );
    }
    let inst_list_auth = ability_skill_run(&skill_human, personal, 109);
    let empty_inst_list = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, inst_list_auth.clone(), 109),
            "list_abilities",
            json!({ "scope": "instance", "q": "zzz-nonexistent-inst-filter" }),
        )
        .await
        .expect("empty instance-scoped list_abilities must succeed");
    assert_eq!(
        empty_inst_list.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(
        empty_inst_list
            .egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: empty scope=instance list_abilities must emit Skill class scope for Instance, got {:?}",
        empty_inst_list.egress
    );
    assert!(!inst_list_auth.taint().has_external_read());

    let inst_get_auth = ability_skill_run(&skill_human, personal, 110);
    let explicit_inst_ref = format!("note:{}:{}", inst_space_id, inst_skill_id);
    let inst_get = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, inst_get_auth.clone(), 110),
            "get_ability",
            json!({ "ref": explicit_inst_ref }),
        )
        .await
        .expect("explicit note:<inst>:<id> get_ability must succeed");
    assert!(
        inst_get
            .egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            })
            && inst_get.egress.disclosed_notes.contains(&NoteRef {
                space_id: inst_space_id.clone(),
                note_id: inst_skill_id.clone(),
            }),
        "pg={pg}: explicit note:<inst>:<id> get_ability must emit Skill class scope + disclosed_notes for Instance, got {:?}",
        inst_get.egress
    );
    assert!(!inst_get_auth.taint().has_external_read());

    (skill_human, inst_rec, inst_prop_run_id, inst_prop_binding)
}

#[inline(never)]
async fn exercise_ability_egress_step_4(
    pg: bool,
    fixture: &RuntimeFixture,
    local: &super::runtime_ability_cases::LoopbackProvider,
    personal: &SpaceContext,
    actor: &PrincipalId,
    skill_human: &AccountContext,
) {
    // 4. `BranchEgressScope` error preservation: `system_ability` and primary-Space
    //    `Skill` scope witnesses must survive post-read `BudgetExceeded` rollback.
    let sys_budget_registry = ToolRegistry::new(
        Arc::new(ControlPlane::new(local.provider.clone())),
        Arc::new(HookedCatalog {
            inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
                fixture.canonical.clone(),
            ))),
            hide_folder_space: None,
            fail_system_skill_budget: true,
            fail_locate_note_transient: None,
            settlement: None,
        }),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (sys_budget_err, sys_budget_egress) = *sys_budget_registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, ability_skill_run(skill_human, personal, 111), 111),
            "use_role",
            json!({ "role": "system:research", "budgetTokens": 400 }),
        )
        .await
        .err()
        .expect("use_role system:research must fail BudgetExceeded on attached skill lookup");
    assert!(
        matches!(
            sys_budget_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: expected BudgetExceeded, got {sys_budget_err:?}"
    );
    assert!(
        sys_budget_egress.system_ability,
        "pg={pg}: System role BudgetExceeded must preserve system_ability witness, got {sys_budget_egress:?}"
    );

    let primary_skill_id =
        NoteId::from_bytes([0xD5, 9, 112, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let primary_skill_long_body =
        "Detailed instructions exceeding the minimum activation budget. ".repeat(20);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                personal.scope().clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 112, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA2; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: primary_skill_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "primary-budget-skill".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: skill\nname: primary-budget-skill\ndescription: Primary skill\n---\n{primary_skill_long_body}\n"
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let (prim_skill_err, prim_skill_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, ability_skill_run(skill_human, personal, 112), 112),
            "use_skill",
            json!({ "skill": "primary-budget-skill", "budgetTokens": 100 }),
        )
        .await
        .err()
        .expect("use_skill exceeding budgetTokens=100 must fail BudgetExceeded");
    assert!(
        matches!(
            prim_skill_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: expected BudgetExceeded, got {prim_skill_err:?}"
    );
    assert!(
        prim_skill_egress
            .class_scopes
            .iter()
            .any(|c| { c.space_id == personal.scope().space_id && c.class == DocClass::Skill })
            && prim_skill_egress.disclosed_notes.is_empty(),
        "pg={pg}: primary Skill body BudgetExceeded must preserve primary Skill class scope with empty disclosed_notes, got {prim_skill_egress:?}"
    );
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
async fn exercise_ability_egress_step_5(
    pg: bool,
    fixture: &RuntimeFixture,
    local: &super::runtime_ability_cases::LoopbackProvider,
    personal: &SpaceContext,
    actor: &PrincipalId,
    skill_human: &AccountContext,
    inst_rec: &notarium_canonical::SpaceRecord,
    inst_space_id: &SpaceId,
) {
    // 5. `pack_attached_skills`: both `name_tokens` branch (null description) and
    //    budget-dropped `else` branch preserving non-primary `skill_spaces` + `system_ability`
    //    (non-vacuously proven via a primary-Space role attaching an `Instance` skill + `System` skill,
    //    plus a foreign-Space role attaching a foreign-Space skill for external taint).
    let inst_pack_skill_id =
        NoteId::from_bytes([0xD5, 9, 113, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let long_desc = "D".repeat(400);
    let long_body = "B".repeat(1200);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                inst_rec.scope.clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: inst_rec.scope.clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 113, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA3; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: inst_pack_skill_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "inst-pack-skill".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: skill\nname: inst-pack-skill\ndescription: {long_desc}\n---\n{long_body}\n"
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let pack_role_id = NoteId::from_bytes([0xD5, 9, 114, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let pack_role_body = "Primary role guidance paragraph for bounded skill packing tests. "
        .repeat(10)
        .trim_end()
        .to_owned();
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                personal.scope().clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 114, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA4; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: pack_role_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "pack-budget-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: pack-budget-role\ndescription: Pack\nskills:\n  - note:{}:{}\n  - system:research-evidence\n---\n{pack_role_body}\n",
                        inst_space_id, inst_pack_skill_id
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let role_exact_tokens =
        notarium_core::document::estimate_conservative_tokens("pack-budget-role")
            + notarium_core::document::estimate_conservative_tokens("Pack")
            + notarium_core::document::estimate_conservative_tokens(pack_role_body.trim());
    assert!(
        role_exact_tokens >= 100,
        "role_exact_tokens ({role_exact_tokens}) must satisfy schema minimum budgetTokens=100"
    );
    let skill_name_tokens =
        notarium_core::document::estimate_conservative_tokens("inst-pack-skill");
    // Tight budget fitting role + `name_tokens` of `inst-pack-skill` (not its 400-char description).
    let name_only_auth = ability_skill_run(skill_human, personal, 114);
    let name_only_res = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, name_only_auth.clone(), 114),
            "use_role",
            json!({
                "role": "pack-budget-role",
                "budgetTokens": role_exact_tokens + skill_name_tokens
            }),
        )
        .await
        .expect("use_role with name-only budget must succeed");
    let omitted_arr = name_only_res.structured_content["omittedSkills"]
        .as_array()
        .expect("omittedSkills array");
    assert!(
        omitted_arr
            .iter()
            .any(|s| s["name"] == "inst-pack-skill" && s["description"].is_null()),
        "pg={pg}: pack_attached_skills must exercise name_tokens branch with null description, got {omitted_arr:?}"
    );
    assert!(
        name_only_res
            .egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: name_tokens branch must retain Instance Skill class scope, got {:?}",
        name_only_res.egress
    );
    assert!(!name_only_auth.taint().has_external_read());
    // Ultra-tight budget fitting ONLY the primary-Space role itself so BOTH attached skills
    // (`inst-pack-skill` and `system:research-evidence`) hit the budget-dropped `else` branch.
    let drop_else_auth = ability_skill_run(skill_human, personal, 115);
    let drop_else_res = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, drop_else_auth.clone(), 115),
            "use_role",
            json!({ "role": "pack-budget-role", "budgetTokens": role_exact_tokens }),
        )
        .await
        .expect("use_role with role-only budget must succeed");
    assert!(
        drop_else_res.structured_content["skills"]
            .as_array()
            .unwrap()
            .is_empty()
            && drop_else_res.structured_content["omittedSkills"]
                .as_array()
                .unwrap()
                .is_empty(),
        "pg={pg}: role-only budget must drop both attached skills via else branch, got {:?}",
        drop_else_res.structured_content
    );
    assert!(
        drop_else_res
            .egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: budget-dropped Instance skill must still emit Skill class scope for Instance, got {:?}",
        drop_else_res.egress
    );
    assert!(
        drop_else_res.egress.system_ability,
        "pg={pg}: budget-dropped system skill must still emit system_ability witness, got {:?}",
        drop_else_res.egress
    );
    assert!(
        !drop_else_auth.taint().has_external_read(),
        "pg={pg}: budget-dropped Instance+System skills must not mark TAINT_EXTERNAL_SPACE"
    );
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
async fn exercise_ability_egress_step_6_to_7(
    pg: bool,
    fixture: &RuntimeFixture,
    local: &super::runtime_ability_cases::LoopbackProvider,
    personal: &SpaceContext,
    skill_human: &AccountContext,
    consented_shared_space: &SpaceId,
    consented_shared_slug: &str,
    src_id: &NoteId,
    foreign_note_id: &NoteId,
    inst_prop_run_id: &AgentRunId,
    inst_prop_binding: &notarium_agents::mcp::PersonalToolInvocation,
) {
    // 6a. Proposal size prebound on an untainted Personal chat MUST treat all
    //     non-primary Space slugs uniformly (consented foreign vs nonexistent Space)
    //     with `BudgetExceeded` (0 external taint, 0 egress — zero cross-Space
    //     slug/consent oracle), covering oversized `create_note` body, oversized
    //     `create_note` `links` (`toTitle`), and oversized `remember_about_project`.
    let huge_link_title = "\u{4E2D}".repeat(950);
    let huge_create_links: Vec<Value> = (0..95)
        .map(|i| {
            json!({
                "relation": "mentions",
                "toTitle": format!("{huge_link_title}-{i}"),
            })
        })
        .collect();
    for (idx, tool, target_space_slug, args) in [
        (
            0u8,
            "create_note",
            consented_shared_slug,
            json!({
                "project": format!("{consented_shared_slug}/nonexistent-project-oracle-check"),
                "title": "Oversized Foreign Proposal",
                "body": "x".repeat(262_000),
            }),
        ),
        (
            1u8,
            "create_note",
            "nonexistent-space-oracle-zzz",
            json!({
                "project": "nonexistent-space-oracle-zzz/nonexistent-project-oracle-check",
                "title": "Oversized Nonexistent Space Proposal",
                "body": "x".repeat(262_000),
            }),
        ),
        (
            2u8,
            "create_note",
            consented_shared_slug,
            json!({
                "project": format!("{consented_shared_slug}/nonexistent-project-oracle-check"),
                "title": "Oversized Links Foreign Proposal",
                "body": "ok",
                "links": huge_create_links,
            }),
        ),
        (
            3u8,
            "remember_about_project",
            consented_shared_slug,
            json!({
                "project": format!("{consented_shared_slug}/nonexistent-project-oracle-check"),
                "observation": "x".repeat(262_000),
                "versionToken": RevisionId::from_bytes([0xAB; 16]),
            }),
        ),
        (
            4u8,
            "remember_about_project",
            "nonexistent-space-oracle-zzz",
            json!({
                "project": "nonexistent-space-oracle-zzz/nonexistent-project-oracle-check",
                "observation": "x".repeat(262_000),
                "versionToken": RevisionId::from_bytes([0xAB; 16]),
            }),
        ),
    ]
    .into_iter()
    {
        let cn_prebound_auth = skill_human
            .auth()
            .for_agent_run(
                inst_prop_run_id.clone(),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                skill_human.auth().spaces().clone(),
            )
            .unwrap();
        let (cn_prebound_err, cn_prebound_egress) = *local
            .registry
            .call_personal_tool_with_egress_for_test(
                ability_probe_ctx(local, cn_prebound_auth.clone(), 119 + idx),
                inst_prop_binding.clone(),
                tool,
                args,
            )
            .await
            .err()
            .unwrap_or_else(|| {
                panic!("pg={pg}: oversized {tool} on {target_space_slug} must fail BudgetExceeded")
            });
        assert!(
            matches!(
                cn_prebound_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "pg={pg}: oversized {tool} on {target_space_slug} must fail BudgetExceeded prebound, got {cn_prebound_err:?}"
        );
        assert!(
            cn_prebound_egress.is_empty() && !cn_prebound_auth.taint().has_external_read(),
            "pg={pg}: proposal-prebound BudgetExceeded ({tool} on {target_space_slug}) must leave egress empty and avoid external taint, got {cn_prebound_egress:?}"
        );
    }

    // 6b. `LinkMany` proposal post-plan `BudgetExceeded`: args JSON stays under
    //     261_888 bytes (~246 KiB), passes input prebound, plans item 0 (a
    //     `Rejected` foreign item targeting missing note in `consented_shared`)
    //     plus items 1..90 (`Ready` primary items) whose expanded `LinkPlan`
    //     envelope crosses 261_888 bytes (`BudgetExceeded`).
    //     Post-plan error handling MUST preserve `space_metadata(consented_shared)`
    //     + external taint while rejected item 0's exact notes stay rolled back.
    let long_title = "\u{4E2D}".repeat(900);
    let mut huge_links = vec![json!({
        "from": foreign_note_id,
        "relation": "references",
        "to": NoteId::from_bytes([0xFD; 16]),
    })];
    for i in 0..89 {
        huge_links.push(json!({
            "from": src_id,
            "relation": "mentions",
            "toTitle": format!("{long_title}-{i}"),
        }));
    }
    let lm_budget_auth = skill_human
        .auth()
        .for_agent_run(
            inst_prop_run_id.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            skill_human.auth().spaces().clone(),
        )
        .unwrap();
    lm_budget_auth
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let (lm_budget_err, lm_budget_egress) = *local
        .registry
        .call_personal_tool_with_egress_for_test(
            ability_probe_ctx(local, lm_budget_auth.clone(), 116),
            inst_prop_binding.clone(),
            "link_many",
            json!({ "links": huge_links }),
        )
        .await
        .err()
        .expect("oversized link_many proposal must fail BudgetExceeded");
    assert!(
        matches!(
            lm_budget_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: oversized link_many proposal must fail BudgetExceeded, got {lm_budget_err:?}"
    );
    assert!(
        lm_budget_egress.spaces().contains(consented_shared_space)
            && lm_budget_egress.disclosed_notes.is_empty(),
        "pg={pg}: link_many post-plan BudgetExceeded must preserve foreign Space scope with empty disclosed_notes on Err, got {lm_budget_egress:?}"
    );
    assert!(
        lm_budget_auth.taint().has_external_read(),
        "pg={pg}: link_many post-plan BudgetExceeded with rejected foreign item must commit external taint"
    );

    // 6c. `LinkMany` post-plan `BudgetExceeded` with a `Ready` foreign item
    //     targeting a `Skill` note MUST preserve exact `NoteEgressWitness` for
    //     the probed `Skill` target AND promote Space witness to `skill_spaces`
    //     without emitting redundant `space_metadata` alongside `skill_spaces`.
    let shared_rec = fixture
        .canonical
        .read_space(consented_shared_space)
        .await
        .unwrap();
    let foreign_skill_target =
        NoteId::from_bytes([0xD5, 0x6C, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                shared_rec.scope.clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_rec.scope.clone(),
                    actor: skill_human.auth().principal().clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 0x6C, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0x6C; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: foreign_skill_target.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "shared-budget-target-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: shared-budget-target-skill\ndescription: Target\n---\nSkill body\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let mut ready_skill_links = vec![
        // Item 0 (`Rejected` in `consented_shared`) records `space_metadata` first;
        // item 1 (`Ready` targeting foreign `Skill` in `consented_shared`) then
        // forces promotion to `skill_spaces` on post-plan `BudgetExceeded`,
        // superseding `space_metadata` so the Space never retains both.
        json!({
            "from": foreign_note_id,
            "relation": "references",
            "to": NoteId::from_bytes([0xFD; 16]),
        }),
        json!({
            "from": foreign_note_id,
            "relation": "references",
            "to": foreign_skill_target,
        }),
    ];
    for i in 0..89 {
        ready_skill_links.push(json!({
            "from": src_id,
            "relation": "mentions",
            "toTitle": format!("{long_title}-s-{i}"),
        }));
    }
    let lm_skill_auth = skill_human
        .auth()
        .for_agent_run(
            inst_prop_run_id.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            skill_human.auth().spaces().clone(),
        )
        .unwrap();
    lm_skill_auth
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let (lm_skill_err, lm_skill_egress) = *local
        .registry
        .call_personal_tool_with_egress_for_test(
            ability_probe_ctx(local, lm_skill_auth.clone(), 120),
            inst_prop_binding.clone(),
            "link_many",
            json!({ "links": ready_skill_links }),
        )
        .await
        .err()
        .expect("oversized link_many targeting foreign Skill must fail BudgetExceeded");
    assert!(
        matches!(
            lm_skill_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: oversized link_many targeting foreign Skill must fail BudgetExceeded, got {lm_skill_err:?}"
    );
    assert!(
        lm_skill_egress
            .class_scopes
            .iter()
            .any(|c| { c.space_id == *consented_shared_space && c.class == DocClass::Skill })
            && lm_skill_egress.disclosed_notes.is_empty(),
        "pg={pg}: post-plan BudgetExceeded targeting foreign Skill must preserve foreign Skill class scope with empty disclosed_notes, got {lm_skill_egress:?}"
    );

    // 7. `directory.rs:250` hidden `record_folder_origin` on first-page foreign project
    //    must still emit `space_metadata` witness + external read taint.
    let hide_dir_registry = ToolRegistry::new(
        Arc::new(ControlPlane::new(local.provider.clone())),
        Arc::new(HookedCatalog {
            inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
                fixture.canonical.clone(),
            ))),
            hide_folder_space: Some(consented_shared_space.clone()),
            fail_system_skill_budget: false,
            fail_locate_note_transient: None,
            settlement: None,
        }),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let dir_auth = ability_skill_run(skill_human, personal, 117);
    let dir_res = hide_dir_registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, dir_auth.clone(), 117),
            "list_notes",
            json!({ "project": format!("{}/shared-ep-proj", consented_shared_slug) }),
        )
        .await
        .expect(
            "hidden record_folder_origin on first-page foreign project must return empty listing",
        );
    assert_eq!(
        dir_res.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(
        dir_res.egress.spaces().contains(consented_shared_space),
        "pg={pg}: hidden record_folder_origin must record foreign Space scope, got {:?}",
        dir_res.egress
    );
    assert!(
        dir_auth.taint().has_external_read(),
        "pg={pg}: hidden record_folder_origin must commit external read taint"
    );
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
async fn exercise_ability_egress_step_8(
    pg: bool,
    fixture: &RuntimeFixture,
    local: &super::runtime_ability_cases::LoopbackProvider,
    personal: &SpaceContext,
    actor: &PrincipalId,
    skill_human: &AccountContext,
    inst_space_id: &SpaceId,
    proj_handle: &str,
    proj_id: &FolderId,
    foreign_note_id: &NoteId,
    inst_prop_run_id: &AgentRunId,
    inst_prop_binding: &notarium_agents::mcp::PersonalToolInvocation,
) {
    // 8a. `Instance` Space witness/cursor SSOT:
    //  - unscoped `list_abilities(limit: 1)` cursor + `space: <inst>` -> `ResourceNotFound`
    //    (no `CursorScopeMismatch` slug oracle);
    //  - `space: <inst>` + `project: <primary_proj>` -> `ScopeMismatch` + `skill_spaces(Instance)` + zero taint;
    //  - default-scope `list_abilities(q: "zzz...")` and `get_ability("zzz...")` -> emit `skill_spaces(Instance)` + zero taint.
    let page1_auth = ability_skill_run(skill_human, personal, 118);
    let page1 = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, page1_auth.clone(), 118),
            "list_abilities",
            json!({ "limit": 1 }),
        )
        .await
        .expect("unscoped list_abilities(limit: 1) must succeed");
    let unscoped_cursor = page1.structured_content["nextCursor"]
        .as_str()
        .expect("list_abilities(limit: 1) must emit nextCursor");
    let cur_inst_auth = page1_auth.clone();
    assert!(
        !cur_inst_auth.taint().has_external_read(),
        "pg={pg}: unscoped page1 across primary+Instance must not taint caller"
    );
    let (cur_inst_err, cur_inst_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, cur_inst_auth.clone(), 119),
            "list_abilities",
            json!({
                "cursor": unscoped_cursor,
                "space": inst_space_id.as_str(),
                "limit": 1,
            }),
        )
        .await
        .err()
        .expect("unscoped cursor with explicit Instance space must fail");
    assert!(
        matches!(
            cur_inst_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: unscoped cursor + space=<inst> must collapse to ResourceNotFound, got {cur_inst_err:?}"
    );
    assert!(cur_inst_egress.is_empty());
    assert!(!cur_inst_auth.taint().has_external_read());

    let scope_mis_auth = ability_skill_run(skill_human, personal, 120);
    let (scope_mis_err, scope_mis_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, scope_mis_auth.clone(), 120),
            "list_abilities",
            json!({
                "space": inst_space_id.as_str(),
                "project": proj_handle,
            }),
        )
        .await
        .err()
        .expect("explicit Instance space + primary project must fail ScopeMismatch");
    assert!(
        matches!(
            scope_mis_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::ScopeMismatch
        ),
        "pg={pg}: expected ScopeMismatch, got {scope_mis_err:?}"
    );
    assert!(
        scope_mis_egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: ScopeMismatch with explicit Instance space must emit Skill class scope for Instance, got {scope_mis_egress:?}"
    );
    assert!(!scope_mis_auth.taint().has_external_read());

    let def_miss_auth = ability_skill_run(skill_human, personal, 121);
    let def_miss = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, def_miss_auth.clone(), 121),
            "list_abilities",
            json!({ "q": "zzz-nonexistent-default-scope" }),
        )
        .await
        .expect("default-scope empty list_abilities must succeed");
    assert!(
        def_miss
            .egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: default-scope list_abilities scanning Instance must emit Skill class scope for Instance, got {:?}",
        def_miss.egress
    );
    assert!(!def_miss_auth.taint().has_external_read());

    let slug_miss_auth = ability_skill_run(skill_human, personal, 122);
    let (slug_miss_err, slug_miss_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, slug_miss_auth.clone(), 122),
            "get_ability",
            json!({ "ref": "zzz-nonexistent-slug" }),
        )
        .await
        .err()
        .expect("missing slug get_ability must fail ResourceNotFound");
    assert!(matches!(
        slug_miss_err,
        PortError::Domain(DomainError::ResourceNotFound)
    ));
    assert!(
        slug_miss_egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: slug lookup miss scanning Instance must emit Skill class scope for Instance, got {slug_miss_egress:?}"
    );
    assert!(!slug_miss_auth.taint().has_external_read());

    // 8b. `pack_attached_skills` budget-dropped `else` branch and attached-skill Instance witnesses:
    //  (i) primary-Space project-scoped role attaching primary Space-scoped skill ->
    //      retains exact `NoteEgressWitness` for the Space-scoped skill;
    //  (ii) primary-Space roles invoked by explicit `note:<primary>:<id>` (so `resolve_ability`
    //       never pre-witnesses `Instance`), independently verifying `resolve_attached_skills_inner`
    //       for (a) a `Slug` falling back to `System` and (b) a missing `Instance` `Note` ref.
    let prim_space_skill_id =
        NoteId::from_bytes([0xD5, 9, 123, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let long_desc = "D".repeat(400);
    let long_body = "B".repeat(1200);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                personal.scope().clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 123, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA7; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: prim_space_skill_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "primary-space-dropped-skill".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: skill\nname: primary-space-dropped-skill\ndescription: {long_desc}\n---\n{long_body}\n"
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let prim_proj_role_id =
        NoteId::from_bytes([0xD5, 9, 124, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let prim_proj_role_body =
        "Project-scoped primary role body exceeding minimum activation budget. "
            .repeat(10)
            .trim_end()
            .to_owned();
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                personal.scope().clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 124, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA8; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: prim_proj_role_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: Some(proj_id.clone()),
                        suffix: ".abilities".into(),
                    },
                    slug: "primary-proj-drop-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: primary-proj-drop-role\ndescription: ProjRole\nskills:\n  - note:{}:{}\n---\n{prim_proj_role_body}\n",
                        personal.scope().space_id,
                        prim_space_skill_id
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let proj_role_tokens =
        notarium_core::document::estimate_conservative_tokens("primary-proj-drop-role")
            + notarium_core::document::estimate_conservative_tokens("ProjRole")
            + notarium_core::document::estimate_conservative_tokens(&prim_proj_role_body);
    let prim_drop_res = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, ability_skill_run(skill_human, personal, 124), 124),
            "use_role",
            json!({
                "role": "primary-proj-drop-role",
                "project": proj_handle,
                "budgetTokens": proj_role_tokens,
            }),
        )
        .await
        .expect("project-scoped primary role with exact budget must succeed");
    assert!(
        prim_drop_res.structured_content["skills"]
            .as_array()
            .unwrap()
            .is_empty()
            && prim_drop_res.structured_content["omittedSkills"]
                .as_array()
                .unwrap()
                .is_empty()
    );
    assert!(
        prim_drop_res
            .egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: personal.scope().space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: budget-dropped primary Space skill must retain primary Skill class scope, got {:?}",
        prim_drop_res.egress
    );

    //  (ii-a) primary-Space role invoked by explicit `note:<primary>:<id>` attaching ONLY
    //         a `Slug` falling back to `System` -> `resolve_attached_skills_inner` independently
    //         scans & witnesses `skill_spaces(Instance)` + `system_ability` with zero taint.
    let attach_sys_role_id =
        NoteId::from_bytes([0xD5, 9, 125, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                personal.scope().clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 125, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA9; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: attach_sys_role_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "primary-attach-sys-slug-role".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: role\nname: primary-attach-sys-slug-role\ndescription: SysSlugProbe\nskills:\n  - research-evidence\n---\nRole checking Instance scan on Slug fallback to System.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let attach_sys_auth = ability_skill_run(skill_human, personal, 125);
    let attach_sys_res = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, attach_sys_auth.clone(), 125),
            "use_role",
            json!({
                "role": format!("note:{}:{}", personal.scope().space_id, attach_sys_role_id),
                "budgetTokens": 4000,
            }),
        )
        .await
        .expect("explicit-ref primary role with attached System slug must succeed");
    assert!(
        attach_sys_res
            .egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: attached Slug fallback to System must record Skill class scope for Instance, got {:?}",
        attach_sys_res.egress
    );
    assert!(
        attach_sys_res.egress.system_ability,
        "pg={pg}: attached Slug fallback to System must set system_ability witness"
    );
    assert!(
        !attach_sys_auth.taint().has_external_read(),
        "pg={pg}: scanning Instance for attached Slug must not mark external read taint"
    );

    //  (ii-b) primary-Space role invoked by explicit `note:<primary>:<id>` attaching ONLY
    //         a missing `Instance` `Note` link -> `resolve_attached_skills_inner` independently
    //         witnesses `skill_spaces(Instance)` with zero external taint.
    let attach_inst_role_id =
        NoteId::from_bytes([0xD5, 9, 126, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let missing_inst_skill_id =
        NoteId::from_bytes([0xD5, 9, 126, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                skill_human.auth().clone(),
                personal.scope().clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xD5, 9, 126, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xAA; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: attach_inst_role_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "primary-attach-inst-miss-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: primary-attach-inst-miss-role\ndescription: InstMissProbe\nskills:\n  - note:{}:{}\n---\nRole checking Instance witness on missing Instance Note ref.\n",
                        inst_space_id, missing_inst_skill_id
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let attach_inst_auth = ability_skill_run(skill_human, personal, 126);
    let attach_inst_res = local
        .registry
        .call_tool_with_egress_for_test(
            ability_probe_ctx(local, attach_inst_auth.clone(), 126),
            "use_role",
            json!({
                "role": format!("note:{}:{}", personal.scope().space_id, attach_inst_role_id),
                "budgetTokens": 4000,
            }),
        )
        .await
        .expect("explicit-ref primary role with missing Instance note link must succeed");
    assert!(
        attach_inst_res
            .egress
            .class_scopes
            .contains(&notarium_core::ports::ClassEgressScope {
                space_id: inst_space_id.clone(),
                project: None,
                class: DocClass::Skill,
            }),
        "pg={pg}: missing Instance attached Note link must record Skill class scope for Instance, got {:?}",
        attach_inst_res.egress
    );
    assert!(
        !attach_inst_auth.taint().has_external_read(),
        "pg={pg}: missing Instance attached Note link must not mark external read taint"
    );

    // 8c. `LinkMany` proposal transient error must roll back cleanly (empty egress + zero external taint).
    let transient_lm_registry = ToolRegistry::new(
        Arc::new(ControlPlane::new(local.provider.clone())),
        Arc::new(HookedCatalog {
            inner: Arc::new(SystemAbilityCatalog::new(Arc::new(
                fixture.canonical.clone(),
            ))),
            hide_folder_space: None,
            fail_system_skill_budget: false,
            fail_locate_note_transient: Some(foreign_note_id.clone()),
            settlement: None,
        }),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let lm_transient_auth = skill_human
        .auth()
        .for_agent_run(
            inst_prop_run_id.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            skill_human.auth().spaces().clone(),
        )
        .unwrap();
    lm_transient_auth
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let (lm_tr_err, lm_tr_egress) = *transient_lm_registry
        .call_personal_tool_with_egress_for_test(
            ability_probe_ctx(local, lm_transient_auth.clone(), 127),
            inst_prop_binding.clone(),
            "link_many",
            json!({
                "links": [
                    { "from": foreign_note_id, "relation": "references", "toTitle": "Transient Target" }
                ]
            }),
        )
        .await
        .err()
        .expect("transient locate_notes failure in link_many proposal must fail");
    assert!(
        matches!(lm_tr_err, PortError::Unavailable(_)),
        "pg={pg}: expected Unavailable on transient link_many failure, got {lm_tr_err:?}"
    );
    assert!(
        lm_tr_egress.is_empty(),
        "pg={pg}: transient link_many failure must leave empty egress, got {lm_tr_egress:?}"
    );
    assert!(
        !lm_transient_auth.taint().has_external_read(),
        "pg={pg}: transient link_many failure must not commit TAINT_EXTERNAL_SPACE"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_egress_overflow_aborts_create_notes_and_chat_turn() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_egress_overflow_aborts_create_notes_and_chat_turn(
        false,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_egress_overflow_aborts_create_notes_and_chat_turn() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_egress_overflow_aborts_create_notes_and_chat_turn(
        true,
    ))
    .await;
}

async fn exercise_egress_overflow_aborts_create_notes_and_chat_turn(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "egress_overflow_abort").await;
    let human = fresh_human(&fixture).await;
    let actor = human.auth().principal().clone();
    let personal = fixture.personal_scope().await;
    let personal_rec = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &human, &listener, 0xE8, true).await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        1,
        ProviderAttachmentTarget::Space(personal.scope().space_id.clone()),
        BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        2,
        ProviderAttachmentTarget::Personal {
            owner: actor.clone(),
            space: personal.scope().space_id.clone(),
        },
        BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]),
    )
    .await;

    let proj_id = FolderId::from_bytes([0xE8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal_rec.scope.clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: proj_id.clone(),
            parent: Some(personal_rec.root_folder_id.clone()),
            slug: "overflow-proj".into(),
            display_name: "Overflow Proj".into(),
            is_project: true,
            project_slug: Some("overflow-proj".into()),
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let proj_handle = format!("{}/overflow-proj", personal_rec.slug);
    let proj_b_id = FolderId::from_bytes([0xE8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: proj_b_id.clone(),
            parent: None,
            slug: "overflow-proj-b".into(),
            display_name: "Overflow Proj B".into(),
            is_project: true,
            project_slug: Some("overflow-proj-b".into()),
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    // Seed target notes in `proj_id` (within inherited scope) and `proj_b_id` (513th class scope),
    // plus an editable note #1025 for the 1024-disclosed-notes pre-commit check.
    let target_a = NoteId::from_bytes([0xE8, 0xA0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let target_b = NoteId::from_bytes([0xE8, 0xB0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let edit_target = NoteId::from_bytes([0xE8, 0xC0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    for (idx, (nid, parent, slug, title)) in [
        (target_a.clone(), proj_id.clone(), "target-a", "Target A"),
        (target_b.clone(), proj_b_id.clone(), "target-b", "Target B"),
        (
            edit_target.clone(),
            proj_id.clone(),
            "edit-1025",
            "Edit 1025",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        fixture
            .canonical
            .create_note(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xE9, idx as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xE8; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: nid,
                        parent: Some(parent),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: format!("# {title}\n\nOriginal body.\n"),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }

    // Build an inherited branch scope already at MAX_CLASS_SCOPES (512) containing `proj_id`
    // (NOT `proj_b_id`), so items 0 & 1 fit while item 2 linking to `target_b` hits 513.
    let mut full_classes_scope = BranchEgressScope::default();
    full_classes_scope.insert_class_scope(notarium_core::ports::ClassEgressScope {
        space_id: personal.scope().space_id.clone(),
        project: Some(proj_id.clone()),
        class: DocClass::UserDoc,
    });
    for idx in 1u16..BranchEgressScope::MAX_CLASS_SCOPES as u16 {
        let mut fb = [0xE7u8; 16];
        fb[14] = (idx >> 8) as u8;
        fb[15] = (idx & 0xFF) as u8;
        full_classes_scope.insert_class_scope(notarium_core::ports::ClassEgressScope {
            space_id: personal.scope().space_id.clone(),
            project: Some(FolderId::from_bytes(fb)),
            class: DocClass::UserDoc,
        });
    }
    assert_eq!(
        full_classes_scope.class_scopes.len(),
        BranchEgressScope::MAX_CLASS_SCOPES
    );

    // Seed 1,024 real active notes in `proj_id` (4 batches of 256) so an inherited
    // branch scope at `MAX_DISCLOSED_NOTES` passes live `acquire_egress` cleanly.
    let mut full_disclosed_scope = BranchEgressScope::default();
    for chunk in 0u16..4 {
        let mut batch = Vec::with_capacity(256);
        for offset in 0u16..256 {
            let idx = chunk * 256 + offset;
            let mut nb = [0xE6u8; 16];
            nb[14] = (idx >> 8) as u8;
            nb[15] = (idx & 0xFF) as u8;
            let nid = NoteId::from_bytes(nb);
            full_disclosed_scope.insert_disclosed_note(NoteRef {
                space_id: personal.scope().space_id.clone(),
                note_id: nid.clone(),
            });
            batch.push(notarium_canonical::changes::SyntheticNoteSpec {
                note_id: nid,
                parent_folder: Some(proj_id.clone()),
                slug: format!("disclosed-{idx:04}"),
                title: format!("Disclosed {idx}"),
                doc_class: DocClass::UserDoc,
                lifecycle: notarium_core::model::Lifecycle::Active,
                carrier: format!("# Disclosed {idx}\n"),
                fields: Default::default(),
            });
        }
        fixture
            .canonical
            .commit_synthetic_note_batch_for_test(
                personal.scope(),
                personal_rec.active_epoch,
                &actor,
                batch,
            )
            .await
            .unwrap();
    }
    assert_eq!(
        full_disclosed_scope.disclosed_notes.len(),
        BranchEgressScope::MAX_DISCLOSED_NOTES
    );

    let make_overflow_payload = |prefix: &str| {
        json!({
            "project": proj_handle,
            "notes": [
                {
                    "title": format!("{prefix}-0"),
                    "body": "Links within already-admitted project.",
                    "links": [{ "relation": "references", "to": target_a }],
                },
                {
                    "title": format!("{prefix}-1"),
                    "body": "Second item within already-admitted project.",
                    "links": [{ "relation": "references", "to": target_a }],
                },
                {
                    "title": format!("{prefix}-2"),
                    "body": "Third item adds 513th class scope and must abort before item 0 commits.",
                    "links": [{ "relation": "references", "to": target_b }],
                }
            ],
        })
    };

    // 1. Direct `create_notes` must detect cumulative egress overflow BEFORE item 0 commits:
    //    MUST fail closed with exact `BudgetExceeded` (never `Unknown` or `Ok`) and leave
    //    `SpaceSeq` unchanged with zero created notes.
    let seq_before_direct = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    let direct_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let direct_err = local
        .registry
        .call_tool_with_inherited_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(direct_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xEA; 16]),
            },
            Some(full_classes_scope.clone()),
            "create_notes",
            make_overflow_payload("DirectOverflow"),
        )
        .await
        .err()
        .expect("direct create_notes overflowing MAX_CLASS_SCOPES must fail closed (never Ok)");
    assert!(
        matches!(
            direct_err.0,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: direct create_notes overflow must fail cleanly with BudgetExceeded before committing, got {:?}",
        direct_err.0
    );
    assert_eq!(
        fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_before_direct,
        "pg={pg}: direct create_notes overflow must commit zero notes (SpaceSeq unchanged)"
    );

    // 1b. Direct `edit_note` on a branch already holding 1024 disclosed notes MUST fail
    //     with `BudgetExceeded` before committing the edit (SpaceSeq unchanged).
    let edit_err = local
        .registry
        .call_tool_with_inherited_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(direct_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xEA, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            Some(full_disclosed_scope.clone()),
            "edit_note",
            json!({
                "ref": edit_target,
                "operation": "append",
                "content": "\nMust never commit.\n",
            }),
        )
        .await
        .err()
        .expect("direct edit_note overflowing 1024 disclosed_notes must fail BudgetExceeded");
    assert!(
        matches!(
            edit_err.0,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: direct edit_note at 1024 disclosed_notes must fail BudgetExceeded, got {:?}",
        edit_err.0
    );
    assert_eq!(
        fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_before_direct,
        "pg={pg}: direct edit_note overflow must leave SpaceSeq unchanged"
    );

    // 1c. `remember_about_user` and `remember_about_project` WITHOUT `versionToken`
    //     on a branch already at 512 `class_scopes` MUST fail pre-commit with
    //     `BudgetExceeded` (SpaceSeq unchanged, zero orphaned memory writes).
    for (idx, (tool, args)) in [
        (
            2u8,
            (
                "remember_about_user",
                json!({ "category": "preferences", "observation": "Must never commit user memory." }),
            ),
        ),
        (
            3u8,
            (
                "remember_about_project",
                json!({
                    "project": proj_handle,
                    "category": "decisions",
                    "observation": "Must never commit project memory.",
                }),
            ),
        ),
    ] {
        let mem_err = local
            .registry
            .call_tool_with_inherited_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(direct_run_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xEA, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                Some(full_classes_scope.clone()),
                tool,
                args,
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("pg={pg}: {tool} without versionToken at 512 class_scopes must fail BudgetExceeded"));
        assert!(
            matches!(
                mem_err.0,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "pg={pg}: {tool} without versionToken at 512 class_scopes must fail BudgetExceeded pre-commit, got {:?}",
            mem_err.0
        );
        assert_eq!(
            fixture
                .canonical
                .read_space(&personal.scope().space_id)
                .await
                .unwrap()
                .last_seq,
            seq_before_direct,
            "pg={pg}: {tool} overflow must commit zero canonical writes"
        );
    }

    // 1d. Cross-project `move_note` on a branch already at 512 `class_scopes`
    //     (containing source `proj_id`, NOT destination `proj_b_id`) MUST fail
    //     pre-commit with `BudgetExceeded` (SpaceSeq unchanged).
    let move_note_err = local
        .registry
        .call_tool_with_inherited_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(direct_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xEA, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            Some(full_classes_scope.clone()),
            "move_note",
            json!({
                "ref": edit_target,
                "toFolder": "overflow-proj-b",
            }),
        )
        .await
        .err()
        .expect("cross-project move_note overflowing 512 class_scopes must fail BudgetExceeded");
    assert!(
        matches!(
            move_note_err.0,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: cross-project move_note at 512 class_scopes must fail BudgetExceeded pre-commit, got {:?}",
        move_note_err.0
    );
    assert_eq!(
        fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_before_direct,
        "pg={pg}: cross-project move_note overflow must commit zero canonical writes"
    );

    // 1e. `rename_folder` & `move_folder` on a branch at 256 `folder_scopes` without
    //     `(space, None)` MUST fail pre-commit with `BudgetExceeded` (SpaceSeq unchanged).
    let sub_docs_id = FolderId::from_bytes([0xE8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
    let sub_dest_id = FolderId::from_bytes([0xE8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4]);
    for (fid, slug) in [(&sub_docs_id, "sub-docs"), (&sub_dest_id, "sub-dest")] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: personal.scope().clone(),
                active_epoch: personal_rec.active_epoch,
                folder_id: fid.clone(),
                parent: Some(proj_id.clone()),
                slug: slug.into(),
                display_name: slug.into(),
                is_project: false,
                project_slug: None,
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let mut full_folders_scope = BranchEgressScope::default();
    full_folders_scope.insert_folder_scope(notarium_core::ports::FolderEgressScope {
        space_id: personal.scope().space_id.clone(),
        project: Some(proj_id.clone()),
    });
    for idx in 1u16..BranchEgressScope::MAX_FOLDER_SCOPES as u16 {
        let mut fb = [0xE5u8; 16];
        fb[14] = (idx >> 8) as u8;
        fb[15] = (idx & 0xFF) as u8;
        full_folders_scope.insert_folder_scope(notarium_core::ports::FolderEgressScope {
            space_id: personal.scope().space_id.clone(),
            project: Some(FolderId::from_bytes(fb)),
        });
    }
    assert_eq!(
        full_folders_scope.folder_scopes.len(),
        BranchEgressScope::MAX_FOLDER_SCOPES
    );
    let seq_before_folder_ops = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    let proj_ref = notarium_core::model::FolderRef {
        space_id: personal.scope().space_id.clone(),
        folder_id: proj_id.clone(),
    };
    for (idx, (tool, args)) in [
        (
            5u8,
            (
                "rename_folder",
                json!({ "folder": "overflow-proj/sub-docs", "name": "sub-guides" }),
            ),
        ),
        (
            6u8,
            (
                "move_folder",
                json!({ "folder": "overflow-proj/sub-docs", "toFolder": "overflow-proj/sub-dest" }),
            ),
        ),
        (
            7u8,
            (
                "rename_folder",
                json!({ "project": proj_handle, "folder": "sub-docs", "name": "sub-guides-proj" }),
            ),
        ),
    ] {
        let folder_err = local
            .registry
            .call_tool_with_inherited_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(direct_run_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xEA, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                Some(full_folders_scope.clone()),
                tool,
                args,
            )
            .await
            .err()
            .unwrap_or_else(|| {
                panic!("pg={pg}: {tool} (case {idx}) at 256 folder_scopes must fail BudgetExceeded")
            });
        assert!(
            matches!(
                folder_err.0,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "pg={pg}: {tool} (case {idx}) at 256 folder_scopes must fail BudgetExceeded pre-commit, got {:?}",
            folder_err.0
        );
        assert_eq!(
            fixture
                .canonical
                .read_space(&personal.scope().space_id)
                .await
                .unwrap()
                .last_seq,
            seq_before_folder_ops,
            "pg={pg}: {tool} (case {idx}) overflow must commit zero canonical writes"
        );
    }
    // Positive control: a strictly project-confined chat (`primary_project: Some(proj_ref)`)
    // operating inside its own already-recorded project MUST NOT require `(space, None)`
    // and succeeds cleanly at 256 `folder_scopes`.
    let confined_rename = local
        .registry
        .call_tool_with_inherited_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(direct_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(proj_ref),
                },
                request_key: CommandKey::from_bytes([
                    0xEA, 0x0A, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            Some(full_folders_scope),
            "rename_folder",
            json!({ "folder": "sub-docs", "name": "sub-docs-confined" }),
        )
        .await
        .expect("project-confined rename_folder inside already-recorded project must succeed");
    assert_eq!(
        confined_rename.structured_content["outcome"],
        json!("applied")
    );

    // 1f. ExternalMcp `create_notes` batch `[ok, PathConflict with links + idempotencyKey]`:
    //     item 0 committing must NOT clear item 1's tentative `create_link_targets` plan,
    //     so retrying item 1 with a fixed `fileName` and the SAME `idempotencyKey` succeeds
    //     instead of failing `IdempotencyKeyReused`.
    let ext_batch = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEA, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_notes",
            json!({
                "project": proj_handle,
                "notes": [
                    {
                        "title": "Batch Item Zero Ok",
                        "body": "Valid item zero.",
                    },
                    {
                        "title": "Batch Item One Colliding",
                        "body": "Collides with target-a.md.",
                        "fileName": "target-a.md",
                        "idempotencyKey": "item1-retryable-after-conflict",
                        "links": [{ "relation": "references", "to": edit_target }],
                    },
                ],
            }),
        )
        .await
        .expect("mixed ExternalMcp create_notes batch must return per-item results");
    assert_eq!(
        ext_batch.structured_content["results"][0]["ok"],
        json!(true)
    );
    assert_eq!(
        ext_batch.structured_content["results"][1]["ok"],
        json!(false)
    );
    assert_eq!(
        ext_batch.structured_content["results"][1]["error"],
        json!("path_conflict"),
        "pg={pg}: batch item 1 must fail specifically on path_conflict after planning links, got {:?}",
        ext_batch.structured_content["results"][1]
    );
    let ext_retry = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEA, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_notes",
            json!({
                "project": proj_handle,
                "notes": [
                    {
                        "title": "Batch Item One Fixed",
                        "body": "Fixed filename with same idempotencyKey.",
                        "fileName": "target-a-fixed.md",
                        "idempotencyKey": "item1-retryable-after-conflict",
                        "links": [{ "relation": "references", "to": edit_target }],
                    },
                ],
            }),
        )
        .await
        .expect("retrying uncommitted batch item with same idempotencyKey must not fail IdempotencyKeyReused");
    assert_eq!(
        ext_retry.structured_content["results"][0]["ok"],
        json!(true),
        "pg={pg}: fixed item 1 retry must succeed cleanly, got {:?}",
        ext_retry.structured_content
    );

    // 2. Proposal `create_notes` must NOT swallow `egress_overflowed` into `Ok(ProposedCreates)`.
    let prop_thread = ChatThreadId::from_bytes([0xE8, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let prop_run_id = AgentRunId::from_bytes([0xE8, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xEB; 16]),
                    hash: ContentDigest::from_bytes([0xEB; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: prop_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Overflow Proposal Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let prop_run_auth = human
        .auth()
        .for_agent_run(
            prop_run_id.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    fixture
        .canonical
        .claim_active_run(
            SpaceContext::new(prop_run_auth.clone(), personal.scope().clone(), budget()).unwrap(),
            notarium_core::ports::ClaimChatRun {
                thread: prop_thread.clone(),
                run: prop_run_id,
                expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    prop_run_auth
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let prop_binding = notarium_agents::mcp::PersonalToolInvocation {
        source: personal.scope().clone(),
        thread: prop_thread,
        leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
        owner: human.clone(),
    };
    let (prop_err, _) = *local
        .registry
        .call_personal_tool_with_inherited_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(prop_run_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xEC; 16]),
            },
            prop_binding,
            Some(full_classes_scope),
            "create_notes",
            make_overflow_payload("ProposalOverflow"),
        )
        .await
        .err()
        .expect("proposal create_notes overflowing MAX_CLASS_SCOPES must fail closed (never Ok)");
    assert!(
        matches!(
            prop_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: proposal create_notes overflow must fail BudgetExceeded, got {prop_err:?}"
    );

    // 3. Live `AgentRunSupervisor` chat turn on a branch that ALREADY holds 1024
    //    disclosed notes: invoking `edit_note` on note #1025 must abort BEFORE
    //    committing any edit via `failure.egress_overflowed` with
    //    `RunFailure::BudgetExceeded`, unchanged note body, and EXACTLY 1 provider
    //    completion request.
    let live_thread = ChatThreadId::from_bytes([0xE8, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xED; 16]),
                    hash: ContentDigest::from_bytes([0xED; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: live_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Live Overflow Abort Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let seed_run_id = AgentRunId::from_bytes([0xE8, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    let seed_run_auth = human
        .auth()
        .for_agent_run(
            seed_run_id.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let seed_run_ctx =
        SpaceContext::new(seed_run_auth, personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            seed_run_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: live_thread.clone(),
                run: seed_run_id.clone(),
                expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let seed_anchor = fixture
        .canonical
        .append_chat(
            seed_run_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([
                        0xEE, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xEE; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: live_thread.clone(),
                    parent: notarium_core::ids::ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Seeded branch".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(full_disclosed_scope.clone()),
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
    let seed_cleared = fixture
        .canonical
        .finish_run_if_queue_empty(
            seed_run_ctx,
            ChatRunRequest {
                thread: live_thread.clone(),
                expected_run: seed_run_id,
            },
        )
        .await
        .unwrap();
    assert_eq!(seed_cleared.outcome, FinishChatRunOutcome::Cleared);
    let human_entry = fixture
        .canonical
        .append_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: CommandKey::from_bytes([0xEE; 16]),
                    hash: ContentDigest::from_bytes([0xEE; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: live_thread.clone(),
                    parent: seed_anchor.seq,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Edit note 1025".into()),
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
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let model_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let model_calls_srv = Arc::clone(&model_calls);
    let tool_payload = json!({
        "ref": edit_target,
        "operation": "append",
        "content": "\nLive turn must never commit.\n",
    });
    let (gate_tx, mut gate_rx) =
        tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Receiver<()>>();
    let (subscribed_tx, subscribed_rx) = tokio::sync::oneshot::channel::<()>();
    gate_tx.send(subscribed_rx).unwrap();
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        loop {
            let mut stream = tokio::select! {
                _ = &mut done_rx => return,
                (stream, _body) = read_request(&listener) => stream,
            };
            let call_num = model_calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if let Ok(rx) = gate_rx.try_recv() {
                let _ = rx.await;
            }
            if call_num == 1 {
                send_ollama(
                    &mut stream,
                    json!({
                        "role": "assistant",
                        "tool_calls": [{
                            "function": {
                                "index": 0,
                                "name": "edit_note",
                                "arguments": tool_payload,
                            }
                        }]
                    }),
                    "tool_calls",
                )
                .await;
            } else {
                send_ollama(
                    &mut stream,
                    json!({ "role": "assistant", "content": "Prompt positive control OK." }),
                    "stop",
                )
                .await;
            }
        }
    });
    let run_owner = fresh_human(&fixture).await;
    let sub_owner = fresh_human(&fixture).await;
    let _run_id = supervisor
        .start(
            run_owner,
            StartChatRun {
                scope: personal.scope().clone(),
                thread: live_thread.clone(),
                expected_leaf: human_entry.seq,
                options: ChatRunOptions {
                    provider: Some(local.resource.id.clone()),
                    model: Some(local.model.clone()),
                    ..ChatRunOptions::default()
                },
            },
        )
        .await
        .unwrap();
    let mut sub = supervisor
        .subscribe(
            sub_owner,
            personal.scope().clone(),
            live_thread.clone(),
            None,
        )
        .await
        .unwrap()
        .expect("live chat run must have active stream subscription");
    let _ = subscribed_tx.send(());
    use notarium_agents::chats::stream::{RunFailure, RunTerminal, StreamRead};
    let mut failure_code: Option<RunFailure> = None;
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match sub.next().await {
                StreamRead::Delta(_) => {}
                StreamRead::Snapshot(cut) => match cut.terminal {
                    Some(RunTerminal::Failed { code }) => {
                        failure_code = Some(code);
                        break;
                    }
                    Some(RunTerminal::Finished) => {
                        panic!("pg={pg}: overflowing tool call must fail the live chat turn, not finish");
                    }
                    None => {}
                },
                StreamRead::Closed => break,
            }
        }
    })
    .await
    .expect("chat run subscription must terminate");
    let calls = model_calls.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        calls, 1,
        "pg={pg}: chats/run.rs must abort on egress_overflowed after 1 completion request (failure_code={failure_code:?})"
    );
    assert_eq!(
        failure_code,
        Some(RunFailure::BudgetExceeded),
        "pg={pg}: overflowing edit_note at 1024 disclosed_notes must abort specifically with RunFailure::BudgetExceeded"
    );
    let edit_after = fixture
        .canonical
        .get_note(
            personal.clone(),
            GetNote {
                note: edit_target,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        edit_after.document.explicit_read(personal.auth()).unwrap(),
        "# Edit 1025\n\nOriginal body.\n",
        "pg={pg}: live turn overflowing 1024 disclosed_notes must leave target note completely unchanged"
    );

    // 4. Pre-completion cumulative prompt+branch egress check:
    //    On a branch already at 1024 disclosed_notes, starting a turn whose
    //    prompt attaches a 1025th Skill role note must fail BEFORE calling
    //    `complete_step` (0 new HTTP requests, 0 new provider_call_log rows).
    //    Positive controls: 1023 + new role and 1024 + already-disclosed role
    //    both dispatch and finish cleanly.
    let role_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEF, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "role",
                "scope": { "kind": "space", "space": personal_rec.slug },
                "name": "overflow-role-1025",
                "description": "Role note 1025 for pre-completion egress cap check",
                "instructions": "Respond concisely.",
            }),
        )
        .await
        .expect("create_ability role must succeed");
    let role_ref_str = role_created.structured_content["ref"]
        .as_str()
        .expect("role ref string")
        .to_owned();
    let role_note_ref = match notarium_core::ports::AbilityIdentity::parse_mute_key(&role_ref_str)
        .expect("valid ability ref")
    {
        notarium_core::ports::AbilityIdentity::Note { note } => note,
        other => panic!("expected Note ability ref, got {other:?}"),
    };

    let mut scope_1023 = full_disclosed_scope.clone();
    scope_1023.disclosed_notes.pop_last();
    assert_eq!(
        scope_1023.disclosed_notes.len(),
        BranchEgressScope::MAX_DISCLOSED_NOTES - 1
    );
    let mut scope_1024_with_role = scope_1023.clone();
    scope_1024_with_role.insert_disclosed_note(role_note_ref);
    assert_eq!(
        scope_1024_with_role.disclosed_notes.len(),
        BranchEgressScope::MAX_DISCLOSED_NOTES
    );

    let count_provider_calls = || async {
        use sqlx::Connection;
        match &fixture.canonical_config.sql {
            SqlBackendConfig::Postgres { connect, .. } => {
                let mut conn = sqlx::PgConnection::connect_with(
                    &notarium_canonical::build_pg_connect_options(connect),
                )
                .await
                .unwrap();
                let count: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM v1_control.provider_call_log")
                        .fetch_one(&mut conn)
                        .await
                        .unwrap();
                conn.close().await.unwrap();
                count
            }
            SqlBackendConfig::Sqlite { data_root, .. } => {
                let ctrl_url = format!("sqlite:{}", data_root.control().display());
                let mut conn = sqlx::SqliteConnection::connect(&ctrl_url).await.unwrap();
                let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM provider_call_log")
                    .fetch_one(&mut conn)
                    .await
                    .unwrap();
                conn.close().await.unwrap();
                count
            }
        }
    };

    let inst_role_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEF, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "role",
                "scope": { "kind": "instance" },
                "name": "overflow-instance-role-65",
                "description": "Instance role for primary-space inclusive 64-space egress cap check",
                "instructions": "Respond concisely from Instance role.",
            }),
        )
        .await
        .expect("create_ability instance role must succeed");
    let inst_role_ref_str = inst_role_created.structured_content["ref"]
        .as_str()
        .expect("instance role ref string")
        .to_owned();
    let inst_role_note_ref =
        match notarium_core::ports::AbilityIdentity::parse_mute_key(&inst_role_ref_str)
            .expect("valid instance role ref")
        {
            notarium_core::ports::AbilityIdentity::Note { note } => note,
            other => panic!("expected Note instance ability ref, got {other:?}"),
        };
    let build_foreign_space_scope = |count: usize| {
        let mut scope = BranchEgressScope::default();
        for idx in 0..count {
            let mut sb = [0xF1u8; 16];
            sb[14] = (idx >> 8) as u8;
            sb[15] = (idx & 0xFF) as u8;
            scope.insert_folder_scope(notarium_core::ports::FolderEgressScope {
                space_id: SpaceId::from_bytes(sb),
                project: None,
            });
        }
        scope
    };
    let scope_62_foreign = build_foreign_space_scope(62);
    let scope_63_foreign = build_foreign_space_scope(63);
    let mut inst_role_delta = BranchEgressScope::default();
    inst_role_delta.insert_disclosed_note(inst_role_note_ref);
    assert!(
        BranchEgressScope::validate_merged(
            Some(&personal.scope().space_id),
            Some(&scope_62_foreign),
            Some(&inst_role_delta),
        )
        .is_ok(),
        "pg={pg}: 62 foreign spaces + Instance role + primary Space = 64 must pass"
    );
    assert!(
        matches!(
            BranchEgressScope::validate_merged(
                Some(&personal.scope().space_id),
                Some(&scope_63_foreign),
                Some(&inst_role_delta),
            ),
            Err(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidLimit
        ),
        "pg={pg}: 63 foreign spaces + Instance role + primary Space = 65 must fail InvalidLimit"
    );

    let cases = [
        (
            0x10u8,
            full_disclosed_scope,
            role_ref_str.clone(),
            false,
            false,
            Some(RunFailure::BudgetExceeded),
            "1024 + new role",
        ),
        (
            0x11u8,
            scope_1023,
            role_ref_str.clone(),
            false,
            true,
            None,
            "1023 + new role",
        ),
        (
            0x12u8,
            scope_1024_with_role,
            role_ref_str,
            false,
            true,
            None,
            "1024 + already-disclosed role",
        ),
        (
            0x13u8,
            scope_62_foreign,
            inst_role_ref_str.clone(),
            true,
            true,
            None,
            "62 foreign spaces + redacted model + Instance role",
        ),
        (
            0x14u8,
            scope_63_foreign,
            inst_role_ref_str,
            true,
            false,
            Some(RunFailure::Internal),
            "63 foreign spaces + redacted model + Instance role",
        ),
    ];
    for (tag, seed_scope, case_role_ref, redact_seeded, expect_finish, expected_failure, label) in
        cases
    {
        let thread =
            ChatThreadId::from_bytes([0xEF, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_chat(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xEF, tag, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([tag; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: actor.clone(),
                        project_folder: None,
                        title: format!("Prompt Cap {label}"),
                    },
                },
            )
            .await
            .unwrap();
        let seed_run =
            AgentRunId::from_bytes([0xEF, tag, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let mut seed_spaces = human.auth().spaces().clone();
        let base_grant = seed_spaces[&personal.scope().space_id].clone();
        for scope in &seed_scope.folder_scopes {
            seed_spaces
                .entry(scope.space_id.clone())
                .or_insert_with(|| base_grant.clone());
        }
        let seed_auth = EngineAuthContext::for_human(
            VerifiedHuman::attest(
                actor.clone(),
                GrantId::from_bytes([tag; 16]),
                seed_spaces.clone(),
                true,
            )
            .with_instance_space(human.auth().instance_space().cloned()),
        )
        .for_agent_run(
            seed_run.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            seed_spaces,
        )
        .unwrap();
        let seed_ctx = SpaceContext::new(seed_auth, personal.scope().clone(), budget()).unwrap();
        fixture
            .canonical
            .claim_active_run(
                seed_ctx.clone(),
                notarium_core::ports::ClaimChatRun {
                    thread: thread.clone(),
                    run: seed_run.clone(),
                    expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap();
        let seeded = fixture
            .canonical
            .append_chat(
                seed_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xEF, tag, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([tag.wrapping_add(1); 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: thread.clone(),
                        parent: notarium_core::ids::ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text("Seeded branch".into()),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: Some(seed_scope),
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
        assert_eq!(
            fixture
                .canonical
                .finish_run_if_queue_empty(
                    seed_ctx,
                    ChatRunRequest {
                        thread: thread.clone(),
                        expected_run: seed_run,
                    },
                )
                .await
                .unwrap()
                .outcome,
            FinishChatRunOutcome::Cleared
        );
        let prompt_entry = fixture
            .canonical
            .append_chat(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: CommandKey::from_bytes([
                            0xEF, tag, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([tag.wrapping_add(2); 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: thread.clone(),
                        parent: seeded.seq,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("Say hello".into()),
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
        if redact_seeded {
            let expected_thread_revision = prompt_entry
                .thread_revision
                .clone()
                .expect("prompt entry thread revision");
            fixture
                .canonical
                .redact_chat_entry(
                    personal.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: personal.scope().clone(),
                            actor: actor.clone(),
                            key: CommandKey::from_bytes([
                                0xEF, tag, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                            ]),
                            hash: ContentDigest::from_bytes([tag.wrapping_add(3); 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: notarium_core::ports::RedactChatEntry {
                            thread: thread.clone(),
                            entry: seeded.seq,
                            expected_thread_revision,
                        },
                    },
                )
                .await
                .unwrap();
        }

        let http_before = model_calls.load(std::sync::atomic::Ordering::SeqCst);
        let log_before = count_provider_calls().await;
        let case_gate_tx = if expect_finish {
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            gate_tx.send(rx).unwrap();
            Some(tx)
        } else {
            None
        };
        let run_owner = fresh_human(&fixture).await;
        let sub_owner = fresh_human(&fixture).await;
        let _ = supervisor
            .start(
                run_owner,
                StartChatRun {
                    scope: personal.scope().clone(),
                    thread: thread.clone(),
                    expected_leaf: prompt_entry.seq,
                    options: ChatRunOptions {
                        provider: Some(local.resource.id.clone()),
                        model: Some(local.model.clone()),
                        role: Some(case_role_ref),
                        ..ChatRunOptions::default()
                    },
                },
            )
            .await
            .unwrap();
        let sub_opt = supervisor
            .subscribe(sub_owner, personal.scope().clone(), thread.clone(), None)
            .await
            .unwrap();
        if let Some(tx) = case_gate_tx {
            let _ = tx.send(());
        }
        let terminal = if let Some(mut sub) = sub_opt {
            let mut found = None;
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    match sub.next().await {
                        StreamRead::Delta(_) => {}
                        StreamRead::Snapshot(cut) => {
                            if let Some(term) = cut.terminal {
                                found = Some(term);
                                break;
                            }
                        }
                        StreamRead::Closed => break,
                    }
                }
            })
            .await
            .expect("prompt egress cap test subscription must terminate");
            found
        } else {
            None
        };
        let http_after = model_calls.load(std::sync::atomic::Ordering::SeqCst);
        let log_after = count_provider_calls().await;
        let branch_after = fixture
            .canonical
            .read_chat(
                personal.clone(),
                ChatRead {
                    thread: thread.clone(),
                    leaf: ThreadEntrySeq::ZERO,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(16).unwrap(),
                },
            )
            .await
            .unwrap();
        if expect_finish {
            assert_eq!(
                terminal,
                Some(RunTerminal::Finished),
                "pg={pg} [{label}]: expected deterministic Finished terminal, got {terminal:?}"
            );
            assert!(
                branch_after.thread.head > prompt_entry.seq,
                "pg={pg} [{label}]: positive control must commit the model reply (head={:?}, prompt={:?})",
                branch_after.thread.head,
                prompt_entry.seq
            );
            assert_eq!(
                http_after,
                http_before + 1,
                "pg={pg} [{label}]: positive control must dispatch exactly 1 provider HTTP request"
            );
            assert_eq!(
                log_after,
                log_before + 1,
                "pg={pg} [{label}]: positive control must create exactly 1 provider_call_log row"
            );
        } else {
            if let Some(term) = &terminal {
                assert_eq!(
                    *term,
                    RunTerminal::Failed {
                        code: expected_failure.expect("expected failure code"),
                    },
                    "pg={pg} [{label}]: unexpected failure terminal"
                );
            }
            assert!(
                branch_after.thread.active_run.is_none(),
                "pg={pg} [{label}]: failed run must have cleared active_run"
            );
            assert_eq!(
                branch_after.thread.head, prompt_entry.seq,
                "pg={pg} [{label}]: overflowing turn must not append a model entry"
            );
            assert_eq!(
                http_after, http_before,
                "pg={pg} [{label}]: overflowing prompt+branch egress must send 0 provider HTTP requests"
            );
            assert_eq!(
                log_after, log_before,
                "pg={pg} [{label}]: overflowing prompt+branch egress must reserve 0 provider_call_log rows"
            );
        }
    }

    let _ = done_tx.send(());
    server.await.unwrap();
    supervisor.shutdown();
    fixture.close().await;
}
