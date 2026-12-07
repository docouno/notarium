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
        ProviderEgressRequest, RenameFolder, RenameNote, SearchQuery, SubmitUserChatInput,
        SubmitUserChatOutcome,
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
    assert_eq!(cleared, FinishChatRunOutcome::Cleared);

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
    assert_eq!(closing_ok, FinishChatRunOutcome::Cleared);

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
                None,
                None,
                None,
                PageLimit::new(10).unwrap(),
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
                None,
                None,
                Some(SpaceSeq::new(999_999).unwrap()),
                PageLimit::new(10).unwrap(),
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
    fixture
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
    scope_with_inst.space_metadata.insert(inst_space_id.clone());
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

    // 4. Renaming `.abilities` invalidates the 20-ability batch atomically.
    fixture
        .canonical
        .rename_folder(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id,
                    key: CommandKey::from_bytes([
                        0xC9, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xC9; 32]),
                },
                preconditions: Preconditions::default(),
                input: RenameFolder {
                    folder: personal_ab_dir,
                    name: "archived-abilities".into(),
                },
            },
        )
        .await
        .unwrap();
    let renamed_batch_err = fixture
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
            renamed_batch_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: renaming .abilities must fail closed in batch acquire_egress, got {:?}",
        renamed_batch_err.err()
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
                options,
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
            personal,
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
            .notes
            .iter()
            .any(|w| w.reference.note_id == hidden_id),
        "pg={pg}: authored toTitle must never record another note in egress witnesses"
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
    //    (a) under a consented primary provider (`local`), targeting a secondary
    //        Space with NO provider attachment (so `narrow_auth_for_provider` passes
    //        on `personal`, the tool runs, `provider_selection` on the secondary
    //        Space returns `ProviderConsentRequired`/`Unavailable`/`None`, and ONLY
    //        `ToolCallContext::collapse_hidden` collapses to `ResourceNotFound`),
    //        `get_note`, `link`, `edit_note`, `move_note`, and `remember_about_project`
    //        MUST all collapse to `ResourceNotFound`;
    //    (b) under consented provider (`UserDoc` only), `get_note` + mutators on
    //        unconsented `AgentMemory` note `hidden_id` collapse to `ResourceNotFound`;
    //    (c) project-scoped `InAppProvider` calling `remember_about_user` MUST return
    //        `ResourceNotFound` (not `SpaceReadOnly`);
    //    (d) paired positive controls: `get_ability("system:research")` without `Skill`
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
                        folder_id: proj_id,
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

    let ext_enc_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human,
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

    fixture.close().await;
}
