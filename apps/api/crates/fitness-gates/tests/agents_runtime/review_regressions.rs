//! Dual-DB (SQLite + PostgreSQL 16) regression and security-boundary tests.
use super::{
    real_reads::{DerivedReads, ProjectorHarness},
    runtime_ability_cases::{approve_disclosure, identity, loopback_provider},
    *,
};
use notarium_agents::{
    chats::{AgentRunSupervisor, ChatRunOptions, ExclusiveDataRoot, stream::StreamRead},
    mcp::{ConfirmProposedDiff, PersonalToolInvocation},
};
use notarium_canonical::CreateFolderSpec;
use notarium_core::{
    auth::{ChatAudience, SpaceKind},
    classes::DocClass,
    error::ValidationReason,
    model::NoteRef,
    ports::{
        AbilityIdentity, AccountMutation, AppendChat, ChatEntryKind, ChatInputBody, ChatPort,
        ChatProposalRead, ChatThreadKind, ClaimSchedule, ConfirmedEffectKind, CreateChat,
        CreateNote, CreateSchedule, CreateSpace, MintAndPurge, Mutation, NoteWritePort,
        Preconditions, ProviderAttachmentTarget, ProviderToolCall, ProviderToolCallId, RevokePat,
        RunLimits, ScheduleAbilitySelection, ScheduleClaim, ScheduleDefinition,
        SchedulePauseReason, SetAbilityMute, SubmitUserChatInput, SubmitUserChatOutcome,
    },
    value::Timestamp,
};
use notarium_search::{
    SearchDependencies, SearchEngine,
    config::{SearchConfig, VectorMode},
};
use std::time::Duration;
use tokio::{net::TcpListener, time::timeout};

const AGE_ARMOR: &str = "---\nclass: encrypted-note\n---\n# Secret Age Note\n\n```age\n\
-----BEGIN AGE ENCRYPTED FILE-----\n\
YWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBURWlGMHlwcXIrYnB2Y3FY\n\
TnlDVkpwTDdPdXdQZFZ3UEw3S1FFYkZET0NjCmhqYWJHWHdTTFE5YzNTNkx3Mmkr\n\
UzJUdTJmaXdRSEhzbGJCTjZCNDFGTEUKLS0tIFd5SnA5Ri85Rk9aaDdnSmRoZXEy\n\
V0lKY3dIZ1ljOE5JVmgzZGR3aHJjTmcK7s9ix86RtDMnTmjU8vkTTLdMW/73vqpS\n\
yPC8DpksHoMx+2Y=\n\
-----END AGE ENCRYPTED FILE-----\n```\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_encrypted_note_zero_leak_across_mcp_and_proposals() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_encrypted_note_zero_leak(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_encrypted_note_zero_leak_across_mcp_and_proposals() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_encrypted_note_zero_leak(true).await;
}

async fn exercise_encrypted_note_zero_leak(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "enc_zero_leak").await;
    let space = fixture.personal_scope().await;
    let proj_harness = ProjectorHarness::open(&fixture, "proj_enc_leak").await;
    let root = proj_harness.root.clone();
    let projection = proj_harness.projector.engine();
    let search = Arc::new(SearchEngine::start(
        SearchConfig::new(root, VectorMode::Disabled),
        SearchDependencies::new(Arc::new(fixture.canonical.clone()), projection.clone()),
    ));
    search.start_space(space.scope().clone()).unwrap();
    assert!(
        fixture
            .projections
            .real
            .set(DerivedReads {
                projection_calls: Default::default(),
                notes: projection.note_reads(),
                projection: projection.clone(),
                search: search.clone(),
            })
            .is_ok()
    );

    let owner = fixture.human.auth().principal().clone();
    let space_rec = fixture
        .canonical
        .read_space(&space.scope().space_id)
        .await
        .unwrap();
    let project_id = FolderId::from_bytes([0xE1; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: space.scope().clone(),
            active_epoch: space_rec.active_epoch,
            folder_id: project_id.clone(),
            parent: None,
            slug: "vault".into(),
            display_name: "Vault".into(),
            is_project: true,
            project_slug: Some("vault".into()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    let plain_note = NoteId::from_bytes([0xE2; 16]);
    let plain_created = fixture
        .canonical
        .create_note(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0xE2; 16]),
                    hash: ContentDigest::from_bytes([0xE2; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: plain_note.clone(),
                    parent: Some(project_id.clone()),
                    slug: "public-doc".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Public Doc\n\nvisible-sentinel-token\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    let enc_note = NoteId::from_bytes([0xE3; 16]);
    let enc_created = fixture
        .canonical
        .create_note(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0xE3; 16]),
                    hash: ContentDigest::from_bytes([0xE3; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: enc_note.clone(),
                    parent: Some(project_id.clone()),
                    slug: "secret-age-note".into(),
                    class: DocClass::EncryptedNote,
                    carrier: AGE_ARMOR.into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    projection
        .wait_for_projected(space.scope(), enc_created.receipt.seq(), &budget())
        .await
        .unwrap();

    let enc_id_str = enc_note.to_string();
    let plain_id_str = plain_note.to_string();
    let assert_no_enc_leak = |label: &str, payload: &Value| {
        let serialized = payload.to_string();
        assert!(
            !serialized.contains(&enc_id_str)
                && !serialized.contains("BEGIN AGE ENCRYPTED FILE")
                && !serialized.contains("secret-age-note")
                && !serialized.contains("Secret Age Note"),
            "pg={pg}: {label} leaked encrypted note data: {serialized}"
        );
    };

    // 1. All direct read/mutation MCP tools on EncryptedNote must fail closed
    //    with valid tool schemas reaching EncryptedNote hiding (ResourceNotFound).
    for (tag, tool, args) in [
        (1u8, "get_note", json!({"ref": enc_id_str})),
        (
            2,
            "edit_note",
            json!({"ref": enc_id_str, "operation": "append", "content": "hijack"}),
        ),
        (3, "delete_note", json!({"ref": enc_id_str})),
        (
            4,
            "move_note",
            json!({"ref": enc_id_str, "toFolder": "vault"}),
        ),
        (
            5,
            "rename_note",
            json!({"ref": enc_id_str, "title": "renamed-enc"}),
        ),
        (
            6,
            "link",
            json!({"from": enc_id_str, "to": plain_id_str, "relation": "references"}),
        ),
        (
            7,
            "link",
            json!({"from": plain_id_str, "to": enc_id_str, "relation": "references"}),
        ),
    ] {
        let res = call(&fixture, &fixture.human, tag, tool, args).await;
        assert!(
            matches!(res, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "pg={pg}: MCP `{tool}` on EncryptedNote must fail closed with ResourceNotFound, got {:?}",
            res.err()
        );
    }

    // 2. Listing, activity, search, and recall must return the plain note
    //    (positive control) while never exposing EncryptedNote metadata, IDs,
    //    title, or ciphertext.
    let vault_ref = format!("{}/vault", space_rec.slug);
    for (tag, tool, args, expect_plain) in [
        (10u8, "list_notes", json!({"project": vault_ref}), true),
        (
            12,
            "search",
            json!({"query": "visible-sentinel-token", "project": vault_ref}),
            true,
        ),
        (
            13,
            "search",
            json!({"query": "AGE ENCRYPTED", "project": vault_ref}),
            false,
        ),
        (
            14,
            "recall",
            json!({"query": "visible-sentinel-token", "project": vault_ref, "budgetTokens": 1000}),
            true,
        ),
        (
            15,
            "recall",
            json!({"query": "AGE ENCRYPTED", "project": vault_ref, "budgetTokens": 1000}),
            false,
        ),
    ] {
        let out = call(&fixture, &fixture.human, tag, tool, args)
            .await
            .unwrap();
        assert_no_enc_leak(tool, &out.structured_content);
        assert!(
            !out.content[0].text.contains(&enc_id_str)
                && !out.content[0].text.contains("BEGIN AGE ENCRYPTED FILE")
                && !out.content[0].text.contains("Secret Age Note"),
            "pg={pg}: {tool} rendered text leaked encrypted note"
        );
        if expect_plain {
            assert!(
                out.structured_content.to_string().contains(&plain_id_str),
                "pg={pg}: positive control `{tool}` must return visible plain note {plain_id_str}, got {}",
                out.structured_content
            );
        }
    }

    // 3. Staged `edit_note` proposal on a plain note that is subsequently
    //    encrypted via `mint_and_purge` must reject confirmation with zero leak.
    let thread = ChatThreadId::from_bytes([0xE4; 16]);
    let run = AgentRunId::from_bytes([0xE4; 16]);
    fixture
        .canonical
        .create_chat(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0xE4; 16]),
                    hash: ContentDigest::from_bytes([0xE4; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Enc proposal".into(),
                },
            },
        )
        .await
        .unwrap();
    let agent_auth = fixture
        .human
        .auth()
        .for_agent_run(
            run.clone(),
            space.scope().space_id.clone(),
            ChatAudience::Personal,
            fixture.human.auth().spaces().clone(),
        )
        .unwrap();
    let agent_ctx = SpaceContext::new(agent_auth.clone(), space.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            agent_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: thread.clone(),
                run: run.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    agent_auth.taint().mark_external_read();
    let req_key = CommandKey::from_bytes([0xE6; 16]);
    let edit_args = json!({"ref": plain_id_str, "operation": "append", "content": "after"});
    let model_entry = fixture
        .canonical
        .append_chat(
            agent_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0xE5; 16]),
                    hash: ContentDigest::from_bytes([0xE5; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Proposing edit".into()),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(req_key.as_str().into()).unwrap(),
                        name: "edit_note".into(),
                        arguments: edit_args.as_object().unwrap().clone().into_iter().collect(),
                    }],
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

    let enc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let enc_provider = loopback_provider(&fixture, &fixture.human, &enc_listener, 30, true).await;
    approve_disclosure(
        &fixture,
        &fixture.human,
        &enc_provider,
        35,
        ProviderAttachmentTarget::Personal {
            owner: owner.clone(),
            space: space.scope().space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Profile].into(),
    )
    .await;

    let proposal_res = enc_provider
        .registry
        .call_personal_tool(
            McpInvocationContext {
                account: AccountContext::new(agent_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: enc_provider.resource.id.clone(),
                    model: enc_provider.model.clone(),
                    primary_project: None,
                },
                request_key: req_key.clone(),
            },
            PersonalToolInvocation {
                source: space.scope().clone(),
                thread: thread.clone(),
                leaf: model_entry.seq,
                owner: fixture.human.clone(),
            },
            "edit_note",
            edit_args,
        )
        .await
        .unwrap();
    let staged = proposal_res.proposal().expect("tainted edit must propose");
    let tool_entry = fixture
        .canonical
        .append_chat(
            agent_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0xE7; 16]),
                    hash: ContentDigest::from_bytes([0xE7; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread.clone(),
                    parent: model_entry.seq,
                    kind: ChatEntryKind::Tool { call_id: req_key },
                    body: ChatInputBody::Text(proposal_res.content[0].text.clone()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: Some(staged.envelope().to_owned()),
                    proposed_effect: Some(staged.effect()),
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            },
        )
        .await
        .unwrap()
        .value;

    // Owner encrypts the target note via mint_and_purge before confirming the proposal.
    fixture
        .canonical
        .mint_and_purge(
            space.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes([0xE8; 16]),
                    hash: ContentDigest::from_bytes([0xE8; 32]),
                },
                preconditions: Preconditions::default(),
                input: MintAndPurge {
                    old_note: plain_note,
                    expected_revision: plain_created.value.revision,
                    new_note: NoteId::from_bytes([0xE9; 16]),
                    new_slug: Some("public-doc-encrypted".into()),
                    encrypted_carrier: AGE_ARMOR.into(),
                },
            },
        )
        .await
        .unwrap();

    let confirm = fixture
        .registry
        .apply_proposed_diff(
            fixture.human.clone(),
            ConfirmProposedDiff {
                source: space.scope().clone(),
                thread,
                entry: tool_entry.seq,
                proposal: staged.id(),
            },
        )
        .await;
    assert!(
        matches!(
            confirm,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: confirming staged edit after mint_and_purge must return ResourceNotFound, got {confirm:?}"
    );

    search.shutdown().await;
    proj_harness.shutdown().await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_shared_space_proposals_indirect_abilities_and_viewer_logout() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_shared_proposals_abilities_and_viewer_logout(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_shared_space_proposals_indirect_abilities_and_viewer_logout() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_shared_proposals_abilities_and_viewer_logout(true).await;
}

async fn exercise_shared_proposals_abilities_and_viewer_logout(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "shared_prop_ab_logout").await;
    let owner_id = fixture.human.auth().principal().clone();
    let shared = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: identity(&fixture, &fixture.human, 201).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xD1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared Guard Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let shared_ctx =
        SpaceContext::new(human.auth().clone(), shared.history.clone(), budget()).unwrap();
    let shared_rec = fixture
        .canonical
        .read_space(&shared.history.space_id)
        .await
        .unwrap();
    let shared_proj = FolderId::from_bytes([0xD9; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared.history.clone(),
            active_epoch: shared_rec.active_epoch,
            folder_id: shared_proj.clone(),
            parent: None,
            slug: "shared-proj".into(),
            display_name: "Shared Proj".into(),
            is_project: true,
            project_slug: Some("shared-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let shared_proj_ref = format!("{}/shared-proj", shared.slug);

    // (a) Personal thread anchored in a Shared Space must reject proposals at canonical
    //     storage (`append_chat`, `read_chat_proposal`) AND via `call_personal_tool`.
    let shared_thread = ChatThreadId::from_bytes([0xD2; 16]);
    let shared_run = AgentRunId::from_bytes([0xD2; 16]);
    fixture
        .canonical
        .create_chat(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xD2; 16]),
                    hash: ContentDigest::from_bytes([0xD2; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: shared_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Personal in Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let shared_agent_auth = human
        .auth()
        .for_agent_run(
            shared_run.clone(),
            shared.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let shared_agent_ctx =
        SpaceContext::new(shared_agent_auth.clone(), shared.history.clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            shared_agent_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: shared_thread.clone(),
                run: shared_run.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let shared_req_key = CommandKey::from_bytes([0xD5; 16]);
    let shared_create_args =
        json!({"project": shared_proj_ref, "title": "Blocked", "body": "Body"});
    let shared_model = fixture
        .canonical
        .append_chat(
            shared_agent_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xD3; 16]),
                    hash: ContentDigest::from_bytes([0xD3; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: shared_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Attempting shared proposal".into()),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(shared_req_key.as_str().into()).unwrap(),
                        name: "create_note".into(),
                        arguments: shared_create_args
                            .as_object()
                            .unwrap()
                            .clone()
                            .into_iter()
                            .collect(),
                    }],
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
    // Append an ordinary Tool entry in `shared_thread` before tainting the branch so we
    // have a genuine Tool entry to probe with `read_chat_proposal` under `ProposalHumanAccess::ReadOnly`.
    let shared_tool = fixture
        .canonical
        .append_chat(
            shared_agent_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xD6; 16]),
                    hash: ContentDigest::from_bytes([0xD6; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: shared_thread.clone(),
                    parent: shared_model.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: shared_req_key.clone(),
                    },
                    body: ChatInputBody::Text("plain-tool-result".into()),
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
    shared_agent_auth.taint().mark_external_read();

    let rejected_append = fixture
        .canonical
        .append_chat(
            shared_agent_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xD4; 16]),
                    hash: ContentDigest::from_bytes([0xD4; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: shared_thread.clone(),
                    parent: shared_tool.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: shared_req_key.clone(),
                    },
                    body: ChatInputBody::Text("proposal".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: Some("{\"v\":1}".into()),
                    proposed_effect: Some(ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            },
        )
        .await;
    assert!(
        matches!(
            rejected_append,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ),
        "pg={pg}: canonical append_chat with proposed_diff in Shared Space on current head must fail CrossSpaceTainted, got {rejected_append:?}"
    );
    let shared_branch = fixture
        .canonical
        .read_chat(
            SpaceContext::new(human.auth().clone(), shared.history.clone(), budget()).unwrap(),
            ChatRead {
                thread: shared_thread.clone(),
                leaf: shared_tool.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(20).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        shared_branch.entries.last().map(|e| e.seq),
        Some(shared_tool.seq),
        "pg={pg}: rejected Shared Space proposal append must not write an entry"
    );
    let shared_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let shared_provider = loopback_provider(&fixture, &human, &shared_listener, 180, true).await;
    let proposal_plane =
        notarium_control::service::ControlPlane::new(shared_provider.provider.clone());
    let proposal_ro_auth = ControlPort::revalidate_proposal_human(
        &proposal_plane,
        human.clone(),
        notarium_core::auth::ProposalHumanAccess::ReadOnly,
    )
    .await
    .unwrap();

    // Positive control: identical Tool proposal structure in Personal Space succeeds under ProposalHumanAccess::ReadOnly.
    let personal_scope = fixture.personal_scope().await;
    let pos_thread = ChatThreadId::from_bytes([0xC1; 16]);
    let pos_run = AgentRunId::from_bytes([0xC1; 16]);
    let pos_call_key = CommandKey::from_bytes([0xC2; 16]);
    fixture
        .canonical
        .create_chat(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xC1; 16]),
                    hash: ContentDigest::from_bytes([0xC1; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: pos_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Personal Proposal Positive Control".into(),
                },
            },
        )
        .await
        .unwrap();
    let pos_agent_auth = human
        .auth()
        .for_agent_run(
            pos_run.clone(),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let pos_agent_ctx = SpaceContext::new(
        pos_agent_auth.clone(),
        personal_scope.scope().clone(),
        budget(),
    )
    .unwrap();
    fixture
        .canonical
        .claim_active_run(
            pos_agent_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: pos_thread.clone(),
                run: pos_run,
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let pos_model = fixture
        .canonical
        .append_chat(
            pos_agent_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xC3; 16]),
                    hash: ContentDigest::from_bytes([0xC3; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: pos_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Personal proposal model".into()),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(pos_call_key.as_str().into()).unwrap(),
                        name: "create_note".into(),
                        arguments: json!({"title": "Ok", "body": "Body"})
                            .as_object()
                            .unwrap()
                            .clone()
                            .into_iter()
                            .collect(),
                    }],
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
    pos_agent_auth.taint().mark_external_read();
    let pos_tool = fixture
        .canonical
        .append_chat(
            pos_agent_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xC4; 16]),
                    hash: ContentDigest::from_bytes([0xC4; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: pos_thread.clone(),
                    parent: pos_model.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: pos_call_key.clone(),
                    },
                    body: ChatInputBody::Text("proposal".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: Some("{\"v\":1}".into()),
                    proposed_effect: Some(ConfirmedEffectKind::CreateNote),
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let pos_read = fixture
        .canonical
        .read_chat_proposal(
            SpaceContext::new(
                proposal_ro_auth.clone(),
                personal_scope.scope().clone(),
                budget(),
            )
            .unwrap(),
            ChatProposalRead {
                thread: pos_thread,
                entry: pos_tool.seq,
            },
        )
        .await
        .expect("pg positive control: ProposalHumanAccess::ReadOnly must read Tool proposal in Personal Space");
    assert_eq!(pos_read.call_id, pos_call_key);

    // Seed a structurally valid `chat_proposals` row directly in the Shared Space so
    // `read_chat_proposal` would SUCCEED if the `SpaceKind::Personal` guard were removed.
    let shared_last_seq = fixture
        .canonical
        .read_space(&shared.history.space_id)
        .await
        .unwrap()
        .last_seq;
    fixture
        .canonical
        .insert_diagnostic_chat_proposal_for_test(
            &shared.history.space_id,
            &shared_thread,
            shared_tool.seq,
            shared_model.seq,
            &shared_req_key,
            "create_note",
            "{\"v\":1}",
            shared_last_seq,
        )
        .await
        .unwrap();
    let rejected_read = fixture
        .canonical
        .read_chat_proposal(
            SpaceContext::new(proposal_ro_auth, shared.history.clone(), budget()).unwrap(),
            ChatProposalRead {
                thread: shared_thread.clone(),
                entry: shared_tool.seq,
            },
        )
        .await;
    assert!(
        matches!(
            rejected_read,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: read_chat_proposal on Shared Space with valid diagnostic row must still return ResourceNotFound, got {rejected_read:?}"
    );
    approve_disclosure(
        &fixture,
        &human,
        &shared_provider,
        185,
        ProviderAttachmentTarget::Space(shared.history.space_id.clone()),
        [DocClass::UserDoc].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &shared_provider,
        190,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared.history.space_id.clone(),
        },
        [DocClass::UserDoc].into(),
    )
    .await;
    let rejected_tool = shared_provider
        .registry
        .call_personal_tool(
            McpInvocationContext {
                account: AccountContext::new(shared_agent_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: shared_provider.resource.id.clone(),
                    model: shared_provider.model.clone(),
                    primary_project: None,
                },
                request_key: shared_req_key,
            },
            PersonalToolInvocation {
                source: shared.history.clone(),
                thread: shared_thread.clone(),
                leaf: shared_model.seq,
                owner: human.clone(),
            },
            "create_note",
            shared_create_args,
        )
        .await;
    assert!(
        matches!(
            rejected_tool,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ),
        "pg={pg}: tainted call_personal_tool in Shared Space must reject directly without proposing, got {:?}",
        rejected_tool.err()
    );

    // (b) Indirect mutation of `.abilities/*.md` via generic MCP note tools must return
    //     AbilityWriteForbidden; reserved system-ability names must return DuplicateKey.
    let created_ab = call(
        &fixture,
        &human,
        205,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "guarded-skill",
            "instructions": "Original instructions.",
            "scope": {"kind": "space", "space": shared.history.space_id},
        }),
    )
    .await
    .unwrap();
    let ab_note_id = created_ab.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let ab_ref = created_ab.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();

    for (tag, tool, args) in [
        (
            206u8,
            "edit_note",
            json!({"ref": ab_note_id, "operation": "append", "content": "sneaky"}),
        ),
        (207, "delete_note", json!({"ref": ab_note_id})),
        (
            208,
            "move_note",
            json!({"ref": ab_note_id, "toFolder": "other"}),
        ),
        (
            209,
            "rename_note",
            json!({"ref": ab_note_id, "title": "Renamed Bypass"}),
        ),
    ] {
        let err = call(&fixture, &human, tag, tool, args)
            .await
            .err()
            .expect("indirect mutation must fail");
        assert!(
            matches!(err, PortError::Domain(DomainError::AbilityWriteForbidden)),
            "pg={pg}: indirect `{tool}` on `.abilities/*.md` must return AbilityWriteForbidden, got {err:?}"
        );
    }

    let reserved_create = call(
        &fixture,
        &human,
        210,
        "create_ability",
        json!({
            "kind": "role",
            "name": "research",
            "instructions": "Shadow builtin.",
            "scope": {"kind": "space", "space": shared.history.space_id},
        }),
    )
    .await;
    assert!(
        matches!(
            reserved_create,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::DuplicateKey
        ),
        "pg={pg}: create_ability with reserved builtin name must return DuplicateKey, got {:?}",
        reserved_create.err()
    );
    let reserved_edit = call(
        &fixture,
        &human,
        211,
        "edit_ability",
        json!({"ref": ab_ref, "name": "grooming"}),
    )
    .await;
    assert!(
        matches!(
            reserved_edit,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::DuplicateKey
        ),
        "pg={pg}: edit_ability renaming to reserved builtin name must return DuplicateKey, got {:?}",
        reserved_edit.err()
    );

    // (c) Direct-mute of an approved schedule role pauses the schedule with RoleChanged.
    let role_created = call(
        &fixture,
        &human,
        212,
        "create_ability",
        json!({
            "kind": "role",
            "name": "keeper-mute-role",
            "instructions": "Run scheduled checks.",
            "scope": {"kind": "space", "space": shared.history.space_id},
        }),
    )
    .await
    .unwrap();
    let role_note_id =
        NoteId::parse(role_created.structured_content["noteId"].as_str().unwrap()).unwrap();
    let role_identity = AbilityIdentity::Note {
        note: NoteRef {
            space_id: shared.history.space_id.clone(),
            note_id: role_note_id,
        },
    };
    let candidate = fixture
        .control
        .schedule_ability_candidate(
            human.clone(),
            ScheduleAbilitySelection {
                space: shared.history.space_id.clone(),
                project: None,
                role: role_identity.clone(),
            },
        )
        .await
        .unwrap();
    let schedule_id = ScheduleId::from_bytes([0xD8; 16]);
    let next_slot = Timestamp::parse("2026-12-01T12:00:00Z").unwrap();
    let created_sched = fixture
        .control
        .create_schedule(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 213).await,
                input: CreateSchedule {
                    id: schedule_id.clone(),
                    definition: ScheduleDefinition {
                        space: shared.history.space_id.clone(),
                        project: None,
                        title: "Direct mute pause test".into(),
                        init_prompt: "Check status".into(),
                        cron: "0 0 12 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: candidate.approved_role.clone(),
                        limits: RunLimits {
                            max_steps: 2,
                            max_tokens: 4096,
                            timeout_ms: 10_000,
                        },
                    },
                    approved_skills: Vec::new(),
                    next_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    fixture
        .control
        .set_ability_mute(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 214).await,
                input: SetAbilityMute {
                    ability: role_identity,
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let prev_clock = fixture.storage.clock.0.swap(
        next_slot.unix_seconds() * 1000,
        std::sync::atomic::Ordering::SeqCst,
    );
    let claim_ctx = MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
        budget: budget(),
    };
    let claim_out = fixture
        .control
        .claim_schedule(
            claim_ctx,
            ClaimSchedule {
                schedule: schedule_id.clone(),
                slot: next_slot,
                current_role: candidate.approved_role.clone(),
                expected: created_sched.revision,
            },
        )
        .await
        .unwrap();
    fixture
        .storage
        .clock
        .0
        .store(prev_clock, std::sync::atomic::Ordering::SeqCst);
    assert!(
        matches!(
            claim_out,
            ScheduleClaim::Paused(SchedulePauseReason::RoleChanged)
        ),
        "pg={pg}: direct-muting an approved role must pause the schedule with RoleChanged, got {claim_out:?}"
    );

    // (d) Active viewer parked in `ChatSubscription::next()` wakes and closes immediately
    //     when its credential is revoked via `control.revoke_pat(...)`.
    let personal = fixture.personal_scope().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &fixture.human, &listener, 220, true).await;
    approve_disclosure(
        &fixture,
        &fixture.human,
        &local,
        225,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal.scope().space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Profile].into(),
    )
    .await;
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let live_thread = ChatThreadId::from_bytes([0xDA; 16]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xDA; 16]),
                    hash: ContentDigest::from_bytes([0xDA; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: live_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Viewer logout stream".into(),
                },
            },
        )
        .await
        .unwrap();
    let options = ChatRunOptions {
        provider: Some(local.resource.id.clone()),
        model: Some(local.model.clone()),
        limits: RunLimits {
            max_steps: 2,
            max_tokens: 16_384,
            timeout_ms: 30_000,
        },
        ..ChatRunOptions::default()
    };
    let submitted = supervisor
        .enqueue_input(
            fixture.human.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xDB; 16]),
                    hash: ContentDigest::from_bytes([0xDB; 32]),
                },
                id: PendingInputId::from_bytes([0xDB; 16]),
                thread: live_thread.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                body: "Hold stream open for viewer logout".into(),
                mentions_agent: true,
            },
            options,
        )
        .await
        .unwrap();
    assert!(matches!(
        submitted.outcome,
        SubmitUserChatOutcome::Appended(_)
    ));
    let (_held_socket, _) = timeout(Duration::from_secs(10), listener.accept())
        .await
        .unwrap()
        .unwrap();

    // Create a second independent PAT for the viewer, park it in `subscription.next()`,
    // then revoke that PAT while parked.
    let viewer_pat = fixture.pat(BearerScope::Read, false).await;
    let viewer_pat_id = match viewer_pat.auth().credential() {
        Some(notarium_core::auth::AuthenticatedCredential::Pat(id)) => id.clone(),
        other => panic!("expected PAT credential, got {other:?}"),
    };
    let mut sub = supervisor
        .subscribe(
            viewer_pat.clone(),
            personal.scope().clone(),
            live_thread.clone(),
            None,
        )
        .await
        .unwrap()
        .unwrap();
    let first_frame = timeout(Duration::from_secs(2), sub.next()).await.unwrap();
    assert!(matches!(first_frame, StreamRead::Snapshot(_)));

    // Poll the exact subscription future on a separate task until it demonstrably
    // returns Poll::Pending (registering its task waker) BEFORE revoking the PAT.
    let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
    let parked = tokio::spawn(async move {
        let mut fut = std::pin::pin!(sub.next());
        let mut signal = Some(parked_tx);
        std::future::poll_fn(|cx| match fut.as_mut().poll(cx) {
            std::task::Poll::Ready(val) => std::task::Poll::Ready(val),
            std::task::Poll::Pending => {
                if let Some(tx) = signal.take() {
                    let _ = tx.send(());
                }
                std::task::Poll::Pending
            }
        })
        .await
    });
    timeout(Duration::from_secs(2), parked_rx)
        .await
        .expect("viewer subscription task must reach Poll::Pending before PAT revocation")
        .unwrap();
    assert!(
        !parked.is_finished(),
        "pg={pg}: viewer subscription must remain parked while provider stays open"
    );
    fixture
        .control
        .revoke_pat(
            fixture.human.clone(),
            AccountMutation {
                identity: identity(&fixture, &fixture.human, 222).await,
                input: RevokePat {
                    account: owner_id.clone(),
                    token: viewer_pat_id,
                },
            },
        )
        .await
        .unwrap();
    let woken = timeout(Duration::from_secs(3), parked)
        .await
        .expect("parked viewer subscription must wake immediately on revocation")
        .unwrap();
    assert!(
        matches!(woken, StreamRead::Closed),
        "pg={pg}: revoked parked viewer must receive StreamRead::Closed, got {woken:?}"
    );

    supervisor.shutdown();
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_ability_and_mcp_review_regressions() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_ability_and_mcp_review_regressions(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_ability_and_mcp_review_regressions() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_ability_and_mcp_review_regressions(true).await;
}

async fn exercise_ability_and_mcp_review_regressions(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "ab_mcp_regressions").await;
    let owner_id = fixture.human.auth().principal().clone();
    let space_a = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: identity(&fixture, &fixture.human, 230).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xF1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Space Alpha".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let space_b = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: identity(&fixture, &fixture.human, 231).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xF2; 16]),
                    kind: SpaceKind::Shared,
                    name: "Space Beta".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let space_a_rec = fixture
        .canonical
        .read_space(&space_a.history.space_id)
        .await
        .unwrap();
    let proj_a = FolderId::from_bytes([0xF3; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: space_a.history.clone(),
            active_epoch: space_a_rec.active_epoch,
            folder_id: proj_a.clone(),
            parent: None,
            slug: "alpha-proj".into(),
            display_name: "Alpha Proj".into(),
            is_project: true,
            project_slug: Some("alpha-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    // 1. 12-char and 16-hex ability names are NOT hijacked by legacy NoteId::parse.
    let hex_skill = call(
        &fixture,
        &human,
        232,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "0123456789abcdef",
            "instructions": "Hex-named skill body.",
            "scope": {"kind": "space", "space": space_a.history.space_id},
        }),
    )
    .await
    .unwrap();
    let twelve_role = call(
        &fixture,
        &human,
        233,
        "create_ability",
        json!({
            "kind": "role",
            "name": "my-test-role",
            "instructions": "Twelve-char role body.",
            "skills": ["0123456789abcdef"],
            "scope": {"kind": "space", "space": space_a.history.space_id},
        }),
    )
    .await
    .unwrap();
    let used = call(
        &fixture,
        &human,
        234,
        "use_role",
        json!({"role": "my-test-role", "space": space_a.history.space_id}),
    )
    .await
    .unwrap();
    assert_eq!(used.structured_content["name"], "my-test-role");
    assert_eq!(
        used.structured_content["skills"][0]["name"],
        "0123456789abcdef"
    );
    assert_eq!(
        used.structured_content["ref"],
        twelve_role.structured_content["ref"]
    );
    let got_hex = call(
        &fixture,
        &human,
        235,
        "get_ability",
        json!({"ref": "0123456789abcdef", "space": space_a.history.space_id}),
    )
    .await
    .unwrap();
    assert_eq!(
        got_hex.structured_content["ref"],
        hex_skill.structured_content["ref"]
    );

    // 2. Explicit `space` filter is enforced even for explicit ability identity.
    let wrong_space_get = call(
        &fixture,
        &human,
        236,
        "get_ability",
        json!({
            "ref": hex_skill.structured_content["ref"],
            "space": space_b.history.space_id,
        }),
    )
    .await;
    assert!(
        matches!(
            wrong_space_get,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: explicit identity with mismatched space must return ResourceNotFound, got {:?}",
        wrong_space_get.err()
    );

    // 3. Runtime precedence runs BEFORE scope/q filter, and muted higher-scope
    //    ability never shadows active lower-scope winner under includeMuted=true.
    let sp_shadow = call(
        &fixture,
        &human,
        237,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "shadow-skill",
            "instructions": "Space version.",
            "scope": {"kind": "space", "space": space_a.history.space_id},
        }),
    )
    .await
    .unwrap();
    let alpha_proj_ref = format!("{}/alpha-proj", space_a.slug);
    let pr_shadow = call(
        &fixture,
        &human,
        238,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "shadow-skill",
            "instructions": "Project version.",
            "scope": {"kind": "project", "project": alpha_proj_ref},
        }),
    )
    .await
    .unwrap();
    let space_filtered = call(
        &fixture,
        &human,
        239,
        "list_abilities",
        json!({
            "view": "runtime",
            "scope": "space",
            "project": alpha_proj_ref,
            "q": "shadow-skill",
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        space_filtered.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "pg={pg}: shadowed space ability must NOT resurface when filtering scope=space: {}",
        space_filtered.structured_content
    );

    // Mute the Project skill, then query runtime with includeMuted=true:
    // the active Space winner must still be present alongside the muted Project skill!
    let pr_ref = pr_shadow.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let pr_ver = pr_shadow.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    // Stale versionToken must be rejected even on mute-only edit_ability.
    let stale_mute = call(
        &fixture,
        &human,
        240,
        "edit_ability",
        json!({
            "ref": pr_ref,
            "versionToken": RevisionId::from_bytes([0x99; 16]),
            "muted": true,
        }),
    )
    .await;
    assert!(
        matches!(
            stale_mute,
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
        ),
        "pg={pg}: mute-only edit_ability must enforce versionToken, got {:?}",
        stale_mute.err()
    );
    call(
        &fixture,
        &human,
        241,
        "edit_ability",
        json!({"ref": pr_ref, "versionToken": pr_ver, "muted": true}),
    )
    .await
    .unwrap();
    let with_muted = call(
        &fixture,
        &human,
        242,
        "list_abilities",
        json!({
            "view": "runtime",
            "project": alpha_proj_ref,
            "includeMuted": true,
            "q": "shadow-skill",
        }),
    )
    .await
    .unwrap();
    let refs: Vec<&str> = with_muted.structured_content["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|it| it["ref"].as_str().unwrap())
        .collect();
    assert!(
        refs.contains(&sp_shadow.structured_content["ref"].as_str().unwrap()),
        "pg={pg}: active Space skill must not be shadowed by muted Project skill under includeMuted=true: {refs:?}"
    );

    // 4. Renaming an ability via `edit_ability` renames `.abilities/<old>.md`
    //    so creating a new ability with `<old>` succeeds without PathConflict.
    let old_ab = call(
        &fixture,
        &human,
        243,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "rename-me-old",
            "instructions": "Original.",
            "scope": {"kind": "space", "space": space_a.history.space_id},
        }),
    )
    .await
    .unwrap();
    call(
        &fixture,
        &human,
        244,
        "edit_ability",
        json!({
            "ref": old_ab.structured_content["ref"],
            "name": "rename-me-new",
        }),
    )
    .await
    .unwrap();
    let reused_old_name = call(
        &fixture,
        &human,
        245,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "rename-me-old",
            "instructions": "Freshly created after rename.",
            "scope": {"kind": "space", "space": space_a.history.space_id},
        }),
    )
    .await;
    assert!(
        reused_old_name.is_ok(),
        "pg={pg}: creating ability with old name after rename must succeed without PathConflict: {:?}",
        reused_old_name.err()
    );

    // 5. list_tools excludes ability-write tools for AgentRun principals.
    let agent_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xF5; 16]),
            space_a.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let tools = fixture
        .registry
        .list_tools(
            AccountContext::new(agent_run_auth, budget()),
            &EgressTarget::InAppProvider {
                provider: ProviderResourceId::from_bytes([0xF6; 16]),
                model: ModelProfileId::from_bytes([0xF7; 16]),
                primary_project: None,
            },
        )
        .await
        .unwrap();
    for forbidden in ["create_ability", "edit_ability", "delete_ability"] {
        assert!(
            !tools.iter().any(|t| t.name == forbidden),
            "pg={pg}: list_tools must exclude `{forbidden}` for AgentRun"
        );
    }

    // 6. edit_note rejects empty and control-character field keys with InvalidQuery.
    let note = call(
        &fixture,
        &human,
        246,
        "create_note",
        json!({"project": alpha_proj_ref, "title": "Key Check", "body": "# Key Check\n"}),
    )
    .await
    .unwrap();
    let note_id = note.structured_content["noteId"].as_str().unwrap();
    for (idx, bad_key) in ["", "\u{0001}bad", "bad\nkey"].into_iter().enumerate() {
        let mut fields = serde_json::Map::new();
        fields.insert(bad_key.to_owned(), json!("value"));
        let err = call(
            &fixture,
            &human,
            247 + idx as u8,
            "edit_note",
            json!({"ref": note_id, "fields": Value::Object(fields)}),
        )
        .await
        .err()
        .expect("invalid field key must fail");
        assert!(
            matches!(
                err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidQuery
            ),
            "pg={pg}: edit_note must reject invalid field key `{bad_key:?}` with InvalidQuery, got {err:?}"
        );
    }

    // 7. Explicit `space` still admits System and Instance abilities, while an
    //    inaccessible/unknown explicit `space` still fails closed even for `system:research`.
    let inst_vis_skill = call(
        &fixture,
        &human,
        100,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "inst-space-vis",
            "instructions": "Visible with explicit space.",
            "scope": {"kind": "instance"},
        }),
    )
    .await
    .unwrap();
    let inst_vis_ref = inst_vis_skill.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let got_sys_with_space = call(
        &fixture,
        &human,
        101,
        "get_ability",
        json!({"ref": "system:research", "space": space_a.history.space_id}),
    )
    .await
    .expect("explicit valid space must admit system:research");
    assert_eq!(
        got_sys_with_space.structured_content["ref"],
        "system:research"
    );
    let got_inst_with_space = call(
        &fixture,
        &human,
        102,
        "get_ability",
        json!({"ref": inst_vis_ref, "space": space_a.history.space_id}),
    )
    .await
    .expect("explicit valid space must admit Instance ability");
    assert_eq!(got_inst_with_space.structured_content["ref"], inst_vis_ref);
    let bad_space_sys = call(
        &fixture,
        &human,
        103,
        "get_ability",
        json!({"ref": "system:research", "space": "sp_nonexistent_space_999999999999999"}),
    )
    .await;
    assert!(
        matches!(
            bad_space_sys,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: unknown explicit space must fail closed even for system:research, got {:?}",
        bad_space_sys.err()
    );

    // 8. Foreign-Space shadowing of an Instance ability under
    //    `list_abilities(view="runtime", scope="instance")` must mark taint even when
    //    the filtered response is empty.
    call(
        &fixture,
        &human,
        104,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "taint-shadow-skill",
            "instructions": "Instance baseline.",
            "scope": {"kind": "instance"},
        }),
    )
    .await
    .unwrap();
    call(
        &fixture,
        &human,
        105,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "taint-shadow-skill",
            "instructions": "Foreign space shadow.",
            "scope": {"kind": "space", "space": space_b.history.space_id},
        }),
    )
    .await
    .unwrap();
    let taint_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let taint_provider = loopback_provider(&fixture, &human, &taint_listener, 111, true).await;
    for (idx, sp) in [&space_a.history.space_id, &space_b.history.space_id]
        .into_iter()
        .enumerate()
    {
        let base = 130 + (idx as u8) * 10;
        approve_disclosure(
            &fixture,
            &human,
            &taint_provider,
            base,
            ProviderAttachmentTarget::Space(sp.clone()),
            [DocClass::UserDoc, DocClass::Skill].into(),
        )
        .await;
        approve_disclosure(
            &fixture,
            &human,
            &taint_provider,
            base + 5,
            ProviderAttachmentTarget::Personal {
                owner: owner_id.clone(),
                space: sp.clone(),
            },
            [DocClass::UserDoc, DocClass::Skill].into(),
        )
        .await;
    }
    let taint_agent_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xF8; 16]),
            space_a.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let taint_agent_ctx = AccountContext::new(taint_agent_auth, budget());
    assert!(!taint_agent_ctx.auth().taint().is_tainted());
    // `list_abilities(view: runtime, scope: instance)` without an explicit foreign `space`
    // or `project` MUST NOT scan foreign Spaces (closing the zero-taint shadowing oracle),
    // while unscoped `list_abilities(view: runtime, q: ...)` and explicit `space: space_b`
    // MUST apply foreign-Space shadowing, commit BranchTaint, and witness `space_b`.
    let untainted_inst = taint_provider
        .registry
        .call_tool(
            McpInvocationContext {
                account: taint_agent_ctx.clone(),
                target: EgressTarget::InAppProvider {
                    provider: taint_provider.resource.id.clone(),
                    model: taint_provider.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([106; 16]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "instance",
                "q": "taint-shadow-skill",
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        untainted_inst.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "pg={pg}: scope=instance without explicit foreign space must not read foreign space_b"
    );
    assert!(
        !taint_agent_ctx.auth().taint().is_tainted(),
        "pg={pg}: scope=instance without explicit foreign space must stay untainted"
    );
    let shadowed_explicit_list = taint_provider
        .registry
        .call_tool(
            McpInvocationContext {
                account: taint_agent_ctx.clone(),
                target: EgressTarget::InAppProvider {
                    provider: taint_provider.resource.id.clone(),
                    model: taint_provider.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([107; 16]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "instance",
                "space": space_b.slug,
                "q": "taint-shadow-skill",
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        shadowed_explicit_list.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "pg={pg}: space_b ability must shadow instance ability when space_b is in scope"
    );
    assert!(
        taint_agent_ctx.auth().taint().is_tainted(),
        "pg={pg}: foreign-Space shadowing under explicit space_b must taint caller"
    );
    assert!(
        shadowed_explicit_list
            .egress
            .skill_spaces
            .contains(&space_b.history.space_id),
        "pg={pg}: foreign-Space shadowing must witness space_b in BranchEgressScope.skill_spaces"
    );
    // Negative control: querying an unshadowed Instance ability without explicit `space`
    // must return it and leave a fresh AgentRun untainted.
    let untainted_agent_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xF9; 16]),
            space_a.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let untainted_agent_ctx = AccountContext::new(untainted_agent_auth, budget());
    let unshadowed_inst_list = taint_provider
        .registry
        .call_tool(
            McpInvocationContext {
                account: untainted_agent_ctx.clone(),
                target: EgressTarget::InAppProvider {
                    provider: taint_provider.resource.id.clone(),
                    model: taint_provider.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([112; 16]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "instance",
                "q": "inst-space-vis",
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        unshadowed_inst_list.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "pg={pg}: unshadowed instance ability must remain visible"
    );
    assert!(
        !untainted_agent_ctx.auth().taint().is_tainted(),
        "pg={pg}: unshadowed scope=instance query without explicit space must not taint caller"
    );

    // 9. Mute-only `edit_ability` with `versionToken` journals its plan so retrying
    //    with the same requestKey replays cleanly even after a subsequent edit or delete.
    let replay_ab = call(
        &fixture,
        &human,
        107,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "mute-replay-skill",
            "instructions": "Initial instructions.",
            "scope": {"kind": "space", "space": space_a.history.space_id},
        }),
    )
    .await
    .unwrap();
    let replay_ref = replay_ab.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let replay_v1 = replay_ab.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let mute_args = json!({
        "ref": replay_ref,
        "versionToken": replay_v1,
        "muted": true,
    });
    let first_mute = call(&fixture, &human, 108, "edit_ability", mute_args.clone())
        .await
        .unwrap();
    assert_eq!(first_mute.structured_content["muted"], json!(true));
    // Advance the ability revision via a separate content edit.
    call(
        &fixture,
        &human,
        109,
        "edit_ability",
        json!({"ref": replay_ref, "instructions": "Updated instructions v2."}),
    )
    .await
    .unwrap();
    let replay_after_edit = call(&fixture, &human, 108, "edit_ability", mute_args.clone())
        .await
        .expect("mute-only edit_ability must replay cleanly after subsequent edit");
    assert_eq!(
        replay_after_edit.structured_content["muted"],
        first_mute.structured_content["muted"]
    );
    assert_eq!(
        replay_after_edit.structured_content["versionToken"],
        first_mute.structured_content["versionToken"]
    );
    // Delete the ability and verify the committed mute-only edit STILL replays cleanly.
    call(
        &fixture,
        &human,
        110,
        "delete_ability",
        json!({"ref": replay_ref}),
    )
    .await
    .unwrap();
    let replay_after_delete = call(&fixture, &human, 108, "edit_ability", mute_args)
        .await
        .expect("mute-only edit_ability must replay cleanly even after ability deletion");
    assert_eq!(
        replay_after_delete.structured_content["versionToken"],
        first_mute.structured_content["versionToken"]
    );

    // 10. Unhealthy `.abilities/*.md` note with malformed frontmatter still allows
    //     mute-only `edit_ability` AND clean idempotent replay under the same requestKey.
    let space_a_ctx = SpaceContext::new(human.auth().clone(), space_a.history.clone(), budget())
        .expect("space_a context");
    let abilities_dir = fixture
        .canonical
        .resolve_folder_path(space_a_ctx.clone(), None, ".abilities".into())
        .await
        .expect("resolve .abilities folder in space_a")
        .expect(".abilities folder must exist in space_a");
    let broken_note_id = NoteId::from_bytes([0xFA; 16]);
    let broken_created = fixture
        .canonical
        .create_note(
            space_a_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: space_a.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([113; 16]),
                    hash: ContentDigest::from_bytes([113; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: broken_note_id.clone(),
                    parent: Some(abilities_dir.reference.folder_id),
                    slug: "broken-mute-replay".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: invalid-kind\n---\nBroken ability body.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .expect("create unhealthy .abilities/*.md note")
        .value;
    let broken_ref = format!("note:{}:{}", space_a.history.space_id, broken_note_id);
    let broken_mute_args = json!({
        "ref": broken_ref,
        "versionToken": broken_created.revision,
        "muted": true,
    });
    let broken_first = call(
        &fixture,
        &human,
        114,
        "edit_ability",
        broken_mute_args.clone(),
    )
    .await
    .expect("mute-only edit_ability on unhealthy .abilities note must succeed");
    assert_eq!(broken_first.structured_content["muted"], json!(true));
    assert_eq!(
        broken_first.structured_content["name"],
        json!("broken-mute-replay")
    );
    let broken_replay = call(&fixture, &human, 114, "edit_ability", broken_mute_args)
        .await
        .expect("mute-only edit_ability replay on unhealthy .abilities note must succeed");
    assert_eq!(
        broken_replay.structured_content["muted"],
        broken_first.structured_content["muted"]
    );
    assert_eq!(
        broken_replay.structured_content["versionToken"],
        broken_first.structured_content["versionToken"]
    );
    assert_eq!(
        broken_replay.structured_content["name"],
        broken_first.structured_content["name"]
    );

    // 11. `edit_ability` rejects combining content edits and personal `muted` in one
    //     call BEFORE writing canonical state, so neither full nor project-scoped
    //     callers can leave a partially applied canonical revision.
    let split_ab = call(
        &fixture,
        &human,
        115,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "split-edit-mute-skill",
            "instructions": "Original intact instructions.",
            "scope": {"kind": "project", "project": alpha_proj_ref},
        }),
    )
    .await
    .unwrap();
    let split_ref = split_ab.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let split_v1 = split_ab.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let combined_err = call(
        &fixture,
        &human,
        116,
        "edit_ability",
        json!({
            "ref": split_ref,
            "instructions": "Must never be written.",
            "muted": true,
        }),
    )
    .await
    .err()
    .expect("combining content edit and muted in one edit_ability call must fail");
    assert!(
        matches!(
            combined_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "pg={pg}: combined content+muted edit_ability must fail with InvalidQuery, got {combined_err:?}"
    );
    let split_after = call(
        &fixture,
        &human,
        117,
        "get_ability",
        json!({"ref": split_ref}),
    )
    .await
    .unwrap();
    assert_eq!(
        split_after.structured_content["versionToken"],
        json!(split_v1),
        "pg={pg}: rejected combined edit_ability must not advance canonical revision"
    );
    assert_eq!(
        split_after.structured_content["instructions"],
        json!("Original intact instructions.")
    );

    // 12. `start_session(role=...)` validates role activation token budget BEFORE
    //     binding `active_role`, so a `BudgetExceeded` failure preserves the prior role
    //     and leaves subsequent plain resume healthy.
    let _good_role = call(
        &fixture,
        &human,
        118,
        "create_ability",
        json!({
            "kind": "role",
            "name": "good-resume-role",
            "instructions": "Compact valid role instructions.",
            "scope": {"kind": "space"},
        }),
    )
    .await
    .unwrap();
    let huge_instructions = "a".repeat(60_000); // ~20,000 conservative tokens > 16,000 activation cap
    let _huge_role = call(
        &fixture,
        &human,
        119,
        "create_ability",
        json!({
            "kind": "role",
            "name": "huge-budget-role",
            "instructions": huge_instructions,
            "scope": {"kind": "space"},
        }),
    )
    .await
    .unwrap();
    let started_good = call(
        &fixture,
        &human,
        120,
        "start_session",
        json!({"session": {"name": "budget-role-session"}, "role": "good-resume-role"}),
    )
    .await
    .expect("start_session with valid role must succeed");
    assert_eq!(
        started_good.structured_content["activeRole"]["name"],
        json!("good-resume-role")
    );
    let huge_err = call(
        &fixture,
        &human,
        121,
        "start_session",
        json!({"session": {"name": "budget-role-session"}, "role": "huge-budget-role"}),
    )
    .await
    .err()
    .expect("start_session with 60k-char role exceeding activation budget must fail");
    assert!(
        matches!(
            huge_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: oversized role activation must fail with BudgetExceeded, got {huge_err:?}"
    );
    let resumed_after_fail = call(
        &fixture,
        &human,
        122,
        "start_session",
        json!({"session": {"name": "budget-role-session"}}),
    )
    .await
    .expect("plain resume after failed oversized role switch must still succeed");
    assert_eq!(
        resumed_after_fail.structured_content["activeRole"]["name"],
        json!("good-resume-role"),
        "pg={pg}: failed start_session(role=...) must preserve previous active_role"
    );

    // 13. Enforcing the 512-ability per-folder cap atomically on write keeps
    //     catalog reads and `start_session` bootstrap healthy.
    let cap_space = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 123).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xFB; 16]),
                    kind: SpaceKind::Shared,
                    name: "Abilities Cap Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human_cap = AccountContext::new(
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
    );
    // Create the first ability via MCP so `.abilities/` is materialized cleanly.
    let first_cap_ab = call(
        &fixture,
        &human_cap,
        124,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "cap-skill-000",
            "instructions": "Seed #0.",
            "scope": {"kind": "space", "space": cap_space.history.space_id},
        }),
    )
    .await
    .unwrap();
    let cap_space_ctx = SpaceContext::new(
        human_cap.auth().clone(),
        cap_space.history.clone(),
        budget(),
    )
    .unwrap();
    let cap_abilities_dir = fixture
        .canonical
        .resolve_folder_path(cap_space_ctx.clone(), None, ".abilities".into())
        .await
        .unwrap()
        .expect("cap space .abilities folder")
        .reference
        .folder_id;
    let cap_limit = notarium_core::ports::MAX_ABILITIES_PER_FOLDER;
    let mut batch_idx = 1usize;
    while batch_idx < cap_limit {
        let end = (batch_idx + 32).min(cap_limit);
        let mut items = Vec::with_capacity(end - batch_idx);
        for i in batch_idx..end {
            let mut id_bytes = [0u8; 16];
            id_bytes[0] = 0xFC;
            id_bytes[14] = (i >> 8) as u8;
            id_bytes[15] = (i & 0xFF) as u8;
            let mut key_bytes = [0u8; 16];
            key_bytes[0] = 0xFD;
            key_bytes[14] = (i >> 8) as u8;
            key_bytes[15] = (i & 0xFF) as u8;
            let mut hash_bytes = [0u8; 32];
            hash_bytes[0] = 0xFD;
            hash_bytes[30] = (i >> 8) as u8;
            hash_bytes[31] = (i & 0xFF) as u8;
            items.push(Mutation {
                identity: CommandIdentity {
                    scope: cap_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes(key_bytes),
                    hash: ContentDigest::from_bytes(hash_bytes),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::BatchItem::Create(CreateNote {
                    note: NoteId::from_bytes(id_bytes),
                    parent: Some(cap_abilities_dir.clone()),
                    slug: format!("cap-skill-{i:03}"),
                    class: DocClass::Skill,
                    carrier: format!("---\nkind: skill\n---\nSeed #{i}.\n"),
                    folder_page: false,
                }),
            });
        }
        let res = fixture
            .canonical
            .accept_batch(
                cap_space_ctx.clone(),
                notarium_core::ports::AcceptBatch { items },
            )
            .await
            .unwrap();
        assert!(res.items.iter().all(Result::is_ok));
        batch_idx = end;
    }
    // 513th via MCP `create_ability` MUST fail with `BudgetExceeded`.
    let overflow_mcp = call(
        &fixture,
        &human_cap,
        125,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "cap-skill-512-overflow",
            "instructions": "Must fail at 513.",
            "scope": {"kind": "space", "space": cap_space.history.space_id},
        }),
    )
    .await
    .err()
    .expect("513th create_ability must be rejected");
    assert!(
        matches!(
            overflow_mcp,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: 513th create_ability must fail with BudgetExceeded, got {overflow_mcp:?}"
    );
    // 513th via direct canonical `create_note` into `.abilities/` MUST also fail atomically.
    let overflow_canonical = fixture
        .canonical
        .create_note(
            cap_space_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: cap_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xFE; 16]),
                    hash: ContentDigest::from_bytes([0xFE; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: NoteId::from_bytes([0xFE; 16]),
                    parent: Some(cap_abilities_dir.clone()),
                    slug: "cap-skill-direct-513".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\n---\nDirect overflow.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .expect_err("513th canonical Skill note in .abilities/ must fail closed");
    assert!(
        matches!(
            overflow_canonical,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: 513th direct canonical create_note in .abilities must fail with BudgetExceeded, got {overflow_canonical:?}"
    );
    // Bootstrap (`start_session`) and `list_abilities` MUST stay 100% healthy at 512!
    call(
        &fixture,
        &human_cap,
        126,
        "start_session",
        json!({"session": {"name": "cap-bootstrap-ok"}}),
    )
    .await
    .expect("start_session bootstrap must remain healthy at 512 abilities");
    let listed_cap = call(
        &fixture,
        &human_cap,
        127,
        "list_abilities",
        json!({"space": cap_space.history.space_id, "scope": "space", "limit": 50}),
    )
    .await
    .expect("list_abilities must remain healthy at 512 abilities");
    assert_eq!(
        listed_cap.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        50
    );
    // A full Space catalog neither blocks marking the root nor consumes
    // a slot or reserves a name in the root project's own directory.
    let root = fixture
        .canonical
        .resolve_folder_path(cap_space_ctx.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    let mut mark = project_tree::mutation(
        &cap_space_ctx,
        MarkProject {
            folder: root.reference.folder_id.clone(),
            project_slug: "home".into(),
            display_name: None,
        },
    );
    mark.preconditions.revision = Some(root.revision);
    fixture
        .canonical
        .mark_project(cap_space_ctx.clone(), mark)
        .await
        .unwrap();
    call(
        &fixture,
        &human_cap,
        90,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "cap-skill-000",
            "instructions": "Project seed.",
            "scope": {"kind": "project", "project": cap_space.slug},
        }),
    )
    .await
    .unwrap();
    let combined = fixture
        .canonical
        .list_space_abilities(
            cap_space_ctx.clone(),
            Some(root.reference.folder_id.clone()),
        )
        .await
        .unwrap();
    assert_eq!(combined.len(), cap_limit + 1);
    assert_eq!(
        combined[0].reference.scope,
        AbilityScope::Project(root.reference)
    );
    assert_eq!(combined[0].name, "cap-skill-000");

    // Deleting 1 ability (512 -> 511) frees a slot; filling it back to 512 makes restoring
    // the trashed one fail closed with `BudgetExceeded`.
    let first_ref = first_cap_ab.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let first_note_id =
        NoteId::parse(first_cap_ab.structured_content["noteId"].as_str().unwrap()).unwrap();
    call(
        &fixture,
        &human_cap,
        128,
        "delete_ability",
        json!({"ref": first_ref}),
    )
    .await
    .unwrap();
    call(
        &fixture,
        &human_cap,
        129,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "cap-skill-replacement",
            "instructions": "Replacement #512.",
            "scope": {"kind": "space", "space": cap_space.history.space_id},
        }),
    )
    .await
    .expect("creating a replacement after deleting down to 511 must succeed");
    let restore_overflow = fixture
        .canonical
        .delete_note(
            cap_space_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: cap_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xFF; 16]),
                    hash: ContentDigest::from_bytes([0xFF; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::DeleteNote {
                    note: first_note_id,
                    disposition: notarium_core::ports::DeleteDisposition::Restore,
                },
            },
        )
        .await
        .expect_err("restoring trashed ability into full 512 .abilities folder must fail closed");
    assert!(
        matches!(
            restore_overflow,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: restoring into full 512 .abilities folder must fail with BudgetExceeded, got {restore_overflow:?}"
    );

    fixture.close().await;
}

/// Pausing wrapper around `ControlCatalogPort` used to deterministically revoke
/// a caller's session right between `revalidate_auth` and `stop_and_drain_run`
/// inside `AgentRunSupervisor::rollback_run`.
struct PausingSpaceCatalog {
    inner: Arc<dyn notarium_core::ports::ControlCatalogPort>,
    pause: std::sync::Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}

impl PausingSpaceCatalog {
    fn new(inner: Arc<dyn notarium_core::ports::ControlCatalogPort>) -> Self {
        Self {
            inner,
            pause: std::sync::Mutex::new(None),
        }
    }

    fn pause_next_space(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self.pause.lock().unwrap() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }
}

impl notarium_core::ports::ControlCatalogPort for PausingSpaceCatalog {
    fn disclosure(
        &self,
        ctx: AccountContext,
        source: notarium_core::ports::CatalogDisclosure,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::classes::CanonicalMetadataContent>
    {
        self.inner.disclosure(ctx, source)
    }
    fn space(
        &self,
        budget: CallBudget,
        space: SpaceId,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogSpace> {
        let inner = Arc::clone(&self.inner);
        let pause = self.pause.lock().unwrap().take();
        Box::pin(async move {
            let res = inner.space(budget, space).await;
            if let Some((entered, release)) = pause {
                let _ = entered.send(());
                let _ = release.await;
            }
            res
        })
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
        page: notarium_core::ports::ControlPageRequest,
    ) -> notarium_core::ports::PortFuture<
        '_,
        notarium_core::ports::ControlPage<notarium_core::ports::ProjectInfo>,
    > {
        self.inner.projects(ctx, visibility, page)
    }
    fn project(
        &self,
        ctx: SpaceContext,
        project: notarium_core::model::FolderRef,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ProjectInfo> {
        self.inner.project(ctx, project)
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
        identity: AbilityIdentity,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::AbilitySummary> {
        self.inner.ability_summary(ctx, identity)
    }
    fn pin_schedule_abilities_checked(
        &self,
        ctx: AccountContext,
        refs: Vec<notarium_core::ports::AbilityRef>,
        muted: std::collections::BTreeSet<AbilityIdentity>,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ScheduleAbilityPin> {
        self.inner.pin_schedule_abilities_checked(ctx, refs, muted)
    }
    fn pin_ability_revision(
        &self,
        ctx: AccountContext,
        note: NoteRef,
        expected: notarium_core::ids::RevisionId,
    ) -> notarium_core::ports::PortFuture<'_, Box<dyn notarium_core::ports::ScheduleAbilityLease>>
    {
        self.inner.pin_ability_revision(ctx, note, expected)
    }
    fn note(
        &self,
        ctx: AccountContext,
        note: NoteRef,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogNote> {
        self.inner.note(ctx, note)
    }
    fn visible_notes_batch(
        &self,
        ctx: AccountContext,
        notes: Vec<NoteRef>,
    ) -> notarium_core::ports::PortFuture<'_, std::collections::BTreeSet<NoteRef>> {
        self.inner.visible_notes_batch(ctx, notes)
    }
    fn locate_notes(
        &self,
        ctx: AccountContext,
        note: NoteId,
    ) -> notarium_core::ports::PortFuture<'_, Vec<notarium_core::ports::CatalogNote>> {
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
    ) -> notarium_core::ports::PortFuture<
        '_,
        std::collections::BTreeSet<notarium_core::model::FolderRef>,
    > {
        self.inner.visible_folders_batch(ctx, folders)
    }
    fn authorize_folder_subtree_write(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        check: notarium_core::ports::FolderWriteCheck,
    ) -> notarium_core::ports::PortFuture<'_, ()> {
        self.inner
            .authorize_folder_subtree_write(ctx, folder, check)
    }
    fn preflight_folder_change(
        &self,
        ctx: SpaceContext,
        folder: FolderId,
        expected: RevisionId,
        change: notarium_core::ports::FolderChangePreflight,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::FolderPreflightOutcome> {
        self.inner
            .preflight_folder_change(ctx, folder, expected, change)
    }
    fn ensure_space(
        &self,
        budget: CallBudget,
        request: notarium_core::ports::EnsureCatalogSpace,
    ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::CatalogSpace> {
        self.inner.ensure_space(budget, request)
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
async fn sqlite_external_mcp_post_read_revocation_and_rollback_guard() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_external_mcp_post_read_revocation_and_rollback_guard(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_external_mcp_post_read_revocation_and_rollback_guard() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_external_mcp_post_read_revocation_and_rollback_guard(true).await;
}

async fn exercise_external_mcp_post_read_revocation_and_rollback_guard(pg: bool) {
    use notarium_control::auth::token::{TokenKind, mint};
    use notarium_core::{
        auth::SpaceRole,
        ids::AuthSessionId,
        ports::{AuthEvidenceKind, MembershipChange, NewAccount},
    };
    use std::sync::atomic::Ordering;

    let mut fixture = RuntimeFixture::open_named(pg, "ext_post_read_rollback").await;
    let owner_id = fixture.human.auth().principal().clone();
    let human = AccountContext::new(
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
    let shared = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 140).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xE9; 16]),
                    kind: SpaceKind::Shared,
                    name: "Post-Read & Rollback Guard Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    let shared_ctx =
        SpaceContext::new(human.auth().clone(), shared.history.clone(), budget()).unwrap();

    // Seed a note in the Shared Space.
    let note_id = NoteId::from_bytes([0xEA; 16]);
    let _created = fixture
        .canonical
        .create_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([141; 16]),
                    hash: ContentDigest::from_bytes([141; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note_id.clone(),
                    parent: None,
                    slug: "revocation-race-note".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Race Note\n\ninitial-public-v1\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap()
        .value;

    // -----------------------------------------------------------------------
    // Part A1: External MCP `get_note` admission -> PAT revoked -> new revision v2
    //          written -> `engine.get_note` reads v2 -> call MUST fail closed and
    //          NEVER return v2 to the revoked caller.
    // -----------------------------------------------------------------------
    let pat_ctx = fixture.pat(BearerScope::Read, false).await;
    let pat_id = match pat_ctx.auth().credential() {
        Some(notarium_core::auth::AuthenticatedCredential::Pat(id)) => id.clone(),
        other => panic!("expected PAT credential, got {other:?}"),
    };
    let (read_entered, read_release) = fixture.projections.pause_note_read();
    let get_task = tokio::spawn({
        let registry = Arc::clone(&fixture.registry);
        let pat_ctx = pat_ctx.clone();
        let note_id = note_id.clone();
        async move {
            registry
                .call_tool(
                    McpInvocationContext {
                        account: pat_ctx,
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([142; 16]),
                    },
                    "get_note",
                    json!({"ref": note_id}),
                )
                .await
        }
    });
    timeout(Duration::from_secs(5), read_entered)
        .await
        .expect("get_note must enter TestEngine::get_note after begin_agent_call")
        .unwrap();
    // Order: admission -> revoke PAT -> write v2 -> resume get_note.
    fixture
        .control
        .revoke_pat(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 143).await,
                input: RevokePat {
                    account: owner_id.clone(),
                    token: pat_id,
                },
            },
        )
        .await
        .unwrap();
    call(
        &fixture,
        &human,
        144,
        "edit_note",
        json!({
            "ref": note_id,
            "operation": "replace",
            "content": "# Race Note\n\npost-pat-revocation-secret-v2\n",
        }),
    )
    .await
    .unwrap();
    read_release.send(()).unwrap();
    let pat_read_res = timeout(Duration::from_secs(5), get_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        pat_read_res.is_err(),
        "pg={pg}: external get_note must reject after mid-call PAT revocation instead of returning v2"
    );

    // -----------------------------------------------------------------------
    // Part A2: External MCP `get_note` admission -> Space membership revoked
    //          (while session stays alive) -> new revision v3 written -> MUST fail.
    // -----------------------------------------------------------------------
    let bob_id = fixture
        .control
        .create_account(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 145).await,
                input: NewAccount {
                    username: "bob_guard".into(),
                    email: None,
                    display_name: "Bob Guard".into(),
                },
            },
        )
        .await
        .unwrap()
        .value
        .id;
    let mem_add = fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([146; 16]),
                member: bob_id.clone(),
                role: Some(SpaceRole::Editor),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();
    let bob_tok_a = mint(TokenKind::Session).unwrap();
    fixture
        .storage
        .observer
        .seed_session(
            &bob_id,
            &AuthSessionId::from_bytes([146; 16]),
            &bob_tok_a,
            fixture.storage.clock.0.load(Ordering::SeqCst),
        )
        .await;
    let bob_auth_a = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Session,
            bob_tok_a.secret.expose(),
        ))
        .await
        .unwrap();
    let bob_ctx_a = AccountContext::new(bob_auth_a, budget());

    let (read_entered2, read_release2) = fixture.projections.pause_note_read();
    let get_task2 = tokio::spawn({
        let registry = Arc::clone(&fixture.registry);
        let bob_ctx_a = bob_ctx_a.clone();
        let note_id = note_id.clone();
        async move {
            registry
                .call_tool(
                    McpInvocationContext {
                        account: bob_ctx_a,
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([147; 16]),
                    },
                    "get_note",
                    json!({"ref": note_id}),
                )
                .await
        }
    });
    timeout(Duration::from_secs(5), read_entered2)
        .await
        .unwrap()
        .unwrap();
    let mem_rm = fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([148; 16]),
                member: bob_id.clone(),
                role: None,
                expected: mem_add.revision,
            },
        )
        .await
        .unwrap();
    call(
        &fixture,
        &human,
        149,
        "edit_note",
        json!({
            "ref": note_id,
            "operation": "replace",
            "content": "# Race Note\n\npost-space-revocation-secret-v3\n",
        }),
    )
    .await
    .unwrap();
    read_release2.send(()).unwrap();
    let space_revoke_res = timeout(Duration::from_secs(5), get_task2)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            space_revoke_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: external get_note must reject with ResourceNotFound after mid-call Space membership removal, got {:?}",
        space_revoke_res.err()
    );

    // Part A3: External `edit_note` (`findReplace`) with PAT revoked mid-read MUST return
    // `AuthenticationFailed` instead of leaking post-revocation body match/mismatch oracles.
    let pat_edit_ctx = fixture.pat(BearerScope::Write, false).await;
    let pat_edit_id = match pat_edit_ctx.auth().credential() {
        Some(notarium_core::auth::AuthenticatedCredential::Pat(id)) => id.clone(),
        other => panic!("expected PAT credential, got {other:?}"),
    };
    let (edit_read_entered, edit_read_release) = fixture.projections.pause_note_read();
    let edit_task = tokio::spawn({
        let registry = Arc::clone(&fixture.registry);
        let note_id_str = note_id.clone();
        async move {
            registry
                .call_tool(
                    McpInvocationContext {
                        account: pat_edit_ctx,
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([174; 16]),
                    },
                    "edit_note",
                    json!({
                        "ref": note_id_str,
                        "operation": "findReplace",
                        "find": "definitely-absent-substring-probe",
                        "content": "replacement",
                    }),
                )
                .await
        }
    });
    timeout(Duration::from_secs(5), edit_read_entered)
        .await
        .unwrap()
        .unwrap();
    fixture
        .control
        .revoke_pat(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 175).await,
                input: RevokePat {
                    account: owner_id.clone(),
                    token: pat_edit_id,
                },
            },
        )
        .await
        .unwrap();
    edit_read_release.send(()).unwrap();
    let edit_race_res = timeout(Duration::from_secs(5), edit_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            edit_race_res,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: external edit_note findReplace after mid-call PAT revocation must return AuthenticationFailed (not content oracle), got {:?}",
        edit_race_res.err()
    );

    // -----------------------------------------------------------------------
    // Part B: `rollback_run` with Editor session revoked after `revalidate_auth`
    //         (while `catalog().space(...)` is in flight) MUST fail closed BEFORE
    //         `stop_and_drain_run`, so colleague's active Shared chat run finishes!
    // -----------------------------------------------------------------------
    fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([150; 16]),
                member: bob_id.clone(),
                role: Some(SpaceRole::Editor),
                expected: mem_rm.revision,
            },
        )
        .await
        .unwrap();
    let bob_tok_b = mint(TokenKind::Session).unwrap();
    fixture
        .storage
        .observer
        .seed_session(
            &bob_id,
            &AuthSessionId::from_bytes([150; 16]),
            &bob_tok_b,
            fixture.storage.clock.0.load(Ordering::SeqCst),
        )
        .await;
    let bob_auth_b = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Session,
            bob_tok_b.secret.expose(),
        ))
        .await
        .unwrap();
    let bob_ctx_b = AccountContext::new(bob_auth_b, budget());

    let human = AccountContext::new(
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 151, true, 2048,
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        155,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared.history.space_id.clone(),
        },
        [DocClass::UserDoc].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        160,
        ProviderAttachmentTarget::Space(shared.history.space_id.clone()),
        [DocClass::UserDoc].into(),
    )
    .await;
    let pausing_catalog = Arc::new(PausingSpaceCatalog::new(Arc::new(
        notarium_agents::abilities::SystemAbilityCatalog::new(Arc::new(fixture.canonical.clone())),
    )));
    let rollback_registry = Arc::new(notarium_agents::mcp::ToolRegistry::new(
        Arc::new(notarium_control::service::ControlPlane::new(
            local.provider.clone(),
        )),
        pausing_catalog.clone(),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    ));
    let supervisor = AgentRunSupervisor::new_local(
        rollback_registry,
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );

    let shared_epoch_b = fixture
        .canonical
        .read_space(&shared.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let project_scoped_folder = FolderId::from_bytes([176; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared.history.clone(),
            active_epoch: shared_epoch_b,
            folder_id: project_scoped_folder.clone(),
            parent: None,
            slug: "shared-group-proj".into(),
            display_name: "Shared Group Project".into(),
            is_project: true,
            project_slug: Some("shared-group-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    let shared_thread = ChatThreadId::from_bytes([0xEB; 16]);
    fixture
        .canonical
        .create_chat(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([170; 16]),
                    hash: ContentDigest::from_bytes([170; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: shared_thread.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    owner: owner_id.clone(),
                    project_folder: Some(project_scoped_folder.clone()),
                    title: "Shared Colleague Run".into(),
                },
            },
        )
        .await
        .unwrap();
    let options = ChatRunOptions {
        provider: Some(local.resource.id.clone()),
        model: Some(local.model.clone()),
        ..ChatRunOptions::default()
    };
    let submitted = supervisor
        .enqueue_input(
            human.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([171; 16]),
                    hash: ContentDigest::from_bytes([171; 32]),
                },
                id: PendingInputId::from_bytes([171; 16]),
                thread: shared_thread.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                body: "Colleague prompt while revoked editor tries rollback".into(),
                mentions_agent: true,
            },
            options,
        )
        .await
        .unwrap();
    let SubmitUserChatOutcome::Appended(sender) = submitted.outcome else {
        panic!("pg={pg}: expected colleague's turn to append");
    };
    let active_run_id = submitted
        .run
        .expect("enqueue_input must start colleague's active run");
    let (mut reader, _req) = timeout(
        Duration::from_secs(10),
        super::runtime_ability_cases::read_request(&listener),
    )
    .await
    .unwrap();
    let mut sub = supervisor
        .subscribe(
            human.clone(),
            shared.history.clone(),
            shared_thread.clone(),
            None,
        )
        .await
        .unwrap()
        .expect("active colleague run must accept subscription");

    // Before testing revoked rollback, verify `stop` rejects both a project-scoped
    // Editor (`SpaceReadOnly`) and a cross-space tainted Editor (`CrossSpaceTainted`)
    // without cancelling colleague's active `SpaceGroup` run.
    let bob_project_scoped = AccountContext::new(
        bob_ctx_b
            .auth()
            .restrict_to_project(&notarium_core::model::FolderRef {
                space_id: shared.history.space_id.clone(),
                folder_id: project_scoped_folder,
            })
            .unwrap(),
        budget(),
    );
    let stop_scoped_err = supervisor
        .stop(
            bob_project_scoped,
            shared.history.clone(),
            shared_thread.clone(),
            active_run_id.clone(),
        )
        .await
        .expect_err("pg={pg}: project-scoped Editor must not stop a SpaceGroup run");
    assert!(
        matches!(
            stop_scoped_err,
            PortError::Domain(DomainError::SpaceReadOnly)
        ),
        "pg={pg}: expected SpaceReadOnly for project-scoped stop, got {stop_scoped_err:?}"
    );
    let bob_tainted_auth = bob_ctx_b.auth().with_staged_taint();
    bob_tainted_auth.taint().mark_external_read();
    let stop_tainted_err = supervisor
        .stop(
            AccountContext::new(bob_tainted_auth, budget()),
            shared.history.clone(),
            shared_thread.clone(),
            active_run_id.clone(),
        )
        .await
        .expect_err("pg={pg}: cross-space tainted Editor must not stop a SpaceGroup run");
    assert!(
        matches!(
            stop_tainted_err,
            PortError::Domain(DomainError::CrossSpaceTainted)
        ),
        "pg={pg}: expected CrossSpaceTainted for tainted stop, got {stop_tainted_err:?}"
    );

    // Pause Bob's `rollback_run` right inside `catalog().space(...)`, log Bob out,
    // then release. `rollback_run` MUST fail BEFORE `stop_and_drain_run`!
    let (space_entered, space_release) = pausing_catalog.pause_next_space();
    let rollback_task = tokio::spawn({
        let supervisor = supervisor.clone();
        let scope = shared.history.clone();
        let active_run_id = active_run_id.clone();
        async move {
            supervisor
                .rollback_run(
                    bob_ctx_b,
                    scope,
                    active_run_id,
                    CommandKey::from_bytes([172; 16]),
                )
                .await
        }
    });
    timeout(Duration::from_secs(5), space_entered)
        .await
        .expect("rollback_run must reach catalog().space()")
        .unwrap();
    fixture
        .control
        .logout(support::evidence(
            AuthEvidenceKind::Session,
            bob_tok_b.secret.expose(),
        ))
        .await
        .unwrap();
    space_release.send(()).unwrap();
    let rollback_res = timeout(Duration::from_secs(5), rollback_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        rollback_res.is_err(),
        "pg={pg}: revoked editor's rollback_run must fail closed, got {rollback_res:?}"
    );

    // Colleague's active run MUST still be alive and complete cleanly when the provider answers!
    super::runtime_ability_cases::send_ollama(
        &mut reader,
        json!({"role": "assistant", "content": "Colleague answer survived revoked rollback."}),
        "stop",
    )
    .await;
    drop(reader);
    let committed = timeout(Duration::from_secs(10), async {
        let mut committed = None;
        loop {
            match sub.next().await {
                StreamRead::Delta(_) => (),
                StreamRead::Snapshot(snapshot) => {
                    assert_eq!(snapshot.run, active_run_id);
                    if snapshot.committed_leaf > sender.value.seq {
                        committed = Some(snapshot.committed_leaf);
                    }
                    match snapshot.terminal {
                        Some(notarium_agents::chats::stream::RunTerminal::Finished) => {
                            break committed.expect("pg={pg}: assistant reply must be committed");
                        }
                        Some(notarium_agents::chats::stream::RunTerminal::Failed { code }) => {
                            panic!(
                                "pg={pg}: colleague's active Shared chat run was cancelled/failed ({code:?}) by revoked editor's rollback_run"
                            );
                        }
                        None => (),
                    }
                }
                StreamRead::Closed => {
                    panic!(
                        "pg={pg}: colleague's stream closed before run finished after revoked rollback_run"
                    );
                }
            }
        }
    })
    .await
    .expect("pg={pg}: colleague's active run timed out waiting to finish");
    let transcript = fixture
        .canonical
        .read_chat_contents(
            shared_ctx.clone(),
            notarium_core::ports::ChatContentRead {
                thread: shared_thread.clone(),
                leaf: committed,
                entries: vec![committed],
            },
        )
        .await
        .unwrap();
    assert_eq!(
        notarium_core::classes::ClassEgressFence::chat_transcript(
            &transcript[0].content,
            human.auth()
        )
        .unwrap(),
        "Colleague answer survived revoked rollback."
    );

    supervisor.shutdown();
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_mcp_ability_preview_and_keeper_regressions() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_mcp_ability_preview_and_keeper_regressions(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_mcp_ability_preview_and_keeper_regressions() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_mcp_ability_preview_and_keeper_regressions(true)).await;
}

async fn exercise_mcp_ability_preview_and_keeper_regressions(pg: bool) {
    use notarium_agents::keepers::KeeperScheduler;
    use notarium_control::auth::token::{TokenKind, mint};
    use notarium_core::{
        auth::SpaceRole,
        model::FolderRef,
        ports::{
            AuthEvidenceKind, BearerScope, CreatePat, MembershipChange, RedactChatEntry,
            ScheduleOutcome, ScheduleResult,
        },
        receipt::CommandIdentity,
    };
    use std::sync::atomic::Ordering;

    let mut fixture = RuntimeFixture::open_named(pg, "mcp_ab_keeper_reg").await;
    let owner_id = fixture.human.auth().principal().clone();
    let human = AccountContext::new(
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
    );

    let shared = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 201).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([201; 16]),
                    kind: SpaceKind::Shared,
                    name: "Sec Shared Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let shared_ctx =
        SpaceContext::new(human.auth().clone(), shared.history.clone(), budget()).unwrap();
    let shared_space_info = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.id == shared.history.space_id)
        .unwrap();
    let shared_epoch = fixture
        .canonical
        .read_space(&shared.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let shared_project = FolderId::from_bytes([202; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared.history.clone(),
            active_epoch: shared_epoch,
            folder_id: shared_project.clone(),
            parent: None,
            slug: "shared-proj".into(),
            display_name: "Shared Project".into(),
            is_project: true,
            project_slug: Some("shared-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let encrypted_id = NoteId::from_bytes([203; 16]);
    fixture
        .canonical
        .create_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([203; 16]),
                    hash: ContentDigest::from_bytes([203; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: encrypted_id.clone(),
                    parent: Some(shared_project.clone()),
                    slug: "secret-encrypted".into(),
                    class: DocClass::EncryptedNote,
                    carrier: AGE_ARMOR.into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    // -----------------------------------------------------------------------
    // 1. `delete_ability(ref: "<encrypted_note_id>")` by a Viewer in Shared Space
    //    must return `ResourceNotFound` (NEVER `SpaceReadOnly`).
    // -----------------------------------------------------------------------
    let bob_account = fixture
        .control
        .create_account(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 204).await,
                input: NewAccount {
                    username: "bob_sec_viewer".into(),
                    email: None,
                    display_name: "Bob Sec Viewer".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let bob_id = bob_account.id;
    let bob_mem_add = fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([206; 16]),
                member: bob_id.clone(),
                role: Some(SpaceRole::Viewer),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();
    let bob_tok = mint(TokenKind::Session).unwrap();
    fixture
        .storage
        .observer
        .seed_session(
            &bob_id,
            &AuthSessionId::from_bytes([207; 16]),
            &bob_tok,
            fixture.storage.clock.0.load(Ordering::SeqCst),
        )
        .await;
    let bob_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Session,
            bob_tok.secret.expose(),
        ))
        .await
        .unwrap();
    let bob_ctx = AccountContext::new(bob_auth, budget());
    let bob_info = fixture
        .control
        .account(bob_ctx.clone(), bob_id.clone())
        .await
        .unwrap();
    // Session without `Cap::AbilityWrite` cannot escalate by minting an `ability_write: true` PAT.
    let escalated_pat = fixture
        .control
        .create_pat(
            bob_ctx.clone(),
            CreatePat {
                name: "bob-escalated-ability-write".into(),
                scope: BearerScope::Write,
                ability_write: true,
                selected_spaces: None,
                expires_at_ms: None,
                expected: bob_info.revision,
            },
        )
        .await;
    assert!(
        matches!(
            escalated_pat,
            Err(PortError::Domain(DomainError::AbilityWriteForbidden))
        ),
        "pg={pg}: session without Cap::AbilityWrite must not mint ability_write PAT, got {escalated_pat:?}"
    );
    let mut bob_aw_ev = support::evidence(AuthEvidenceKind::Session, bob_tok.secret.expose());
    bob_aw_ev.evidence = bob_aw_ev.evidence.with_ability_write();
    let bob_aw_auth = fixture.control.resolve(bob_aw_ev).await.unwrap();
    let bob_aw_ctx = AccountContext::new(bob_aw_auth, budget());
    let bob_pat_commit = fixture
        .control
        .create_pat(
            bob_aw_ctx,
            CreatePat {
                name: "bob-ability-write".into(),
                scope: BearerScope::Write,
                ability_write: true,
                selected_spaces: None,
                expires_at_ms: None,
                expected: bob_info.revision,
            },
        )
        .await
        .unwrap();
    let bob_pat = bob_pat_commit.value;
    let bob_pat_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Pat,
            bob_pat.token.expose(),
        ))
        .await
        .unwrap();
    let del_enc_res = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(bob_pat_auth.clone(), budget()),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([209; 16]),
            },
            "delete_ability",
            json!({ "ref": encrypted_id }),
        )
        .await;
    assert!(
        matches!(
            del_enc_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: delete_ability on EncryptedNote in Viewer Shared Space must return ResourceNotFound (not SpaceReadOnly), got {:?}",
        del_enc_res.err()
    );

    // 1b. Zero-space narrowed PAT (after removal from its only selected Space)
    //     must NOT resurrect muted built-in system abilities (`use_role` -> ResourceNotFound).
    let _ = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(bob_pat_auth, budget()),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([208; 16]),
            },
            "edit_ability",
            json!({ "ref": "system:research", "muted": true }),
        )
        .await
        .unwrap();
    let bob_rev_after_mute = fixture
        .control
        .account(bob_ctx.clone(), bob_id.clone())
        .await
        .unwrap()
        .revision;
    let bob_narrow_pat = fixture
        .control
        .create_pat(
            bob_ctx,
            CreatePat {
                name: "bob-narrow-shared".into(),
                scope: BearerScope::Read,
                ability_write: false,
                selected_spaces: Some(vec![shared.history.space_id.clone()]),
                expires_at_ms: None,
                expected: bob_rev_after_mute,
            },
        )
        .await
        .unwrap()
        .value;
    fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([205; 16]),
                member: bob_id.clone(),
                role: None,
                expected: bob_mem_add.revision,
            },
        )
        .await
        .unwrap();
    let bob_zero_space_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Pat,
            bob_narrow_pat.token.expose(),
        ))
        .await
        .unwrap();
    assert!(
        bob_zero_space_auth.spaces().is_empty(),
        "pg={pg}: narrowed PAT after removal from its only Space must have zero Space grants"
    );
    let zero_sys_res = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(bob_zero_space_auth, budget()),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([204; 16]),
            },
            "use_role",
            json!({ "role": "research" }),
        )
        .await;
    assert!(
        matches!(
            zero_sys_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: zero-space PAT must not activate muted system role, got {:?}",
        zero_sys_res.err()
    );

    // -----------------------------------------------------------------------
    // 2. `start_session(role=...)` pre-episode budget validation AND idempotent
    //    replay pinning (`start_session` + `use_role`) after post-commit edits.
    // -----------------------------------------------------------------------
    let huge_instructions = "oversized role instructions body ".repeat(2600);
    let _ = call(
        &fixture,
        &human,
        210,
        "create_ability",
        json!({
            "kind": "role",
            "name": "sec-huge-role",
            "description": "Exceeds 16k activation token ceiling",
            "instructions": huge_instructions,
            "scope": { "kind": "space" },
        }),
    )
    .await
    .unwrap();
    let created_retry_role = call(
        &fixture,
        &human,
        211,
        "create_ability",
        json!({
            "kind": "role",
            "name": "sec-retry-role",
            "description": "Compact initial role",
            "instructions": "Original compact instructions rev1.",
            "scope": { "kind": "space" },
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let retry_role_ref = created_retry_role["ref"].as_str().unwrap().to_owned();
    let retry_role_rev1 = created_retry_role["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();

    // Oversized role must fail with BudgetExceeded WITHOUT creating episode "sec-never-squatted".
    let squat_res = call(
        &fixture,
        &human,
        212,
        "start_session",
        json!({
            "session": { "name": "sec-never-squatted" },
            "role": "sec-huge-role",
        }),
    )
    .await;
    assert!(
        matches!(
            squat_res,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: expected BudgetExceeded on oversized start_session role, got {:?}",
        squat_res.err()
    );
    let clean_start = call(
        &fixture,
        &human,
        213,
        "start_session",
        json!({
            "session": { "name": "sec-never-squatted" },
            "role": "sec-retry-role",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        clean_start["session"]["state"], "new",
        "pg={pg}: failed oversized start_session must not squat/create episode row"
    );
    assert_eq!(clean_start["activeRole"]["versionToken"], retry_role_rev1);
    let replay_session_id = clean_start["session"]["id"].as_str().unwrap().to_owned();

    // Call `use_role(session=...)` once with request_key 214 (binds rev1), then bloat
    // the live role past 16k tokens and replay BOTH `start_session` (key 213) and
    // `use_role` (key 214) — both must replay pinned rev1 cleanly!
    let first_use = call(
        &fixture,
        &human,
        214,
        "use_role",
        json!({
            "session": replay_session_id,
            "role": "sec-retry-role",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(first_use["versionToken"], retry_role_rev1);

    let _ = call(
        &fixture,
        &human,
        215,
        "edit_ability",
        json!({
            "ref": retry_role_ref,
            "instructions": huge_instructions,
        }),
    )
    .await
    .unwrap();

    let replayed_start = call(
        &fixture,
        &human,
        213,
        "start_session",
        json!({
            "session": { "name": "sec-never-squatted" },
            "role": "sec-retry-role",
        }),
    )
    .await
    .unwrap_or_else(|e| panic!("pg={pg}: idempotent start_session replay after role bloat must succeed with pinned rev1: {e:?}"))
    .structured_content;
    assert_eq!(
        replayed_start["activeRole"]["versionToken"], retry_role_rev1,
        "pg={pg}: replayed start_session must return pinned rev1 matching episode.active_role"
    );
    assert_eq!(
        replayed_start["activeRole"]["instructions"],
        "Original compact instructions rev1."
    );

    let replayed_use = call(
        &fixture,
        &human,
        214,
        "use_role",
        json!({
            "session": replay_session_id,
            "role": "sec-retry-role",
        }),
    )
    .await
    .unwrap_or_else(|e| panic!("pg={pg}: idempotent use_role replay after role bloat must succeed with pinned rev1: {e:?}"))
    .structured_content;
    assert_eq!(
        replayed_use["versionToken"], retry_role_rev1,
        "pg={pg}: replayed use_role must return pinned rev1"
    );
    assert_eq!(
        replayed_use["instructions"],
        "Original compact instructions rev1."
    );

    // RoleBindPlan in control `mcp_dedup.safe_result` must remain strictly content-free
    // (zero persisted role name/description), and after deleting the role note,
    // `use_role` replay must fail closed (`ResourceNotFound`) while `start_session`
    // replay degrades `activeRole` cleanly to null.
    let leaked_role_frontmatter = fixture
        .storage
        .observer
        .count(
            "SELECT COUNT(*) FROM mcp_dedup \
             WHERE safe_result LIKE '%Compact initial role%' \
                OR safe_result LIKE '%sec-retry-role%'",
        )
        .await;
    assert_eq!(
        leaked_role_frontmatter, 0,
        "pg={pg}: RoleBindPlan in mcp_dedup.safe_result must not persist ability frontmatter"
    );
    let _ = call(
        &fixture,
        &human,
        219,
        "delete_ability",
        json!({ "ref": retry_role_ref }),
    )
    .await
    .unwrap();
    let deleted_use_replay = call(
        &fixture,
        &human,
        214,
        "use_role",
        json!({
            "session": replay_session_id,
            "role": "sec-retry-role",
        }),
    )
    .await;
    assert!(
        matches!(
            deleted_use_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: replaying use_role after deleting the bound role note must fail closed with ResourceNotFound, got {:?}",
        deleted_use_replay.err()
    );
    let deleted_start_replay = call(
        &fixture,
        &human,
        213,
        "start_session",
        json!({
            "session": { "name": "sec-never-squatted" },
            "role": "sec-retry-role",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert!(
        deleted_start_replay["activeRole"].is_null(),
        "pg={pg}: replaying start_session after deleting the bound role note must degrade activeRole to null"
    );

    // -----------------------------------------------------------------------
    // 3. `preview_proposed_diff` mid-call session revocation must fail closed
    //    and never return `unified_preview` to a revoked session.
    // -----------------------------------------------------------------------
    let personal_space = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap();
    let personal_epoch = fixture
        .canonical
        .read_space(&personal_space.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let personal_proj = FolderId::from_bytes([216; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal_space.history.clone(),
            active_epoch: personal_epoch,
            folder_id: personal_proj.clone(),
            parent: None,
            slug: "home-proj".into(),
            display_name: "Home Proj".into(),
            is_project: true,
            project_slug: Some("home-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let personal_ctx = SpaceContext::new(
        human.auth().clone(),
        personal_space.history.clone(),
        budget(),
    )
    .unwrap();
    let prop_note_id = NoteId::from_bytes([217; 16]);
    fixture
        .canonical
        .create_note(
            personal_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([217; 16]),
                    hash: ContentDigest::from_bytes([217; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: prop_note_id.clone(),
                    parent: Some(personal_proj.clone()),
                    slug: "preview-target".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Preview Target\n\nOriginal line before edit.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 218, true, 2048,
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        220,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_space.history.space_id.clone(),
        },
        [DocClass::UserDoc].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        225,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        230,
        ProviderAttachmentTarget::Space(shared.history.space_id.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;

    let (confirm_req, _) = super::proposal_note_cases::pending_note_action(
        &fixture,
        &personal_ctx,
        &local.resource.id,
        &local.model,
        235,
        "edit_note",
        json!({
            "ref": prop_note_id,
            "operation": "findReplace",
            "find": "Original line before edit.",
            "content": "Updated line for preview.",
        }),
    )
    .await;
    let owner_sess_tok = mint(TokenKind::Session).unwrap();
    fixture
        .storage
        .observer
        .seed_session(
            &owner_id,
            &AuthSessionId::from_bytes([238; 16]),
            &owner_sess_tok,
            fixture.storage.clock.0.load(Ordering::SeqCst),
        )
        .await;
    let owner_sess_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Session,
            owner_sess_tok.secret.expose(),
        ))
        .await
        .unwrap();
    let (prev_entered, prev_release) = fixture.projections.pause_note_read();
    let preview_task = tokio::spawn({
        let registry = Arc::clone(&fixture.registry);
        let req = confirm_req.clone();
        async move {
            registry
                .preview_proposed_diff(AccountContext::new(owner_sess_auth, budget()), req)
                .await
        }
    });
    timeout(Duration::from_secs(5), prev_entered)
        .await
        .unwrap()
        .unwrap();
    fixture
        .control
        .logout(support::evidence(
            AuthEvidenceKind::Session,
            owner_sess_tok.secret.expose(),
        ))
        .await
        .unwrap();
    prev_release.send(()).unwrap();
    let preview_res = timeout(Duration::from_secs(5), preview_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            preview_res,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: preview_proposed_diff after mid-call session logout must fail with AuthenticationFailed, got {preview_res:?}"
    );

    // -----------------------------------------------------------------------
    // 3b. Proposal planning TOCTOU: moving a note out of a project-only consented
    //     project into an unconsented sibling project AFTER `admit_proposal_targets`
    //     and BEFORE `plan_proposal`'s `corpus::note_document` MUST fail closed with
    //     `ResourceNotFound` (no `findReplace` body oracle, no proposal generated).
    // -----------------------------------------------------------------------
    let proj_only_space = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 247).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([247; 16]),
                    kind: SpaceKind::Shared,
                    name: "Project Only Consent Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human_with_proj_space = AccountContext::new(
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
    );
    let proj_only_ctx = SpaceContext::new(
        human_with_proj_space.auth().clone(),
        proj_only_space.history.clone(),
        budget(),
    )
    .unwrap();
    let proj_only_epoch = fixture
        .canonical
        .read_space(&proj_only_space.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let consented_proj_id = FolderId::from_bytes([248; 16]);
    let unconsented_proj_id = FolderId::from_bytes([249; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: proj_only_space.history.clone(),
            active_epoch: proj_only_epoch,
            folder_id: consented_proj_id.clone(),
            parent: None,
            slug: "consented-proj".into(),
            display_name: "Consented Project".into(),
            is_project: true,
            project_slug: Some("consented-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: proj_only_space.history.clone(),
            active_epoch: proj_only_epoch,
            folder_id: unconsented_proj_id.clone(),
            parent: None,
            slug: "unconsented-proj".into(),
            display_name: "Unconsented Project".into(),
            is_project: true,
            project_slug: Some("unconsented-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    approve_disclosure(
        &fixture,
        &human_with_proj_space,
        &local,
        249,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: proj_only_space.history.space_id.clone(),
        },
        [DocClass::UserDoc].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human_with_proj_space,
        &local,
        250,
        ProviderAttachmentTarget::Space(proj_only_space.history.space_id.clone()),
        [DocClass::UserDoc].into(),
    )
    .await;
    let race_note_id = NoteId::from_bytes([251; 16]);
    let race_note_rev = fixture
        .canonical
        .create_note(
            proj_only_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: proj_only_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([251; 16]),
                    hash: ContentDigest::from_bytes([251; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: race_note_id.clone(),
                    parent: Some(consented_proj_id.clone()),
                    slug: "toctou-target".into(),
                    class: DocClass::UserDoc,
                    carrier: "# TOCTOU Target\n\nConfidential note body.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap()
        .value
        .revision;
    let toctou_thread = ChatThreadId::from_bytes([252; 16]);
    let toctou_run = AgentRunId::from_bytes([252; 16]);
    let toctou_run_auth = human_with_proj_space
        .auth()
        .for_agent_run(
            toctou_run.clone(),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human_with_proj_space.auth().spaces().clone(),
        )
        .unwrap();
    let toctou_run_scope = SpaceContext::new(
        toctou_run_auth.clone(),
        personal_space.history.clone(),
        budget(),
    )
    .unwrap();
    fixture
        .canonical
        .create_chat(
            personal_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([252; 16]),
                    hash: ContentDigest::from_bytes([252; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: toctou_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Proposal TOCTOU".into(),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        fixture
            .canonical
            .claim_active_run(
                toctou_run_scope.clone(),
                ClaimChatRun {
                    thread: toctou_thread.clone(),
                    run: toctou_run,
                    expected_leaf: ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed
    );
    let toctou_key = CommandKey::from_bytes([253; 16]);
    let toctou_args = json!({
        "ref": race_note_id,
        "versionToken": race_note_rev,
        "operation": "findReplace",
        "find": "definitely-absent-toctou-probe",
        "content": "replacement",
    });
    let toctou_model = fixture
        .canonical
        .append_chat(
            toctou_run_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: toctou_key.clone(),
                    hash: ContentDigest::from_bytes([253; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: toctou_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Propose an edit after move.".into()),
                    tool_calls: vec![notarium_core::ports::provider::ProviderToolCall {
                        id: notarium_core::ports::provider::ProviderToolCallId::new(
                            toctou_key.as_str().into(),
                        )
                        .unwrap(),
                        name: "edit_note".into(),
                        arguments: toctou_args
                            .as_object()
                            .unwrap()
                            .clone()
                            .into_iter()
                            .collect(),
                    }],
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: vec![],
                    tainted: false,
                },
            },
        )
        .await
        .unwrap();
    toctou_run_auth.taint().mark_external_read();
    let (toctou_entered, toctou_release) = fixture.projections.pause_note_read();
    let mut toctou_task = tokio::spawn({
        let registry = Arc::clone(&fixture.registry);
        let provider_id = local.resource.id.clone();
        let model_id = local.model.clone();
        let source_scope = personal_space.history.clone();
        let owner = human_with_proj_space.clone();
        async move {
            registry
                .call_personal_tool(
                    McpInvocationContext {
                        account: AccountContext::new(toctou_run_auth, budget()),
                        target: EgressTarget::InAppProvider {
                            provider: provider_id,
                            model: model_id,
                            primary_project: None,
                        },
                        request_key: toctou_key,
                    },
                    notarium_agents::mcp::PersonalToolInvocation {
                        source: source_scope,
                        thread: toctou_thread,
                        leaf: toctou_model.value.seq,
                        owner,
                    },
                    "edit_note",
                    toctou_args,
                )
                .await
        }
    });
    tokio::select! {
        entered = timeout(Duration::from_secs(5), toctou_entered) => {
            entered.expect("plan_proposal must reach snapshot() after admit_proposal_targets").unwrap();
        }
        res = &mut toctou_task => {
            panic!(
                "pg={pg}: call_personal_tool exited before plan_proposal snapshot() with {:?}",
                res.unwrap().err()
            );
        }
    }
    fixture
        .canonical
        .delete_note(
            proj_only_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: proj_only_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([254; 16]),
                    hash: ContentDigest::from_bytes([254; 32]),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: race_note_id,
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let _ = unconsented_proj_id;
    toctou_release.send(()).unwrap();
    let toctou_res = timeout(Duration::from_secs(5), toctou_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            toctou_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: moving note into unconsented project before plan_proposal must fail closed with ResourceNotFound (not content oracle), got {:?}",
        toctou_res.err()
    );

    // -----------------------------------------------------------------------
    // 4. Zero-taint cross-space oracles in `ability_tools` (`list_abilities` & `get_ability`):
    //    - malformed syntax `ref: ".."` rejects BEFORE resolving foreign project (no oracle)
    //    - `ScopeMismatch` involving a consented foreign Space commits `BranchTaint`!
    // -----------------------------------------------------------------------
    let run_auth_1 = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([239; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let bad_syntax_res = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(run_auth_1.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([239; 16]),
            },
            "get_ability",
            json!({
                "ref": "..",
                "project": format!("{}/shared-proj", shared_space_info.slug),
            }),
        )
        .await;
    assert!(
        matches!(
            bad_syntax_res,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "pg={pg}: expected InvalidState for malformed selector, got {:?}",
        bad_syntax_res.err()
    );
    assert!(
        !run_auth_1.taint().is_tainted(),
        "pg={pg}: malformed selector must reject before touching foreign project"
    );

    let run_auth_2 = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([240; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    assert!(!run_auth_2.taint().is_tainted());
    let mismatch_res = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(run_auth_2.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([240; 16]),
            },
            "list_abilities",
            json!({
                "project": format!("{}/home-proj", personal_space.slug),
                "space": shared_space_info.slug,
            }),
        )
        .await;
    assert!(
        matches!(
            mismatch_res,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::ScopeMismatch
        ),
        "pg={pg}: expected ScopeMismatch, got {:?}",
        mismatch_res.err()
    );
    assert!(
        run_auth_2.taint().is_tainted(),
        "pg={pg}: ScopeMismatch probing a consented foreign Space must taint the caller"
    );

    // -----------------------------------------------------------------------
    // 5. Keeper `read_classes` excludes `DocClass::EncryptedNote` at `claim_schedule`
    //    AND redacting an active `KeeperLog` immediately cancels the local Keeper run.
    // -----------------------------------------------------------------------
    let keeper_role_res = call(
        &fixture,
        &human,
        241,
        "create_ability",
        json!({
            "kind": "role",
            "name": "sec-keeper-role",
            "description": "Keeper role for redaction test",
            "instructions": "Run briefly and wait.",
            "scope": { "kind": "space", "space": shared_space_info.slug },
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let keeper_role_id =
        AbilityIdentity::parse_mute_key(keeper_role_res["ref"].as_str().unwrap()).unwrap();
    let keeper_role_rev =
        RevisionId::parse(keeper_role_res["versionToken"].as_str().unwrap()).unwrap();
    let approved_role = AbilityRef {
        identity: keeper_role_id,
        scope: AbilityScope::Space(shared.history.space_id.clone()),
        revision: keeper_role_rev,
    };
    let due_ts = Timestamp::parse("2025-05-01T03:00:00Z").unwrap();
    fixture
        .storage
        .clock
        .0
        .store(due_ts.unix_seconds() * 1000, Ordering::SeqCst);
    let sched_id = ScheduleId::from_bytes([242; 16]);
    let sched_project = FolderRef {
        space_id: shared.history.space_id.clone(),
        folder_id: shared_project.clone(),
    };
    local
        .provider
        .set_preference(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 243).await,
                input: SetProviderPreference {
                    scope: ProviderPreferenceScope::Project(sched_project.clone()),
                    kind: PreferenceModelKind::Completion,
                    resource: local.resource.id.clone(),
                    model: local.model.clone(),
                },
            },
        )
        .await
        .unwrap();
    let schedule = fixture
        .control
        .create_schedule(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 242).await,
                input: CreateSchedule {
                    id: sched_id.clone(),
                    definition: ScheduleDefinition {
                        space: shared.history.space_id.clone(),
                        project: Some(sched_project.clone()),
                        title: "Sec Keeper Redact".into(),
                        init_prompt: "Check project status.".into(),
                        cron: "0 0 3 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: approved_role.clone(),
                        limits: RunLimits {
                            max_steps: 2,
                            max_tokens: 16_384,
                            timeout_ms: 20_000,
                        },
                    },
                    approved_skills: Vec::new(),
                    next_slot: due_ts,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;

    // 5a: Direct `claim_schedule` check: Keeper context MUST exclude `DocClass::EncryptedNote`
    //     and direct canonical `get_note` on `encrypted_id` must return `ResourceNotFound`.
    let claim_probe = fixture
        .control
        .claim_schedule(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
                budget: budget(),
            },
            ClaimSchedule {
                schedule: sched_id.clone(),
                slot: due_ts,
                current_role: approved_role,
                expected: schedule.revision,
            },
        )
        .await
        .unwrap();
    let ScheduleClaim::Claimed {
        context: keeper_ctx,
        run: probe_run,
        lease: probe_lease,
        ..
    } = claim_probe
    else {
        panic!("pg={pg}: expected ScheduleClaim::Claimed");
    };
    let keeper_grant = keeper_ctx
        .auth()
        .spaces()
        .get(&shared.history.space_id)
        .unwrap();
    assert!(
        !keeper_grant.read_classes.contains(&DocClass::EncryptedNote),
        "pg={pg}: claimed Keeper context must exclude DocClass::EncryptedNote"
    );
    let keeper_enc_err = fixture
        .canonical
        .get_note(
            *keeper_ctx.clone(),
            GetNote {
                note: encrypted_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .expect_err(
            "pg={pg}: direct canonical get_note on EncryptedNote with Keeper context must fail",
        );
    assert!(
        matches!(
            keeper_enc_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: expected ResourceNotFound for Keeper direct EncryptedNote read, got {keeper_enc_err:?}"
    );
    let keeper_log_id = keeper_ctx
        .auth()
        .keeper_log()
        .cloned()
        .expect("claimed Keeper context must carry keeper_log");
    fixture
        .canonical
        .create_chat(
            *keeper_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([244; 16]),
                    hash: ContentDigest::from_bytes([244; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: keeper_log_id.clone(),
                    kind: ChatThreadKind::KeeperLog,
                    owner: owner_id.clone(),
                    project_folder: Some(shared_project),
                    title: "Sec Keeper Redact".into(),
                },
            },
        )
        .await
        .unwrap();
    let seed_entry = fixture
        .canonical
        .append_chat(
            *keeper_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([245; 16]),
                    hash: ContentDigest::from_bytes([245; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: keeper_log_id.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Seed entry to redact during Keeper run.".into()),
                    tool_calls: vec![],
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: vec![],
                    tainted: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let seed_rev = seed_entry
        .thread_revision
        .expect("append_chat must populate thread_revision");
    fixture
        .control
        .record_schedule_result(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
                budget: budget(),
            },
            ScheduleResult {
                schedule: sched_id,
                run: probe_run,
                lease: probe_lease,
                outcome: ScheduleOutcome::Succeeded,
            },
        )
        .await
        .unwrap();

    // 5b: Drive an active Keeper run via `KeeperScheduler`; while its provider request is
    //     in flight, owner redacts the KeeperLog entry via `AgentRunSupervisor::redact_chat_entry`.
    //     The active local Keeper MUST be cancelled immediately via RevocationHub!
    let scheduler = KeeperScheduler::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let tick_ts = Timestamp::parse("2025-05-02T03:05:00Z").unwrap();
    fixture
        .storage
        .clock
        .0
        .store(tick_ts.unix_seconds() * 1000, Ordering::SeqCst);
    let mut keeper_worker = tokio::spawn({
        let scheduler = scheduler.clone();
        async move { scheduler.tick(tick_ts).await.unwrap() }
    });
    let (_keeper_wire, _keeper_req) = tokio::select! {
        req = timeout(Duration::from_secs(10), super::runtime_ability_cases::read_request(&listener)) => {
            req.expect("pg={pg}: Keeper must dispatch provider request")
        }
        res = &mut keeper_worker => panic!("pg={pg}: Keeper exited before provider request: {res:?}"),
    };
    supervisor
        .redact_chat_entry(
            human,
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history,
                    actor: owner_id,
                    key: CommandKey::from_bytes([246; 16]),
                    hash: ContentDigest::from_bytes([246; 32]),
                },
                preconditions: Preconditions::default(),
                input: RedactChatEntry {
                    thread: keeper_log_id,
                    entry: seed_entry.seq,
                    expected_thread_revision: seed_rev,
                },
            },
        )
        .await
        .unwrap();
    let tick_summary = timeout(Duration::from_secs(5), keeper_worker)
        .await
        .expect("pg={pg}: redacting KeeperLog must immediately cancel the active local Keeper")
        .unwrap();
    assert_eq!(tick_summary.claimed, 1);

    supervisor.shutdown();
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_provider_cursor_role_replay_and_handoff_slot_bounds() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_provider_cursor_role_replay_and_handoff_slot_bounds(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_provider_cursor_role_replay_and_handoff_slot_bounds() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_provider_cursor_role_replay_and_handoff_slot_bounds(true)).await;
}

async fn exercise_provider_cursor_role_replay_and_handoff_slot_bounds(pg: bool) {
    use notarium_agents::chats::StartChatRun;
    use notarium_core::{
        auth::SpaceRole,
        error::BudgetKind,
        ports::{AuthEvidenceKind, BearerScope, CreatePat, MembershipChange, NewAccount},
        receipt::CommandIdentity,
    };

    let mut fixture = RuntimeFixture::open_named(pg, "prov_cursor_handoff").await;
    let owner_id = fixture.human.auth().principal().clone();
    let human = AccountContext::new(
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
    );

    let shared = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xD1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Handoff Shared Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let personal_space = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap();
    let shared_ctx =
        SpaceContext::new(human.auth().clone(), shared.history.clone(), budget()).unwrap();
    let shared_epoch = fixture
        .canonical
        .read_space(&shared.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let shared_proj = FolderId::from_bytes([0xD2; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared.history.clone(),
            active_epoch: shared_epoch,
            folder_id: shared_proj.clone(),
            parent: None,
            slug: "shared-alpha".into(),
            display_name: "Shared Alpha".into(),
            is_project: true,
            project_slug: Some("shared-alpha".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let archive_dir = FolderId::from_bytes([0xD3; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared.history.clone(),
            active_epoch: shared_epoch,
            folder_id: archive_dir.clone(),
            parent: Some(shared_proj.clone()),
            slug: "archive".into(),
            display_name: "Archive".into(),
            is_project: false,
            project_slug: None,
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    let shared_space_info = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.id == shared.history.space_id)
        .unwrap();
    let proj_handle = format!("{}/shared-alpha", shared_space_info.slug);

    // 1. `list_project_abilities`: deduplicates duplicate FolderIds and rejects >512 projects.
    let role_created = call(
        &fixture,
        &human,
        2,
        "create_ability",
        json!({
            "kind": "role",
            "name": "moved-replay-role",
            "instructions": "Pinned role instructions before move.",
            "scope": {
                "kind": "project",
                "project": proj_handle,
            },
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let moved_role_note_id = NoteId::parse(role_created["noteId"].as_str().unwrap()).unwrap();
    let single_ab = notarium_core::ports::ControlCatalogPort::list_project_abilities(
        &fixture.canonical,
        shared_ctx.clone(),
        vec![shared_proj.clone()],
    )
    .await
    .unwrap();
    let dup_ab = notarium_core::ports::ControlCatalogPort::list_project_abilities(
        &fixture.canonical,
        shared_ctx.clone(),
        vec![shared_proj.clone(), shared_proj.clone()],
    )
    .await
    .unwrap();
    assert_eq!(single_ab.len(), 1);
    assert_eq!(
        dup_ab.len(),
        1,
        "pg={pg}: list_project_abilities must deduplicate repeated project FolderIds"
    );
    let oversized_projects: Vec<FolderId> = (0
        ..(notarium_core::ports::MAX_PROJECT_ABILITIES_PROJECTS + 1))
        .map(|i| {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&(i as u64 + 1).to_be_bytes());
            FolderId::from_bytes(b)
        })
        .collect();
    let cap_err = notarium_core::ports::ControlCatalogPort::list_project_abilities(
        &fixture.canonical,
        shared_ctx.clone(),
        oversized_projects,
    )
    .await
    .expect_err("pg={pg}: >512 projects must fail with BudgetExceeded");
    assert!(
        matches!(
            cap_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "pg={pg}: expected BudgetExceeded on >512 projects, got {cap_err:?}"
    );

    // 2. `load_pinned_role_snapshot`: moving an active bound role note out of `.abilities/`
    //    must make `use_role` replay fail closed (`ResourceNotFound`) and `start_session`
    //    replay degrade `activeRole` to `null` (matching `diagnostics: ["role_unavailable"]`).
    let started = call(
        &fixture,
        &human,
        3,
        "start_session",
        json!({
            "project": proj_handle,
            "session": { "name": "moved-role-ep" },
            "role": "moved-replay-role",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let ep_id = started["session"]["id"].as_str().unwrap().to_owned();
    assert_eq!(started["activeRole"]["name"], "moved-replay-role");
    let first_use = call(
        &fixture,
        &human,
        4,
        "use_role",
        json!({
            "session": ep_id,
            "role": "moved-replay-role",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(first_use["name"], "moved-replay-role");

    // Move the active role note out of `.abilities/` into `shared-alpha/archive/`!
    fixture
        .canonical
        .move_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([5; 16]),
                    hash: ContentDigest::from_bytes([5; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::MoveNote {
                    note: moved_role_note_id.clone(),
                    parent: Some(archive_dir),
                    slug: "moved-replay-role".into(),
                },
            },
        )
        .await
        .unwrap();
    let moved_use_replay = call(
        &fixture,
        &human,
        4,
        "use_role",
        json!({
            "session": ep_id,
            "role": "moved-replay-role",
        }),
    )
    .await;
    assert!(
        matches!(
            moved_use_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: use_role replay after moving bound role note out of .abilities/ must fail closed, got {:?}",
        moved_use_replay.err()
    );
    let moved_start_replay = call(
        &fixture,
        &human,
        3,
        "start_session",
        json!({
            "project": proj_handle,
            "session": { "name": "moved-role-ep" },
            "role": "moved-replay-role",
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert!(
        moved_start_replay["activeRole"].is_null(),
        "pg={pg}: start_session replay after moving bound role note out of .abilities/ must degrade activeRole to null, got {moved_start_replay:?}"
    );

    // 3. `ExternalMcp` `trashed_replay_write_notes`: mid-call `Editor -> Viewer` demotion
    //    during trashed `edit_note` replay MUST fail with `SpaceReadOnly` (not pass via
    //    read-only `listing`), AND `remember_about_user` post-call PAT revocation MUST fail
    //    with `AuthenticationFailed` on `Ok(payload)`.
    let bob_id = fixture
        .control
        .create_account(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 6).await,
                input: NewAccount {
                    username: "bob_replay".into(),
                    email: None,
                    display_name: "Bob Replay".into(),
                },
            },
        )
        .await
        .unwrap()
        .value
        .id;
    let mem_add = fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([7; 16]),
                member: bob_id.clone(),
                role: Some(SpaceRole::Editor),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();
    let bob_sess_tok =
        notarium_control::auth::token::mint(notarium_control::auth::token::TokenKind::Session)
            .unwrap();
    fixture
        .storage
        .observer
        .seed_session(
            &bob_id,
            &notarium_core::ids::AuthSessionId::from_bytes([0xD5; 16]),
            &bob_sess_tok,
            fixture
                .storage
                .clock
                .0
                .load(std::sync::atomic::Ordering::SeqCst),
        )
        .await;
    let bob_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Session,
            bob_sess_tok.secret.expose(),
        ))
        .await
        .unwrap();
    let bob_ctx = AccountContext::new(bob_auth, budget());

    let trash_note_id = NoteId::from_bytes([0xD6; 16]);
    fixture
        .canonical
        .create_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([8; 16]),
                    hash: ContentDigest::from_bytes([8; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: trash_note_id.clone(),
                    parent: Some(shared_proj.clone()),
                    slug: "trashed-edit-replay".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Trashed Replay\n\nBefore edit.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let edit_args = json!({
        "ref": trash_note_id,
        "operation": "findReplace",
        "find": "Before edit.",
        "content": "After edit.",
        "idempotencyKey": "k-trash-edit",
    });
    call(&fixture, &bob_ctx, 9, "edit_note", edit_args.clone())
        .await
        .unwrap();
    fixture
        .canonical
        .delete_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([10; 16]),
                    hash: ContentDigest::from_bytes([10; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::DeleteNote {
                    note: trash_note_id.clone(),
                    disposition: notarium_core::ports::DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let (note_entered, note_release) = fixture.projections.pause_note_metadata();
    let bob_replay_task = tokio::spawn({
        let registry = Arc::clone(&fixture.registry);
        let auth = bob_ctx.auth().clone();
        let args = edit_args;
        async move {
            registry
                .call_tool(
                    McpInvocationContext {
                        account: AccountContext::new(auth, budget()),
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([11; 16]),
                    },
                    "edit_note",
                    args,
                )
                .await
        }
    });
    timeout(Duration::from_secs(5), note_entered)
        .await
        .unwrap()
        .unwrap();
    fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([12; 16]),
                member: bob_id.clone(),
                role: Some(SpaceRole::Viewer),
                expected: mem_add.revision,
            },
        )
        .await
        .unwrap();
    note_release.send(()).unwrap();
    let bob_replay_res = timeout(Duration::from_secs(5), bob_replay_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            bob_replay_res,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: mid-call Editor->Viewer demotion on trashed edit_note replay must fail with SpaceReadOnly, got {:?}",
        bob_replay_res.err()
    );

    // `remember_about_user` post-call PAT revocation must fail with `AuthenticationFailed`.
    let owner_acct_rev = fixture
        .control
        .account(human.clone(), owner_id.clone())
        .await
        .unwrap()
        .revision;
    let owner_pat = fixture
        .control
        .create_pat(
            human.clone(),
            CreatePat {
                name: "mem-revoke-pat".into(),
                scope: BearerScope::Write,
                ability_write: false,
                selected_spaces: None,
                expires_at_ms: None,
                expected: owner_acct_rev,
            },
        )
        .await
        .unwrap()
        .value;
    let owner_pat_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Pat,
            owner_pat.token.expose(),
        ))
        .await
        .unwrap();
    let (mem_entered, mem_release) = fixture.projections.pause_after_memory_append();
    let mem_task = tokio::spawn({
        let registry = Arc::clone(&fixture.registry);
        async move {
            registry
                .call_tool(
                    McpInvocationContext {
                        account: AccountContext::new(owner_pat_auth, budget()),
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([14; 16]),
                    },
                    "remember_about_user",
                    json!({
                        "category": "preferences",
                        "observation": "Prefers concise output.",
                    }),
                )
                .await
        }
    });
    timeout(Duration::from_secs(5), mem_entered)
        .await
        .unwrap()
        .unwrap();
    fixture
        .control
        .revoke_pat(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 15).await,
                input: RevokePat {
                    account: owner_id.clone(),
                    token: owner_pat.metadata.id,
                },
            },
        )
        .await
        .unwrap();
    mem_release.send(()).unwrap();
    let mem_res = timeout(Duration::from_secs(5), mem_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            mem_res,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: remember_about_user must revalidate PAT on Ok(payload), got {:?}",
        mem_res.err()
    );

    // 4. `resolve_ability` bare-name miss with a consented foreign Space ability
    //    must commit `BranchTaint`.
    let _foreign_role = call(
        &fixture,
        &human,
        16,
        "create_ability",
        json!({
            "kind": "role",
            "name": "foreign-secret-role",
            "instructions": "Foreign role instructions.",
            "scope": { "kind": "space", "space": shared.history.space_id },
        }),
    )
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 20, true, 2048,
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        25,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_space.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        30,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        35,
        ProviderAttachmentTarget::Space(shared.history.space_id.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;

    let agent_auth_miss = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xD8; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    assert!(!agent_auth_miss.taint().is_tainted());
    let miss_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(agent_auth_miss.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([41; 16]),
            },
            "get_ability",
            json!({ "ref": "nonexistent-probe-name" }),
        )
        .await;
    assert!(
        matches!(
            miss_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: expected ResourceNotFound on missing ability, got {:?}",
        miss_res.err()
    );
    assert!(
        !agent_auth_miss.taint().is_tainted(),
        "pg={pg}: unscoped bare-name ability miss under InAppProvider must stay local without foreign BranchTaint"
    );
    let explicit_miss_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(agent_auth_miss.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([43; 16]),
            },
            "get_ability",
            json!({ "ref": "nonexistent-probe-name", "space": shared.slug }),
        )
        .await;
    assert!(matches!(
        explicit_miss_res,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(
        agent_auth_miss.taint().is_tainted(),
        "pg={pg}: explicit foreign ability miss must commit BranchTaint fail-closed"
    );

    let agent_auth_wrong_kind = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xD9; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let wrong_kind_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(agent_auth_wrong_kind.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([42; 16]),
            },
            "use_skill",
            json!({ "skill": "foreign-secret-role", "space": shared.slug }),
        )
        .await;
    assert!(
        matches!(
            wrong_kind_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: expected ResourceNotFound on wrong-kind foreign ability, got {:?}",
        wrong_kind_res.err()
    );
    assert!(
        agent_auth_wrong_kind.taint().is_tainted(),
        "pg={pg}: explicit foreign wrong-kind probe must commit BranchTaint"
    );

    // 5. `MAX_CONCURRENT_CHAT_RUNS` handoff permit inheritance at saturation:
    //    draining 63/64 slots leaves 1 slot; starting Thread A consumes it (0 available);
    //    handing off a queued follow-up on Thread A must inherit that exact slot (still 0
    //    available after predecessor exits), blocking Thread B with `RateLimited(Concurrency)`,
    //    and releasing the slot only once Thread A's handoff finishes.
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let _drained = supervisor
        .try_acquire_test_run_slots(63)
        .expect("fresh supervisor must have 64 run slots");
    assert_eq!(supervisor.available_run_slots(), 1);

    let personal_ctx = SpaceContext::new(
        human.auth().clone(),
        personal_space.history.clone(),
        budget(),
    )
    .unwrap();
    let thread_a = ChatThreadId::from_bytes([0xDA; 16]);
    let thread_b = ChatThreadId::from_bytes([0xDB; 16]);
    for (idx, tid) in [(50u8, &thread_a), (51u8, &thread_b)] {
        fixture
            .canonical
            .create_chat(
                personal_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_space.history.clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([idx; 16]),
                        hash: ContentDigest::from_bytes([idx; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateChat {
                        thread: tid.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner_id.clone(),
                        project_folder: None,
                        title: format!("Slot Thread {idx}"),
                    },
                },
            )
            .await
            .unwrap();
    }
    let chat_opts = ChatRunOptions {
        provider: Some(local.resource.id.clone()),
        model: Some(local.model.clone()),
        ..ChatRunOptions::default()
    };
    let first_sub = supervisor
        .enqueue_input(
            human.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([52; 16]),
                    hash: ContentDigest::from_bytes([52; 32]),
                },
                id: PendingInputId::from_bytes([52; 16]),
                thread: thread_a.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                body: "First turn at saturation.".into(),
                mentions_agent: true,
            },
            chat_opts.clone(),
        )
        .await
        .unwrap();
    let SubmitUserChatOutcome::Appended(first_entry) = first_sub.outcome else {
        panic!("pg={pg}: expected first turn to append");
    };
    let (mut reader1, _) = timeout(
        Duration::from_secs(10),
        super::runtime_ability_cases::read_request(&listener),
    )
    .await
    .unwrap();
    assert_eq!(supervisor.available_run_slots(), 0);

    let queued = supervisor
        .enqueue_input(
            human.clone(),
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([53; 16]),
                    hash: ContentDigest::from_bytes([53; 32]),
                },
                id: PendingInputId::from_bytes([53; 16]),
                thread: thread_a.clone(),
                expected_leaf: first_entry.value.seq,
                body: "Follow-up turn at saturation.".into(),
                mentions_agent: true,
            },
            chat_opts.clone(),
        )
        .await
        .unwrap();
    assert!(
        matches!(queued.outcome, SubmitUserChatOutcome::Queued(_)),
        "pg={pg}: follow-up while Run 1 is active must queue"
    );
    super::runtime_ability_cases::send_ollama(
        &mut reader1,
        json!({"role": "assistant", "content": "Reply 1."}),
        "stop",
    )
    .await;
    drop(reader1);

    let (mut reader2, _) = timeout(
        Duration::from_secs(10),
        super::runtime_ability_cases::read_request(&listener),
    )
    .await
    .unwrap();
    // Hold the successor's provider connection open while waiting until the
    // predecessor's spawned run task has completely exited (`active_task_count == 1`),
    // proving the zero free slots come from the handed-off successor alone.
    timeout(Duration::from_secs(5), async {
        while supervisor.active_task_count() > 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("predecessor run task must exit while successor holds provider connection");
    assert_eq!(supervisor.active_task_count(), 1);
    assert_eq!(
        supervisor.available_run_slots(),
        0,
        "pg={pg}: handed-off run must hold inherited permit after predecessor exits"
    );
    let thread_b_msg = fixture
        .canonical
        .append_chat(
            personal_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([54; 16]),
                    hash: ContentDigest::from_bytes([54; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread_b.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Thread B must be rate-limited.".into()),
                    tool_calls: vec![],
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: vec![],
                    tainted: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let thread_b_err = supervisor
        .start(
            human.clone(),
            StartChatRun {
                scope: personal_space.history.clone(),
                thread: thread_b,
                expected_leaf: thread_b_msg.seq,
                options: chat_opts,
            },
        )
        .await
        .expect_err("pg={pg}: new thread must be rejected at concurrency cap during handoff");
    assert!(
        matches!(
            thread_b_err,
            PortError::Domain(DomainError::RateLimited {
                budget: BudgetKind::Concurrency,
                ..
            })
        ),
        "pg={pg}: expected RateLimited(Concurrency) on Thread B, got {thread_b_err:?}"
    );

    super::runtime_ability_cases::send_ollama(
        &mut reader2,
        json!({"role": "assistant", "content": "Reply 2."}),
        "stop",
    )
    .await;
    drop(reader2);
    timeout(Duration::from_secs(10), async {
        while supervisor.available_run_slots() != 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("pg={pg}: inherited run permit must release cleanly when handoff chain finishes");

    supervisor.shutdown();
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_provider_reconciliation_egress_and_replay_invariants() {
    let _fixture = support::AUTH_TEST_LOCK.lock().await;
    exercise_provider_reconciliation_egress_and_replay_invariants(false).await;
}

#[tokio::test]
async fn postgres_provider_reconciliation_egress_and_replay_invariants() {
    let _fixture = support::AUTH_TEST_LOCK.lock().await;
    exercise_provider_reconciliation_egress_and_replay_invariants(true).await;
}

async fn exercise_provider_reconciliation_egress_and_replay_invariants(pg: bool) {
    use notarium_agents::mcp::{EgressTarget, McpInvocationContext};
    use notarium_canonical::CreateFolderSpec;
    use notarium_core::{
        auth::{ChatAudience, InAppProviderScope, ProviderSpaceGrant, SpaceKind},
        classes::DocClass,
        ids::*,
        model::FolderRef,
        ports::{
            AccountMutation, AppendChat, ChatEntryKind, ChatInputBody, ChatThreadKind,
            ContextScope, ControlPageRequest, CreateChat, CreateNote, CreateSpace, EpisodeSelector,
            EpisodeStartResult, Mutation, Preconditions, PreferenceModelKind,
            ProviderAttachmentTarget, PutContextSet, RequestProviderAttachment,
            RevokeProviderAttachment, SelectProvider, SetContextAttachment, SpaceContext,
            StartEpisode,
        },
        receipt::CommandIdentity,
    };
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};

    let fixture = RuntimeFixture::open_named(pg, "provider_reconcile_egress_replay").await;
    let owner_id = fixture.human.auth().principal().clone();
    let base_human = fixture.human.clone();
    let personal_space = fixture
        .control
        .list_spaces(
            base_human.clone(),
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .expect("personal space");

    let shared_s = fixture
        .control
        .create_space(
            base_human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &base_human, 61).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0x61; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared Coexist".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let empty_foreign_s = fixture
        .control
        .create_space(
            base_human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &base_human, 62).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0x62; 16]),
                    kind: SpaceKind::Shared,
                    name: "Empty Foreign Abilities".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let shared_ctx =
        SpaceContext::new(human.auth().clone(), shared_s.history.clone(), budget()).unwrap();

    let s_epoch = fixture
        .canonical
        .read_space(&shared_s.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let p1 = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x63; 16]),
    };
    let p2 = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x64; 16]),
    };
    let p3_secret = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x65; 16]),
    };
    for (folder_id, slug, name) in [
        (p1.folder_id.clone(), "p1", "Project One"),
        (p2.folder_id.clone(), "p2", "Project Two"),
        (
            p3_secret.folder_id.clone(),
            "p3-secret",
            "Project Three Secret",
        ),
    ] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: shared_s.history.clone(),
                active_epoch: s_epoch,
                folder_id,
                parent: None,
                slug: slug.into(),
                display_name: name.into(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let f_epoch = fixture
        .canonical
        .read_space(&empty_foreign_s.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let f_proj = FolderRef {
        space_id: empty_foreign_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x66; 16]),
    };
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: empty_foreign_s.history.clone(),
            active_epoch: f_epoch,
            folder_id: f_proj.folder_id.clone(),
            parent: None,
            slug: "fproj".into(),
            display_name: "Foreign Empty Project".into(),
            is_project: true,
            project_slug: Some("fproj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    // 1. Space-wide and project provider attachments are mutually exclusive per
    //    (resource_id, space_id) while Personal attachments coexist with either mode.
    //    Switching modes requires revoking the active attachment first.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 20, true, 1024,
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        40,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared_s.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill].into(),
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        50,
        ProviderAttachmentTarget::Space(shared_s.history.space_id.clone()),
        [DocClass::UserDoc].into(),
    )
    .await;
    let mixed_proj_err = local
        .provider
        .request_attachment(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 60).await,
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([60; 16]),
                    expected: None,
                    resource: local.resource.id.clone(),
                    resource_consent_epoch: local.resource.consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Project(p1.clone()),
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: [DocClass::AgentMemory].into(),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await;
    assert!(
        matches!(
            mixed_proj_err,
            Err(PortError::Domain(DomainError::ValidationFailed { .. }))
        ),
        "pg={pg}: project attachment must be rejected while Space attachment is active: {mixed_proj_err:?}"
    );
    let sel_space = local
        .provider
        .select_provider(
            shared_ctx.clone(),
            SelectProvider {
                project: None,
                kind: PreferenceModelKind::Completion,
                resource: Some(local.resource.id.clone()),
                model: Some(local.model.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        sel_space.policy.allowed_classes,
        BTreeSet::from([DocClass::UserDoc]),
    );
    assert_eq!(sel_space.project_only, None);
    // Revoke the Space attachment, switch to Project(p1), then confirm Space is rejected while Project(p1) is active.
    let space_att = local
        .provider
        .list_attachments(
            human.clone(),
            local.resource.id.clone(),
            ControlPageRequest::new(50, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|att| {
            att.target == ProviderAttachmentTarget::Space(shared_s.history.space_id.clone())
        })
        .expect("space attachment");
    local
        .provider
        .revoke_attachment(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 161).await,
                input: RevokeProviderAttachment {
                    id: space_att.id,
                    expected: space_att.revision,
                },
            },
        )
        .await
        .unwrap();
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        162,
        ProviderAttachmentTarget::Project(p1.clone()),
        [DocClass::UserDoc, DocClass::AgentMemory].into(),
    )
    .await;
    let mixed_space_err = local
        .provider
        .request_attachment(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 166).await,
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([166; 16]),
                    expected: None,
                    resource: local.resource.id.clone(),
                    resource_consent_epoch: local.resource.consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Space(shared_s.history.space_id.clone()),
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: [DocClass::UserDoc].into(),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await;
    assert!(
        matches!(
            mixed_space_err,
            Err(PortError::Domain(DomainError::ValidationFailed { .. }))
        ),
        "pg={pg}: Space attachment must be rejected while Project attachment is active: {mixed_space_err:?}"
    );
    let sel_p1 = local
        .provider
        .select_provider(
            shared_ctx.clone(),
            SelectProvider {
                project: Some(p1.clone()),
                kind: PreferenceModelKind::Completion,
                resource: Some(local.resource.id.clone()),
                model: Some(local.model.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        sel_p1.policy.allowed_classes,
        BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
    );
    assert_eq!(sel_p1.project_only, Some(p1.clone()));

    // 2. Project-confined `InAppProviderScope` confinement on `context_state` and `episodes`:
    //    Space-root/P3 context sets and sibling/unpinned episodes must be hidden.
    let bundle_p1 = fixture
        .control
        .put_context_set(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 100).await,
                input: PutContextSet {
                    id: ContextSetId::from_bytes([0x67; 16]),
                    home: shared_s.history.space_id.clone(),
                    name: "Bundle P1".into(),
                    notes: vec![],
                    expected: None,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let p1_scope_rev = fixture
        .control
        .context_scope(human.clone(), ContextScope::Project(p1.clone()))
        .await
        .unwrap()
        .revision;
    fixture
        .control
        .set_context_attachment(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 101).await,
                input: SetContextAttachment {
                    scope: ContextScope::Project(p1.clone()),
                    expected: p1_scope_rev,
                    set: bundle_p1.id.clone(),
                    set_revision: bundle_p1.revision,
                    attached: true,
                },
            },
        )
        .await
        .unwrap();
    let bundle_p3 = fixture
        .control
        .put_context_set(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 102).await,
                input: PutContextSet {
                    id: ContextSetId::from_bytes([0x69; 16]),
                    home: shared_s.history.space_id.clone(),
                    name: "Bundle P3 Secret".into(),
                    notes: vec![],
                    expected: None,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let p3_scope_rev = fixture
        .control
        .context_scope(human.clone(), ContextScope::Project(p3_secret.clone()))
        .await
        .unwrap()
        .revision;
    fixture
        .control
        .set_context_attachment(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 103).await,
                input: SetContextAttachment {
                    scope: ContextScope::Project(p3_secret.clone()),
                    expected: p3_scope_rev,
                    set: bundle_p3.id.clone(),
                    set_revision: bundle_p3.revision,
                    attached: true,
                },
            },
        )
        .await
        .unwrap();
    let ep_p2 = match fixture
        .control
        .start_or_resume_episode(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 104).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: EpisodeId::from_bytes([0x71; 16]),
                        name: Some("p2-episode".into()),
                    },
                    project_hint: Some(p2.clone()),
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap()
        .value
    {
        EpisodeStartResult::New(ep) | EpisodeStartResult::Resumed(ep) => ep,
    };
    let ep_unpinned = match fixture
        .control
        .start_or_resume_episode(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 105).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: EpisodeId::from_bytes([0x72; 16]),
                        name: Some("unpinned-episode".into()),
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap()
        .value
    {
        EpisodeStartResult::New(ep) | EpisodeStartResult::Resumed(ep) => ep,
    };

    let proj_iap_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x73; 16]),
            shared_s.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            InAppProviderScope {
                provider: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: shared_s.history.space_id.clone(),
                primary_project: Some(p1.clone()),
                primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
            },
            std::collections::BTreeMap::from([(
                shared_s.history.space_id.clone(),
                ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
                    project_root: Some(p1.folder_id.clone()),
                },
            )]),
        )
        .unwrap();
    let proj_iap_ctx = AccountContext::new(proj_iap_auth.clone(), budget());
    assert!(
        matches!(
            fixture
                .control
                .context_scope(
                    proj_iap_ctx.clone(),
                    ContextScope::Space(shared_s.history.space_id.clone()),
                )
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: project-confined provider without space-wide consent must not read ContextScope::Space"
    );
    let listed_sets = fixture
        .control
        .list_context_sets(
            proj_iap_ctx.clone(),
            shared_s.history.space_id.clone(),
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        listed_sets.items.len(),
        1,
        "pg={pg}: list_context_sets must only expose consented project bundles, got {:?}",
        listed_sets.items
    );
    assert_eq!(listed_sets.items[0].id, bundle_p1.id);
    assert!(matches!(
        fixture
            .control
            .get_context_set(proj_iap_ctx.clone(), bundle_p3.id.clone())
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        fixture
            .control
            .get_episode(proj_iap_ctx.clone(), ep_p2.id.clone())
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        fixture
            .control
            .get_episode(proj_iap_ctx, ep_unpinned.id.clone())
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    // 3. Approve disclosure for personal and foreign spaces used in section 4 below.
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        120,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_space.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill].into(),
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        130,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: empty_foreign_s.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        140,
        ProviderAttachmentTarget::Space(empty_foreign_s.history.space_id.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;

    // 4. Bare-name `get_ability` miss under `InAppProvider` stays strictly
    //    local (zero foreign taint), whereas explicit foreign `space` / `project` target
    //    commits taint + witness BEFORE probing the foreign catalog (zero 0-vs-1 oracle).
    let oracle_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x7A; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            InAppProviderScope {
                provider: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: personal_space.history.space_id.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
            },
            BTreeMap::from([
                (
                    personal_space.history.space_id.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                        project_root: None,
                    },
                ),
                (
                    empty_foreign_s.history.space_id.clone(),
                    ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                        project_root: None,
                    },
                ),
            ]),
        )
        .unwrap();
    let probe_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(oracle_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0x83; 16]),
            },
            "get_ability",
            json!({"ref": "nonexistent-probe"}),
        )
        .await
        .err()
        .expect("pg={pg}: nonexistent ability probe must return ResourceNotFound");
    assert!(matches!(
        probe_err,
        PortError::Domain(DomainError::ResourceNotFound)
    ));
    assert!(
        !oracle_auth.taint().is_tainted(),
        "pg={pg}: bare-name miss under InAppProvider must stay local without tainting from foreign Spaces"
    );
    let explicit_probe_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(oracle_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0x86; 16]),
            },
            "get_ability",
            json!({"ref": "nonexistent-probe", "space": empty_foreign_s.slug}),
        )
        .await
        .err()
        .expect("pg={pg}: explicit foreign miss must return ResourceNotFound");
    assert!(matches!(
        explicit_probe_err,
        PortError::Domain(DomainError::ResourceNotFound)
    ));
    assert!(
        oracle_auth.taint().is_tainted(),
        "pg={pg}: explicit foreign ability miss must commit BranchTaint fail-closed"
    );

    let f_proj_handle = format!("{}/fproj", empty_foreign_s.slug);
    let empty_list_notes = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(oracle_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0x84; 16]),
            },
            "list_notes",
            json!({"project": f_proj_handle, "path": "does-not-exist"}),
        )
        .await
        .unwrap();
    assert!(
        !empty_list_notes.egress.folders.is_empty(),
        "pg={pg}: empty foreign list_notes on nonexistent path must record folder witness in BranchEgressScope"
    );
    let empty_list_abilities = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(oracle_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0x85; 16]),
            },
            "list_abilities",
            json!({"project": format!("{}/fproj", empty_foreign_s.slug)}),
        )
        .await
        .unwrap();
    assert!(
        !empty_list_abilities.egress.folders.is_empty(),
        "pg={pg}: empty foreign list_abilities must record folder witness in BranchEgressScope"
    );

    // 5. `append_chat` tainted entry replay must mark a fresh untainted `SpaceContext` tainted.
    let writer_auth = fixture
        .control
        .trusted_none(
            PerimeterAttestation::attest_checked()
                .with_human_management()
                .with_ability_write(),
            budget(),
        )
        .await
        .unwrap();
    let personal_ctx =
        SpaceContext::new(writer_auth, personal_space.history.clone(), budget()).unwrap();
    let replay_thread = ChatThreadId::from_bytes([0x7B; 16]);
    fixture
        .canonical
        .create_chat(
            personal_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0x7B; 16]),
                    hash: ContentDigest::from_bytes([0x7B; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: replay_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Replay taint thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let tainted_cmd = CommandIdentity {
        scope: personal_space.history.clone(),
        actor: owner_id.clone(),
        key: CommandKey::from_bytes([0x7C; 16]),
        hash: ContentDigest::from_bytes([0x7C; 32]),
    };
    let tainted_input = AppendChat {
        thread: replay_thread,
        parent: ThreadEntrySeq::ZERO,
        kind: ChatEntryKind::Human,
        body: ChatInputBody::Text("Cross-space tainted entry".into()),
        tool_calls: vec![],
        compacts_through: None,
        egress_delta: None,
        interruption: None,
        proposed_diff: None,
        proposed_effect: None,
        referenced_notes: vec![],
        tainted: true,
    };
    fixture
        .canonical
        .append_chat(
            personal_ctx.clone(),
            Mutation {
                identity: tainted_cmd.clone(),
                preconditions: Preconditions::default(),
                input: tainted_input.clone(),
            },
        )
        .await
        .unwrap();
    let fresh_auth = fixture
        .control
        .trusted_none(
            PerimeterAttestation::attest_checked()
                .with_human_management()
                .with_ability_write(),
            budget(),
        )
        .await
        .unwrap();
    assert!(!fresh_auth.taint().is_tainted());
    let fresh_ctx =
        SpaceContext::new(fresh_auth.clone(), personal_space.history.clone(), budget()).unwrap();
    let replayed = fixture
        .canonical
        .append_chat(
            fresh_ctx,
            Mutation {
                identity: tainted_cmd,
                preconditions: Preconditions::default(),
                input: tainted_input,
            },
        )
        .await
        .unwrap();
    assert!(replayed.value.tainted);
    assert!(
        fresh_auth.taint().is_tainted(),
        "pg={pg}: replaying a tainted append_chat receipt must taint the caller context"
    );

    // 6. External MCP `link_many` retry must not poison `ExternalMcpAudit` when Item 0 fails
    //    per-item space check while Item 1 commits in a sibling Space.
    let n_a = NoteId::from_bytes([0x7D; 16]);
    let n_b = NoteId::from_bytes([0x7E; 16]);
    let n_c = NoteId::from_bytes([0x7F; 16]);
    let n_d = NoteId::from_bytes([0x80; 16]);
    let foreign_ctx = SpaceContext::new(
        human.auth().clone(),
        empty_foreign_s.history.clone(),
        budget(),
    )
    .unwrap();
    for (ctx, scope, id, slug, title, tag) in [
        (&shared_ctx, &shared_s.history, &n_a, "lm-a", "LM A", 0x7Du8),
        (&shared_ctx, &shared_s.history, &n_b, "lm-b", "LM B", 0x7Eu8),
        (
            &foreign_ctx,
            &empty_foreign_s.history,
            &n_c,
            "lm-c",
            "LM C",
            0x7Fu8,
        ),
        (
            &foreign_ctx,
            &empty_foreign_s.history,
            &n_d,
            "lm-d",
            "LM D",
            0x80u8,
        ),
    ] {
        fixture
            .canonical
            .create_note(
                ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: scope.clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([tag; 16]),
                        hash: ContentDigest::from_bytes([tag; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: id.clone(),
                        parent: None,
                        class: DocClass::UserDoc,
                        slug: slug.into(),
                        carrier: format!("# {title}\n\nlink source\n"),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }
    let ext_key = CommandKey::from_bytes([0x81; 16]);
    let lm_args = json!({
        "links": [
            {"from": n_a, "to": n_b, "relation": "relates_to"},
            {"from": n_c, "to": n_d, "relation": "relates_to"},
        ]
    });
    let first_lm = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: ext_key.clone(),
            },
            "link_many",
            lm_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(first_lm.structured_content["results"][0]["ok"], json!(true));
    assert_eq!(first_lm.structured_content["results"][1]["ok"], json!(true));
    let only_foreign_auth = human
        .auth()
        .restrict_to_spaces(&BTreeSet::from([empty_foreign_s.history.space_id.clone()]));
    let retry_lm = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(only_foreign_auth, budget()),
                target: EgressTarget::ExternalMcp,
                request_key: ext_key,
            },
            "link_many",
            lm_args,
        )
        .await
        .unwrap();
    assert_eq!(
        retry_lm.structured_content["results"][0]["ok"],
        json!(false),
        "pg={pg}: revoked-Space item 0 must report per-item failure"
    );
    assert_eq!(
        retry_lm.structured_content["results"][1]["ok"],
        json!(true),
        "pg={pg}: sibling Space item 1 must succeed without post-call audit poisoning"
    );

    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_provider_confinement_abilities_and_replay_invariants() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_provider_confinement_abilities_and_replay_invariants(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_provider_confinement_abilities_and_replay_invariants() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_provider_confinement_abilities_and_replay_invariants(true).await;
}

async fn exercise_provider_confinement_abilities_and_replay_invariants(pg: bool) {
    use notarium_agents::mcp::{EgressTarget, McpInvocationContext};
    use notarium_canonical::CreateFolderSpec;
    use notarium_core::{
        auth::{ChatAudience, InAppProviderScope, ProviderSpaceGrant, SpaceKind},
        classes::DocClass,
        ids::*,
        model::{FolderRef, Lifecycle},
        ports::{
            AccountMutation, ChatEntryKind, ChatInputBody, ChatThreadKind, ContextScope,
            ControlPageRequest, CreateChat, CreateNote, CreateSpace, ForkChat, Mutation,
            NarrowProviderAuth, Preconditions, ProviderAttachmentTarget, PutContextSet,
            SetContextAttachment, SpaceContext,
        },
        receipt::CommandIdentity,
    };
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};

    let mut fixture = RuntimeFixture::open_named(pg, "provider_confine_ab_replay").await;
    let owner_id = fixture.human.auth().principal().clone();
    let base_human = fixture.human.clone();
    let personal_space = fixture
        .control
        .list_spaces(
            base_human.clone(),
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .expect("personal space");
    let shared_s = fixture
        .control
        .create_space(
            base_human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &base_human, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0x91; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared Primary Coexist".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let sec_s = fixture
        .control
        .create_space(
            base_human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &base_human, 2).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0x92; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared Secondary Mixed".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let personal_ctx = SpaceContext::new(
        human.auth().clone(),
        personal_space.history.clone(),
        budget(),
    )
    .unwrap();
    let shared_ctx =
        SpaceContext::new(human.auth().clone(), shared_s.history.clone(), budget()).unwrap();
    let sec_ctx = SpaceContext::new(human.auth().clone(), sec_s.history.clone(), budget()).unwrap();

    // Create 3 projects in shared_s (p1, p2, p3_hidden) and 2 projects + .abilities in sec_s.
    let s_epoch = fixture
        .canonical
        .read_space(&shared_s.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let p1 = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x93; 16]),
    };
    let p2 = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x94; 16]),
    };
    let p3_hidden = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x95; 16]),
    };
    for (folder_id, slug, name) in [
        (p1.folder_id.clone(), "alpha", "Alpha"),
        (p2.folder_id.clone(), "beta", "Beta"),
        (p3_hidden.folder_id.clone(), "gamma-hidden", "Gamma Hidden"),
    ] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: shared_s.history.clone(),
                active_epoch: s_epoch,
                folder_id,
                parent: None,
                slug: slug.into(),
                display_name: name.into(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let sec_epoch = fixture
        .canonical
        .read_space(&sec_s.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let sec_p1 = FolderRef {
        space_id: sec_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x96; 16]),
    };
    let sec_p2 = FolderRef {
        space_id: sec_s.history.space_id.clone(),
        folder_id: FolderId::from_bytes([0x97; 16]),
    };
    let sec_ab_dir = FolderId::from_bytes([0x98; 16]);
    for (folder_id, slug, name, is_project) in [
        (sec_p1.folder_id.clone(), "sec-p1", "Sec P1", true),
        (sec_p2.folder_id.clone(), "sec-p2", "Sec P2", true),
        (sec_ab_dir.clone(), ".abilities", ".abilities", false),
    ] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: sec_s.history.clone(),
                active_epoch: sec_epoch,
                folder_id,
                parent: None,
                slug: slug.into(),
                display_name: name.into(),
                is_project,
                project_slug: is_project.then(|| slug.into()),
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local =
        super::runtime_ability_cases::loopback_provider(&fixture, &human, &listener, 25, true)
            .await;
    // Approve Personal space-wide, shared_s Project(p1, {UserDoc, Skill}) ONLY (no Space-wide),
    // and sec_s Space-wide ({UserDoc, Skill}) (admitted secondary Shared Space).
    approve_disclosure(
        &fixture,
        &human,
        &local,
        10,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_space.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        20,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared_s.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        40,
        ProviderAttachmentTarget::Project(p1.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        50,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: sec_s.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        60,
        ProviderAttachmentTarget::Space(sec_s.history.space_id.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;

    // 1. Flat SpaceGrant narrowing for in-app providers:
    //    - DirectHuman is rejected by narrow_auth_for_provider (AccessDenied).
    //    - AgentRun narrow_auth_for_provider(primary=shared_s, primary_project=Some(p1)) yields
    //      flat project_root=Some(p1) with [UserDoc, Skill] (rejecting unconsented AgentMemory).
    //    - AgentRun narrow_auth_for_provider(primary=personal_space, primary_project=None) admits
    //      Space-wide sec_s and EXCLUDES project-only shared_s.
    assert!(matches!(
        local
            .provider
            .narrow_auth_for_provider(
                human.clone(),
                NarrowProviderAuth {
                    resource: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_space: shared_s.history.space_id.clone(),
                    primary_project: Some(p1.clone()),
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    let shared_run_acc = AccountContext::new(
        human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0x97; 16]),
                shared_s.history.space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap(),
        budget(),
    );
    let personal_run_acc = AccountContext::new(
        human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0x98; 16]),
                personal_space.history.space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap(),
        budget(),
    );
    let narrowed_primary_proj = local
        .provider
        .narrow_auth_for_provider(
            shared_run_acc,
            NarrowProviderAuth {
                resource: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: shared_s.history.space_id.clone(),
                primary_project: Some(p1.clone()),
            },
        )
        .await
        .unwrap();
    let shared_grant = narrowed_primary_proj
        .spaces()
        .get(&shared_s.history.space_id)
        .unwrap();
    assert_eq!(shared_grant.project_root.as_ref(), Some(&p1.folder_id));
    assert_eq!(
        shared_grant.read_classes,
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    );
    let narrowed_from_personal = local
        .provider
        .narrow_auth_for_provider(
            personal_run_acc,
            NarrowProviderAuth {
                resource: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: personal_space.history.space_id.clone(),
                primary_project: None,
            },
        )
        .await
        .unwrap();
    assert!(
        narrowed_from_personal
            .spaces()
            .contains_key(&sec_s.history.space_id),
        "pg={pg}: Space-wide secondary sec_s must be admitted"
    );
    assert!(
        !narrowed_from_personal
            .spaces()
            .contains_key(&shared_s.history.space_id),
        "pg={pg}: project-only secondary shared_s must be excluded from flat SpaceGrants"
    );
    let p1_user_note = NoteId::from_bytes([0x99; 16]);
    let p1_mem_note = NoteId::from_bytes([0x9A; 16]);
    for (nid, class, slug, body, tag) in [
        (
            &p1_user_note,
            DocClass::UserDoc,
            "p1-user",
            "# P1 User\n\nconsented user doc\n",
            0x99u8,
        ),
        (
            &p1_mem_note,
            DocClass::AgentMemory,
            "p1-mem",
            "---\nclass: agent-memory\n---\n# P1 Mem\n\nunconsented memory\n",
            0x9Au8,
        ),
    ] {
        fixture
            .canonical
            .create_note(
                shared_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: shared_s.history.clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([tag; 16]),
                        hash: ContentDigest::from_bytes([tag; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: nid.clone(),
                        parent: Some(p1.folder_id.clone()),
                        class,
                        slug: slug.into(),
                        carrier: body.into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }
    let proj_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x9B; 16]),
            shared_s.history.space_id.clone(),
            ChatAudience::Shared,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let p1_mem_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(proj_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(p1.clone()),
                },
                request_key: CommandKey::from_bytes([0xA1; 16]),
            },
            "get_note",
            json!({ "ref": p1_mem_note }),
        )
        .await;
    assert!(
        matches!(
            p1_mem_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: project-confined run must reject unconsented AgentMemory at Step 0, got {:?}",
        p1_mem_err.err()
    );
    let p1_user_ok = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(proj_run_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(p1.clone()),
                },
                request_key: CommandKey::from_bytes([0xA2; 16]),
            },
            "get_note",
            json!({ "ref": p1_user_note }),
        )
        .await
        .unwrap();
    assert_eq!(
        p1_user_ok.structured_content["noteId"],
        json!(p1_user_note.as_str())
    );

    // 2. Flat project-confined ProviderSpaceGrant across bootstrap_context,
    //    list_context_entries, list_context_sets, and catalog.projects.
    let pers_note = NoteId::from_bytes([0x9C; 16]);
    let p3_note = NoteId::from_bytes([0x9D; 16]);
    fixture
        .canonical
        .create_note(
            personal_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0x9C; 16]),
                    hash: ContentDigest::from_bytes([0x9C; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: pers_note.clone(),
                    parent: None,
                    class: DocClass::UserDoc,
                    slug: "pers-boot".into(),
                    carrier: "# Personal Boot\n\npersonal body\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    fixture
        .canonical
        .create_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0x9D; 16]),
                    hash: ContentDigest::from_bytes([0x9D; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: p3_note.clone(),
                    parent: Some(p3_hidden.folder_id.clone()),
                    class: DocClass::UserDoc,
                    slug: "p3-boot".into(),
                    carrier: "# P3 Boot\n\nhidden project body\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let hidden_set_id = ContextSetId::from_bytes([0x9E; 16]);
    let hidden_set = fixture
        .control
        .put_context_set(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 70).await,
                input: PutContextSet {
                    id: hidden_set_id.clone(),
                    home: shared_s.history.space_id.clone(),
                    name: "Hidden P3 Bundle".into(),
                    notes: vec![
                        NoteRef {
                            space_id: personal_space.history.space_id.clone(),
                            note_id: pers_note.clone(),
                        },
                        NoteRef {
                            space_id: shared_s.history.space_id.clone(),
                            note_id: p3_note.clone(),
                        },
                    ],
                    expected: None,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let pers_scope_rev = fixture
        .control
        .context_scope(human.clone(), ContextScope::Personal)
        .await
        .unwrap()
        .revision;
    let attach_pers_id = super::runtime_ability_cases::identity(&fixture, &human, 75).await;
    fixture
        .control
        .set_context_attachment(
            human.clone(),
            AccountMutation {
                identity: attach_pers_id,
                input: SetContextAttachment {
                    scope: ContextScope::Personal,
                    expected: pers_scope_rev,
                    set: hidden_set.id.clone(),
                    set_revision: hidden_set.revision,
                    attached: true,
                },
            },
        )
        .await
        .unwrap();
    let proj_confined_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x9F; 16]),
            shared_s.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            InAppProviderScope {
                provider: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: shared_s.history.space_id.clone(),
                primary_project: Some(p1.clone()),
                primary_classes: [DocClass::UserDoc, DocClass::Skill].into(),
            },
            BTreeMap::from([
                (
                    personal_space.history.space_id.clone(),
                    ProviderSpaceGrant {
                        read_classes: [DocClass::UserDoc, DocClass::Skill].into(),
                        project_root: None,
                    },
                ),
                (
                    shared_s.history.space_id.clone(),
                    ProviderSpaceGrant {
                        read_classes: [DocClass::UserDoc, DocClass::Skill].into(),
                        project_root: Some(p1.folder_id.clone()),
                    },
                ),
            ]),
        )
        .unwrap();
    let proj_confined_acc = AccountContext::new(proj_confined_auth.clone(), budget());
    let sets_page = fixture
        .control
        .list_context_sets(
            proj_confined_acc.clone(),
            shared_s.history.space_id.clone(),
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        sets_page.items.is_empty(),
        "pg={pg}: project-confined grant p1 must hide bundle unattached to p1"
    );
    let entries_page = fixture
        .control
        .list_context_entries(
            proj_confined_acc.clone(),
            ContextScope::Personal,
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        entries_page.items.is_empty(),
        "pg={pg}: list_context_entries(Personal) must hide bundle containing unconsented p3 note: {:?}",
        entries_page.items
    );
    let ep_boot = match fixture
        .control
        .start_or_resume_episode(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 80).await,
                input: notarium_core::ports::StartEpisode {
                    selector: notarium_core::ports::EpisodeSelector::New {
                        requested: EpisodeId::from_bytes([0xA3; 16]),
                        name: Some("proj-confined-boot".into()),
                    },
                    project_hint: Some(p1.clone()),
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap()
        .value
    {
        notarium_core::ports::EpisodeStartResult::New(ep) => ep,
        other => panic!("expected New episode, got {other:?}"),
    };
    let boot_acc = AccountContext::new(
        proj_confined_auth
            .clone()
            .with_chat_episode(ep_boot.id.clone()),
        budget(),
    );
    let boot = fixture
        .control
        .bootstrap_context(
            boot_acc,
            ep_boot.id.clone(),
            None,
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        boot.selection.pinned.is_empty() && boot.selection.unavailable == 0,
        "pg={pg}: bootstrap_context must not expand or count hidden bundle: {:?}",
        boot.selection
    );
    let proj_shared_ctx =
        SpaceContext::new(proj_confined_auth, shared_s.history.clone(), budget()).unwrap();
    let visible_projects = fixture
        .canonical
        .projects(
            proj_shared_ctx,
            ProjectVisibility::ActiveOnly,
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(visible_projects.items.len(), 1);
    assert_eq!(visible_projects.items[0].folder.folder_id, p1.folder_id);

    // 3. Space-wide secondary Space `sec_s` Skill consent exposes Space-level `.abilities/`
    //    Skill when explicitly targeted, shadowing built-in System ability and recording
    //    `sec_s` in `egress.skill_spaces`. By contrast, a project-confined provider
    //    in `shared_s` (`p1` only) MUST NOT see `shared_s`'s Space-root `.abilities/`.
    let shadow_skill_id = NoteId::from_bytes([0xA4; 16]);
    let sec_user_id = NoteId::from_bytes([0xA5; 16]);
    let sec_p2_user_id = NoteId::from_bytes([0xA5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let shared_ab_dir = FolderId::from_bytes([0xA4, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let shared_space_skill_id =
        NoteId::from_bytes([0xA4, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared_s.history.clone(),
            active_epoch: s_epoch,
            folder_id: shared_ab_dir.clone(),
            parent: None,
            slug: ".abilities".into(),
            display_name: ".abilities".into(),
            is_project: false,
            project_slug: None,
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xA4, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                    hash: ContentDigest::from_bytes([0xA4; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: shared_space_skill_id.clone(),
                    parent: Some(shared_ab_dir),
                    class: DocClass::Skill,
                    slug: "shared-root-only-skill".into(),
                    carrier: "---\nclass: skill\nkind: skill\nname: shared-root-only-skill\ndescription: Space root skill\n---\nSpace root only body\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    fixture
        .canonical
        .create_note(
            sec_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: sec_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xA4; 16]),
                    hash: ContentDigest::from_bytes([0xA4; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: shadow_skill_id.clone(),
                    parent: Some(sec_ab_dir.clone()),
                    class: DocClass::Skill,
                    slug: "research-evidence".into(),
                    carrier: "---\nclass: skill\nkind: skill\nname: research-evidence\ndescription: Space override skill\n---\nSecondary space override body\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    fixture
        .canonical
        .create_note(
            sec_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: sec_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xA5; 16]),
                    hash: ContentDigest::from_bytes([0xA5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: sec_user_id.clone(),
                    parent: Some(sec_p1.folder_id.clone()),
                    class: DocClass::UserDoc,
                    slug: "sec-doc".into(),
                    carrier: "# Sec Doc\n\nforeign project user doc\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    fixture
        .canonical
        .create_note(
            sec_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: sec_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xA5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: sec_p2_user_id,
                    parent: Some(sec_p2.folder_id.clone()),
                    class: DocClass::UserDoc,
                    slug: "sec-p2-doc".into(),
                    carrier: "# Sec P2 Doc\n\nsibling project user doc\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    // Positive baseline: Space-root `.abilities/` skill is resolvable for direct Space access.
    let space_skill_ok = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xA6, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                ]),
            },
            "get_ability",
            json!({ "ref": "shared-root-only-skill", "space": shared_s.slug }),
        )
        .await
        .expect("direct Space-wide caller must resolve shared-root-only-skill");
    assert_eq!(
        space_skill_ok.structured_content["name"],
        json!("shared-root-only-skill")
    );
    // Negative check: project-confined run in shared_s / p1 MUST NOT see shared-root-only-skill.
    let proj_only_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xA6, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            shared_s.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let proj_only_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(proj_only_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(p1.clone()),
                },
                request_key: CommandKey::from_bytes([
                    0xA6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_ability",
            json!({ "ref": "shared-root-only-skill" }),
        )
        .await;
    assert!(
        matches!(
            proj_only_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: project-confined provider must NOT access Space-root .abilities/ skill, got {:?}",
        proj_only_err.err()
    );
    let _ = shared_space_skill_id;

    let sec_handle = format!("{}/sec-p1", sec_s.slug);
    let pers_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xA6; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let ab_list = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(pers_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xA7; 16]),
            },
            "list_abilities",
            json!({ "view": "runtime", "project": sec_handle }),
        )
        .await
        .unwrap();
    let shadow_entry = ab_list.structured_content["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "research-evidence")
        .expect("pg: Space-level .abilities/ Skill must appear under Space-wide secondary consent");
    assert_eq!(
        shadow_entry["scope"]["kind"],
        json!("space"),
        "pg={pg}: Space-level ability must shadow built-in System ability"
    );
    let ab_body = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(pers_run_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xA8; 16]),
            },
            "use_skill",
            json!({ "skill": "research-evidence", "project": sec_handle }),
        )
        .await
        .unwrap();
    assert!(
        ab_body.structured_content["instructions"]
            .as_str()
            .unwrap()
            .contains("Secondary space override body"),
        "pg={pg}: use_skill must deliver Space-wide secondary override body"
    );
    assert!(
        ab_body
            .egress
            .skill_spaces
            .contains(&sec_s.history.space_id),
        "pg={pg}: explicit foreign ability read must witness sec_s in egress.skill_spaces: {:?}",
        ab_body.egress
    );

    // 4. Bare NoteId and unscoped `list_abilities` under `InAppProvider`
    //    stay strictly local (zero foreign taint/witness); `list_abilities(scope: system)`
    //    stays untainted; explicit foreign `get_ability(system:..., project: sec_handle)`
    //    commits taint and witnesses `sec_s` in `egress.skill_spaces` + folder witness.
    for (tag, probe_id) in [(0xA9u8, &shadow_skill_id), (0xAAu8, &sec_user_id)] {
        let probe_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([tag; 16]),
                personal_space.history.space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let err = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(probe_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([tag; 16]),
                },
                "get_ability",
                json!({ "ref": probe_id, "space": personal_space.slug }),
            )
            .await;
        assert!(matches!(
            err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        assert!(
            !probe_auth.taint().is_tainted(),
            "pg={pg}: home-scoped bare NoteId probe must stay untainted regardless of foreign class"
        );
    }
    let sys_only_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xAB; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let _sys_list = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(sys_only_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xAB; 16]),
            },
            "list_abilities",
            json!({ "view": "runtime", "scope": "system" }),
        )
        .await
        .unwrap();
    assert!(
        !sys_only_auth.taint().is_tainted(),
        "pg={pg}: runtime scope=system list_abilities must not scan foreign Spaces or leak shadowing"
    );
    let unscoped_miss_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xAC; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let unscoped_miss = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(unscoped_miss_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xAC; 16]),
            },
            "list_abilities",
            json!({ "view": "runtime", "q": "definitely-no-ability-matches-999" }),
        )
        .await
        .unwrap();
    assert!(
        !unscoped_miss_auth.taint().is_tainted(),
        "pg={pg}: unscoped InAppProvider list_abilities must stay local without foreign taint"
    );
    assert!(
        !unscoped_miss
            .egress
            .skill_spaces
            .contains(&sec_s.history.space_id),
        "pg={pg}: unscoped InAppProvider list_abilities must not scan foreign Spaces: {:?}",
        unscoped_miss.egress
    );
    let explicit_sys_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xAD; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let explicit_sys = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(explicit_sys_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xAD; 16]),
            },
            "get_ability",
            json!({ "ref": "system:research", "project": sec_handle }),
        )
        .await
        .unwrap();
    assert!(explicit_sys_auth.taint().is_tainted());
    assert!(
        explicit_sys
            .egress
            .skill_spaces
            .contains(&sec_s.history.space_id)
            && !explicit_sys.egress.folders.is_empty(),
        "pg={pg}: get_ability(system:..., foreign project) must witness foreign Space and folder: {:?}",
        explicit_sys.egress
    );

    // 6. Muted-role replay on `use_role` and `start_session` MUST enforce personal mute
    //    (`use_role` -> ResourceNotFound; `start_session` omits activeRole alongside RoleUnavailable).
    let role_ep_id = EpisodeId::from_bytes([0xAF; 16]);
    let start_key = CommandKey::from_bytes([0xB0; 16]);
    let start_args = json!({
        "session": { "name": "mute-replay-session" },
        "role": "system:research",
    });
    let started = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: start_key.clone(),
            },
            "start_session",
            start_args.clone(),
        )
        .await
        .unwrap();
    let started_ep_id = started.structured_content["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        started.structured_content["activeRole"]["name"],
        json!("research")
    );
    let use_role_key = CommandKey::from_bytes([0xB1; 16]);
    let use_role_args = json!({ "role": "system:research", "session": started_ep_id });
    let _bound = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: use_role_key.clone(),
            },
            "use_role",
            use_role_args.clone(),
        )
        .await
        .unwrap();
    fixture
        .control
        .set_ability_mute(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 85).await,
                input: SetAbilityMute {
                    ability: AbilityIdentity::System {
                        name: "research".into(),
                    },
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let replayed_use = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: use_role_key,
            },
            "use_role",
            use_role_args,
        )
        .await;
    assert!(
        matches!(
            replayed_use,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: replaying use_role after muting bound role must fail ResourceNotFound, got {:?}",
        replayed_use.err()
    );
    let replayed_start = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: start_key,
            },
            "start_session",
            start_args,
        )
        .await
        .unwrap();
    assert!(
        replayed_start
            .structured_content
            .get("activeRole")
            .is_none(),
        "pg={pg}: start_session replay must omit activeRole when bound role is muted: {:?}",
        replayed_start.structured_content
    );
    let _ = role_ep_id;

    // 6a. `list_notes(limit: 1)` under `InAppProvider` must witness the overflowing 2nd note
    //     before emitting `nextCursor`.
    let sec_note_2_id = NoteId::from_bytes([0xB2; 16]);
    fixture
        .canonical
        .create_note(
            SpaceContext::new(human.auth().clone(), sec_s.history.clone(), budget()).unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: sec_s.history.clone(),
                    actor: human.auth().principal().clone(),
                    key: CommandKey::from_bytes([0xB2; 16]),
                    hash: ContentDigest::from_bytes([0xB2; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: sec_note_2_id.clone(),
                    class: DocClass::UserDoc,
                    parent: Some(sec_p1.folder_id.clone()),
                    slug: "sec-p1-doc-2".into(),
                    carrier: "# Sec P1 Doc 2\n\nsecond note in sec-p1\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    fixture
        .projections
        .install(super::engine::ProjectionFixture {
            view_owner: NoteRef {
                space_id: sec_s.history.space_id.clone(),
                note_id: sec_user_id.clone(),
            },
            notes: vec![sec_user_id.clone(), sec_note_2_id.clone()],
        });
    let list_ovf_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xB2; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let list_ovf = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(list_ovf_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xB2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_notes",
            json!({ "project": sec_handle, "limit": 1 }),
        )
        .await
        .unwrap();
    assert!(
        list_ovf.structured_content["nextCursor"].is_string(),
        "pg={pg}: list_notes(limit: 1) with 2 visible notes must emit nextCursor: {:?}",
        list_ovf.structured_content
    );
    let returned_ln_id = list_ovf.structured_content["items"][0]["noteId"]
        .as_str()
        .unwrap();
    assert!(
        list_ovf.egress.notes.len() >= 2
            && list_ovf
                .egress
                .notes
                .iter()
                .any(|w| w.reference.note_id.as_str() != returned_ln_id),
        "pg={pg}: list_notes emitting nextCursor under InAppProvider must witness overflowing note, got {:?}",
        list_ovf.egress.notes
    );
    let _ = sec_note_2_id;

    // 6b. Missing foreign project slug under `InAppProvider` commits taint BEFORE probing
    //     `catalog.project_by_slug`, both for `list_notes` and `list_abilities`.
    let missing_proj_handle = format!("{}/no-such-project-slug", sec_s.slug);
    for (tag, tool, payload) in [
        (
            0xB3u8,
            "list_notes",
            json!({ "project": missing_proj_handle }),
        ),
        (
            0xB4u8,
            "list_abilities",
            json!({ "view": "runtime", "project": missing_proj_handle }),
        ),
    ] {
        let miss_auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([tag; 16]),
                personal_space.history.space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let miss_res = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(miss_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([tag; 16]),
                },
                tool,
                payload,
            )
            .await;
        assert!(
            matches!(
                miss_res,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: {tool}(missing foreign project) must return ResourceNotFound, got {:?}",
            miss_res.err()
        );
        assert!(
            miss_auth.taint().is_tainted(),
            "pg={pg}: {tool}(missing consented foreign project) must commit taint before probing project_by_slug"
        );
    }

    // 6c. `list_abilities(view: "runtime", scope: "system", project: sec_handle)` under
    //     `InAppProvider` omits shadowed `research-evidence` and witnesses the shadowing note.
    let shadow_witness_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xB5; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let shadow_sys_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(shadow_witness_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xB5; 16]),
            },
            "list_abilities",
            json!({ "view": "runtime", "scope": "system", "project": sec_handle }),
        )
        .await
        .unwrap();
    assert!(
        shadow_sys_res.structured_content["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["name"] != "research-evidence"),
        "pg={pg}: shadowed System ability must be omitted from runtime scope=system listing"
    );
    assert!(
        shadow_sys_res
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == shadow_skill_id),
        "pg={pg}: shadowing note must be witnessed in egress.notes when hiding a System ability, got {:?}",
        shadow_sys_res.egress.notes
    );

    // 6d. Replaying `start_session` after the foreign Space of its pinned role is removed from
    //     the caller's grants degrades `activeRole` to absent instead of failing external audit.
    let foreign_role_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xB6; 16]),
            },
            "create_ability",
            json!({
                "kind": "role",
                "name": "degrade-replay-foreign-role",
                "scope": { "kind": "space", "space": sec_s.slug },
                "instructions": "Foreign role instructions",
            }),
        )
        .await
        .unwrap();
    let foreign_role_ref = foreign_role_created.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let degrade_start_key = CommandKey::from_bytes([0xB7; 16]);
    let degrade_start_args = json!({
        "session": { "name": "degrade-foreign-role-session" },
        "role": foreign_role_ref,
    });
    let degrade_started = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: degrade_start_key.clone(),
            },
            "start_session",
            degrade_start_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        degrade_started.structured_content["activeRole"]["name"],
        json!("degrade-replay-foreign-role")
    );
    let mut allowed_without_sec: BTreeSet<SpaceId> =
        human.auth().spaces().keys().cloned().collect();
    allowed_without_sec.remove(&sec_s.history.space_id);
    let narrowed_human = AccountContext::new(
        human.auth().restrict_to_spaces(&allowed_without_sec),
        budget(),
    );
    let degraded_replay = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: narrowed_human,
                target: EgressTarget::ExternalMcp,
                request_key: degrade_start_key,
            },
            "start_session",
            degrade_start_args,
        )
        .await
        .expect("pg: start_session replay after foreign Space removal must degrade cleanly instead of failing external revalidation");
    assert!(
        degraded_replay
            .structured_content
            .get("activeRole")
            .is_none(),
        "pg={pg}: degraded start_session replay must omit inaccessible foreign activeRole: {:?}",
        degraded_replay.structured_content
    );

    // 7. Replaying `set_context_attachment` on a Space after Space membership is revoked
    //    MUST fail ResourceNotFound rather than returning stale `Ok(replay)`.
    let bob_id = fixture
        .control
        .create_account(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 88).await,
                input: NewAccount {
                    username: "bob_ctx_replay".into(),
                    email: None,
                    display_name: "Bob Ctx Replay".into(),
                },
            },
        )
        .await
        .unwrap()
        .value
        .id;
    let mem_add = fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([0xB8; 16]),
                member: bob_id.clone(),
                role: Some(notarium_core::auth::SpaceRole::Owner),
                expected: ControlRevision::new(1).unwrap(),
            },
        )
        .await
        .unwrap();
    let bob_sess_tok =
        notarium_control::auth::token::mint(notarium_control::auth::token::TokenKind::Session)
            .unwrap();
    fixture
        .storage
        .observer
        .seed_session(
            &bob_id,
            &AuthSessionId::from_bytes([0xB9; 16]),
            &bob_sess_tok,
            fixture
                .storage
                .clock
                .0
                .load(std::sync::atomic::Ordering::SeqCst),
        )
        .await;
    let bob_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Session,
            bob_sess_tok.secret.expose(),
        ))
        .await
        .unwrap();
    let bob_ctx = AccountContext::new(bob_auth, budget());
    let shared_scope_rev = fixture
        .control
        .context_scope(
            bob_ctx.clone(),
            ContextScope::Space(shared_s.history.space_id.clone()),
        )
        .await
        .unwrap()
        .revision;
    let space_attach_key = super::runtime_ability_cases::identity(&fixture, &bob_ctx, 90).await;
    let space_attach_input = SetContextAttachment {
        scope: ContextScope::Space(shared_s.history.space_id.clone()),
        expected: shared_scope_rev,
        set: hidden_set.id.clone(),
        set_revision: hidden_set.revision,
        attached: true,
    };
    fixture
        .control
        .set_context_attachment(
            bob_ctx.clone(),
            AccountMutation {
                identity: space_attach_key.clone(),
                input: space_attach_input.clone(),
            },
        )
        .await
        .unwrap();
    fixture
        .control
        .change_membership(
            shared_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([0xBA; 16]),
                member: bob_id,
                role: None,
                expected: ControlRevision::new(mem_add.revision.get() + 1).unwrap(),
            },
        )
        .await
        .unwrap();
    let replay_revoked = fixture
        .control
        .set_context_attachment(
            bob_ctx,
            AccountMutation {
                identity: space_attach_key,
                input: space_attach_input,
            },
        )
        .await;
    assert!(
        matches!(
            replay_revoked,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: replaying set_context_attachment after Space membership revocation must fail ResourceNotFound, got {replay_revoked:?}"
    );

    // 8. Fresh `fork_chat` creating a tainted leaf MUST taint the caller on the first commit.
    let fork_src_thread = ChatThreadId::from_bytes([0xB2; 16]);
    fixture
        .canonical
        .create_chat(
            personal_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xB2; 16]),
                    hash: ContentDigest::from_bytes([0xB2; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: fork_src_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Fork Source".into(),
                },
            },
        )
        .await
        .unwrap();
    let tainted_append_auth = fixture
        .control
        .trusted_none(
            PerimeterAttestation::attest_checked()
                .with_human_management()
                .with_ability_write(),
            budget(),
        )
        .await
        .unwrap();
    fixture
        .canonical
        .append_chat(
            SpaceContext::new(
                tainted_append_auth,
                personal_space.history.clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xB3; 16]),
                    hash: ContentDigest::from_bytes([0xB3; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::AppendChat {
                    thread: fork_src_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("tainted prompt".into()),
                    tool_calls: vec![],
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: vec![],
                    tainted: true,
                },
            },
        )
        .await
        .unwrap();
    let fresh_fork_auth = fixture
        .control
        .trusted_none(
            PerimeterAttestation::attest_checked()
                .with_human_management()
                .with_ability_write(),
            budget(),
        )
        .await
        .unwrap();
    assert!(!fresh_fork_auth.taint().is_tainted());
    let forked = fixture
        .canonical
        .fork_chat(
            SpaceContext::new(
                fresh_fork_auth.clone(),
                personal_space.history.clone(),
                budget(),
            )
            .unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xB4; 16]),
                    hash: ContentDigest::from_bytes([0xB4; 32]),
                },
                preconditions: Preconditions::default(),
                input: ForkChat {
                    thread: fork_src_thread.clone(),
                    parent: ThreadEntrySeq::new(1).unwrap(),
                },
            },
        )
        .await
        .unwrap();
    assert!(forked.value.tainted);
    assert!(
        fresh_fork_auth.taint().is_tainted(),
        "pg={pg}: fresh fork_chat from a tainted leaf must mark caller BranchTaint immediately"
    );

    // 9. `MoveNote` proposal preflight against a project-confined primary note with a
    //    `toFolder` outside the confined project MUST fail ResourceNotFound (positive control
    //    inside `p1` returns a staged proposal), and foreign `MoveNote` against a consented
    //    foreign note in Space-wide `sec_s` MUST commit BranchTaint even when destination fails.
    let move_probe_thread = ChatThreadId::from_bytes([0xBB; 16]);
    fixture
        .canonical
        .create_chat(
            personal_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xBB; 16]),
                    hash: ContentDigest::from_bytes([0xBB; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: move_probe_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Move Probe".into(),
                },
            },
        )
        .await
        .unwrap();
    let move_probe_run = AgentRunId::from_bytes([0xB6; 16]);
    let move_probe_auth = human
        .auth()
        .for_agent_run(
            move_probe_run.clone(),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let move_probe_ctx = SpaceContext::new(
        move_probe_auth.clone(),
        personal_space.history.clone(),
        budget(),
    )
    .unwrap();
    fixture
        .canonical
        .claim_active_run(
            move_probe_ctx,
            notarium_core::ports::ClaimChatRun {
                thread: move_probe_thread.clone(),
                run: move_probe_run,
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    assert!(!move_probe_auth.taint().is_tainted());
    fixture
        .canonical
        .set_folder_write_lock(sec_ctx.clone(), sec_p2.folder_id.clone(), true)
        .await
        .unwrap();
    let move_err = local
        .registry
        .call_personal_tool(
            McpInvocationContext {
                account: AccountContext::new(move_probe_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xB6; 16]),
            },
            PersonalToolInvocation {
                source: personal_space.history.clone(),
                thread: move_probe_thread.clone(),
                leaf: ThreadEntrySeq::ZERO,
                owner: human.clone(),
            },
            "move_note",
            json!({ "ref": sec_user_id, "toFolder": "sec-p2/sub" }),
        )
        .await;
    fixture
        .canonical
        .set_folder_write_lock(sec_ctx.clone(), sec_p2.folder_id.clone(), false)
        .await
        .unwrap();
    assert!(
        matches!(move_err, Err(PortError::Domain(DomainError::SpaceReadOnly))),
        "pg={pg}: move_note into write-locked foreign destination must fail SpaceReadOnly, got {:?}",
        move_err.err()
    );
    assert!(
        move_probe_auth.taint().is_tainted(),
        "pg={pg}: move_note destination error after foreign source admission must commit BranchTaint"
    );
    let move_ok = local
        .registry
        .call_personal_tool(
            McpInvocationContext {
                account: AccountContext::new(move_probe_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xBC; 16]),
            },
            PersonalToolInvocation {
                source: personal_space.history.clone(),
                thread: move_probe_thread,
                leaf: ThreadEntrySeq::ZERO,
                owner: human.clone(),
            },
            "move_note",
            json!({ "ref": sec_user_id, "toFolder": "sec-p1/sub" }),
        )
        .await
        .unwrap();
    assert!(
        move_ok.proposal().is_some(),
        "pg={pg}: positive control move_note inside sec-p1 must return a staged proposal"
    );

    let _ = Lifecycle::Active;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_provider_egress_visibility_and_replay_hardening() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_provider_egress_visibility_and_replay_hardening(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_provider_egress_visibility_and_replay_hardening() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_provider_egress_visibility_and_replay_hardening(true).await;
}

async fn exercise_provider_egress_visibility_and_replay_hardening(pg: bool) {
    use notarium_core::{
        auth::{InAppProviderScope, ProviderSpaceGrant, SpaceLifecycle, SpaceRole},
        model::{FolderRef, Lifecycle},
        ports::{
            AbilityRef, BearerScope, ChangeRead, ChangeReadResult, ChatContentRead,
            ControlPageRequest, CreatePat, EmbeddingProviderPort, EnsureFolderPath,
            MembershipChange, NoteEgressWitness, ProviderEgressRequest,
        },
        ports::{
            ClaimSchedule, ContextScope, PutContextSet, ScheduleClaim, ServiceAuthority,
            ServicePurpose, SetContextAttachment,
        },
        receipt::ChangeCursor,
    };
    use std::collections::BTreeMap;

    let fixture = RuntimeFixture::open_named(pg, "provider_egress_replay_hardening").await;
    let owner_id = fixture.human.auth().principal().clone();
    let human_init = AccountContext::new(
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
    );
    let shared_s = fixture
        .control
        .create_space(
            human_init.clone(),
            AccountMutation {
                identity: identity(&fixture, &human_init, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xC1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Hardening Shared".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let sec_s = fixture
        .control
        .create_space(
            human_init.clone(),
            AccountMutation {
                identity: identity(&fixture, &human_init, 2).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xC2; 16]),
                    kind: SpaceKind::Shared,
                    name: "Hardening Secondary".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let personal_space = fixture
        .canonical
        .space(
            budget(),
            fixture.personal_scope().await.scope().space_id.clone(),
        )
        .await
        .unwrap();
    let shared_ctx =
        SpaceContext::new(human.auth().clone(), shared_s.history.clone(), budget()).unwrap();
    let sec_ctx = SpaceContext::new(human.auth().clone(), sec_s.history.clone(), budget()).unwrap();

    // Create projects p1, p2, p3 in shared_s and sp1 in sec_s.
    let shared_epoch = fixture
        .canonical
        .read_space(&shared_s.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let p1_id = FolderId::from_bytes([0xD1; 16]);
    let p2_id = FolderId::from_bytes([0xD2; 16]);
    let p3_id = FolderId::from_bytes([0xD3; 16]);
    for (fid, slug) in [(&p1_id, "p1"), (&p2_id, "p2"), (&p3_id, "p3")] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: shared_s.history.clone(),
                active_epoch: shared_epoch,
                folder_id: fid.clone(),
                parent: None,
                slug: slug.into(),
                display_name: slug.to_uppercase(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let p1 = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: p1_id.clone(),
    };
    let p2 = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: p2_id.clone(),
    };
    let p3 = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: p3_id.clone(),
    };

    let sec_epoch = fixture
        .canonical
        .read_space(&sec_s.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    let sp1_id = FolderId::from_bytes([0xD4; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: sec_s.history.clone(),
            active_epoch: sec_epoch,
            folder_id: sp1_id.clone(),
            parent: None,
            slug: "sp1".into(),
            display_name: "SP1".into(),
            is_project: true,
            project_slug: Some("sp1".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let sp1 = FolderRef {
        space_id: sec_s.history.space_id.clone(),
        folder_id: sp1_id.clone(),
    };

    // Provision local provider and attach:
    // - personal_space: UserDoc ONLY (no Skill — verifies SystemAbility hiding)
    // - shared_s: p1 (UserDoc, Skill), p2 (UserDoc, AgentMemory) — p3 unattached
    // - sec_s: Space-wide (UserDoc, Skill) — admitted secondary Shared Space
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut local = loopback_provider(&fixture, &human, &listener, 0x30, true).await;
    let emb_model = ModelProfileId::from_bytes([0xE9; 16]);
    local
        .provider
        .put_model(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0x35).await,
                input: PutProviderModel {
                    resource: local.resource.id.clone(),
                    expected: local.resource.revision,
                    default: false,
                    model: ProviderModelSpec {
                        id: emb_model.clone(),
                        wire_name: "embed-test".into(),
                        kind: ProviderModelKind::Embedding { dimension: 64 },
                        accounting: TokenAccountingProfile::ConservativeModelCapV1,
                        max_input_tokens: 1024,
                        max_output_tokens: 0,
                        tools: false,
                    },
                },
            },
        )
        .await
        .unwrap();
    local.resource = local
        .provider
        .list_resources(human.clone(), ControlPageRequest::new(50, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|item| item.id == local.resource.id)
        .unwrap();
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x40,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_space.history.space_id.clone(),
        },
        [DocClass::UserDoc].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x48,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared_s.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x50,
        ProviderAttachmentTarget::Project(p1.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x60,
        ProviderAttachmentTarget::Project(p2.clone()),
        [DocClass::UserDoc, DocClass::AgentMemory].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x68,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: sec_s.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x70,
        ProviderAttachmentTarget::Space(sec_s.history.space_id.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;

    // Seed Space-level `.abilities/` skill in `shared_s` and project abilities in `p2`.
    let shared_ab_folder = fixture
        .canonical
        .ensure_folder_path(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xD5; 16]),
                    hash: ContentDigest::from_bytes([0xD5; 32]),
                },
                preconditions: Preconditions::default(),
                input: EnsureFolderPath {
                    base: None,
                    path: ".abilities".into(),
                },
            },
        )
        .await
        .unwrap();
    let space_skill_id = NoteId::from_bytes([0xD6; 16]);
    fixture
        .canonical
        .create_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xD6; 16]),
                    hash: ContentDigest::from_bytes([0xD6; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: space_skill_id.clone(),
                    parent: Some(shared_ab_folder.folder.folder_id.clone()),
                    class: DocClass::Skill,
                    slug: "shared-space-skill".into(),
                    carrier: "---\nclass: skill\nkind: skill\nname: shared-space-skill\n---\n# Shared Skill\n\nSpace skill body\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    // Create subfolder inside p1, p2, p3 plus notes to test read_changes, recent_activity, and get_my_projects.
    let mut sub_notes = Vec::new();
    for (idx, (proj_id, slug)) in [(&p1_id, "p1"), (&p2_id, "p2"), (&p3_id, "p3")]
        .into_iter()
        .enumerate()
    {
        let sub = fixture
            .canonical
            .ensure_folder_path(
                shared_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: shared_s.history.clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xD7, idx as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xD7; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: EnsureFolderPath {
                        base: Some(proj_id.clone()),
                        path: "sub".into(),
                    },
                },
            )
            .await
            .unwrap();
        let nid = NoteId::from_bytes([0xD8, idx as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_note(
                shared_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: shared_s.history.clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xD8, idx as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xD8; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: nid.clone(),
                        parent: Some(sub.folder.folder_id.clone()),
                        class: DocClass::UserDoc,
                        slug: format!("{slug}-sub-note"),
                        carrier: format!("# {slug} Sub Note\n\nBody for {slug}\n"),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        sub_notes.push((sub.folder.folder_id, nid));
    }

    // Create a project-scoped ability in p2 (to test ExternalMcp get_ability project filter).
    let p2_ab_folder = fixture
        .canonical
        .ensure_folder_path(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xD9; 16]),
                    hash: ContentDigest::from_bytes([0xD9; 32]),
                },
                preconditions: Preconditions::default(),
                input: EnsureFolderPath {
                    base: Some(p2_id.clone()),
                    path: ".abilities".into(),
                },
            },
        )
        .await
        .unwrap();
    let p2_skill_id = NoteId::from_bytes([0xDA; 16]);
    fixture
        .canonical
        .create_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xDA; 16]),
                    hash: ContentDigest::from_bytes([0xDA; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: p2_skill_id.clone(),
                    parent: Some(p2_ab_folder.folder.folder_id.clone()),
                    class: DocClass::Skill,
                    slug: "p2-only-skill".into(),
                    carrier: "---\nclass: skill\nkind: skill\nname: p2-only-skill\n---\n# P2 Skill\n\nOnly inside p2\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    // Create an Instance-scoped ability to test bare NoteId resolution under explicit project.
    let inst_space_id = human.auth().instance_space().unwrap().clone();
    let inst_space = fixture
        .canonical
        .space(budget(), inst_space_id.clone())
        .await
        .unwrap();
    let inst_ctx =
        SpaceContext::new(human.auth().clone(), inst_space.history.clone(), budget()).unwrap();
    let inst_ab_folder = fixture
        .canonical
        .ensure_folder_path(
            inst_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: inst_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xDB; 16]),
                    hash: ContentDigest::from_bytes([0xDB; 32]),
                },
                preconditions: Preconditions::default(),
                input: EnsureFolderPath {
                    base: None,
                    path: ".abilities".into(),
                },
            },
        )
        .await
        .unwrap();
    let inst_skill_id = NoteId::from_bytes([0xDC; 16]);
    fixture
        .canonical
        .create_note(
            inst_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: inst_space.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xDC; 16]),
                    hash: ContentDigest::from_bytes([0xDC; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: inst_skill_id.clone(),
                    parent: Some(inst_ab_folder.folder.folder_id),
                    class: DocClass::Skill,
                    slug: "inst-bare-skill".into(),
                    carrier: "---\nclass: skill\nkind: skill\nname: inst-bare-skill\n---\n# Inst Skill\n\nInstance body\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    // 1. ExternalMcp `get_ability` with explicit `note:<space>:<id>` MUST enforce `project` filter,
    //    and bare `NoteId` of an Instance ability MUST resolve inside any explicit `project`.
    let p2_explicit_ref = format!("note:{}:{}", shared_s.history.space_id, p2_skill_id);
    let wrong_proj = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xDD, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_ability",
            json!({ "ref": p2_explicit_ref, "project": format!("{}/p1", shared_s.slug) }),
        )
        .await;
    assert!(
        matches!(
            wrong_proj,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: ExternalMcp get_ability(note:<space>:<p2>, project: p1) must fail ResourceNotFound, got {:?}",
        wrong_proj.err()
    );
    let right_proj = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xDD, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_ability",
            json!({ "ref": p2_explicit_ref, "project": format!("{}/p2", shared_s.slug) }),
        )
        .await
        .expect("pg: matching project for explicit note ref must succeed");
    assert_eq!(
        right_proj.structured_content["name"],
        json!("p2-only-skill")
    );

    let bare_inst = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xDD, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_ability",
            json!({ "ref": inst_skill_id, "project": format!("{}/p1", shared_s.slug) }),
        )
        .await
        .expect("pg: bare NoteId for Instance ability must resolve inside explicit project");
    assert_eq!(
        bare_inst.structured_content["name"],
        json!("inst-bare-skill")
    );

    // 2. Build flat InAppProvider context:
    //    - primary = personal_space (UserDoc ONLY -> no Skill)
    //    - sec_s = Space-wide {UserDoc, Skill}
    let iap_scope = InAppProviderScope {
        provider: local.resource.id.clone(),
        model: local.model.clone(),
        primary_space: personal_space.history.space_id.clone(),
        primary_project: None,
        primary_classes: [DocClass::UserDoc].into(),
    };
    let iap_grants = BTreeMap::from([
        (
            personal_space.history.space_id.clone(),
            ProviderSpaceGrant {
                read_classes: [DocClass::UserDoc].into(),
                project_root: None,
            },
        ),
        (
            sec_s.history.space_id.clone(),
            ProviderSpaceGrant {
                read_classes: [DocClass::UserDoc, DocClass::Skill].into(),
                project_root: None,
            },
        ),
    ]);
    let iap_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xDE; 16]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(iap_scope.clone(), iap_grants.clone())
        .unwrap();
    let iap_acc = AccountContext::new(iap_auth.clone(), budget());

    // 3. System abilities & `list_ability_mutes` MUST hide built-ins when primary denies Skill
    //    even though secondary Space sec_s grants Skill.
    fixture
        .control
        .set_ability_mute(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 10).await,
                input: SetAbilityMute {
                    ability: AbilityIdentity::System {
                        name: "research".into(),
                    },
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let iap_mutes = fixture
        .control
        .list_ability_mutes(iap_acc.clone())
        .await
        .unwrap();
    assert!(
        !iap_mutes.contains(&AbilityIdentity::System {
            name: "research".into()
        }),
        "pg={pg}: list_ability_mutes must hide muted System ability when primary_space denies Skill"
    );
    let iap_sys_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: iap_acc.clone(),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xDF, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_ability",
            json!({ "ref": "system:research" }),
        )
        .await;
    assert!(
        matches!(
            iap_sys_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::ClassEgressForbidden
        ),
        "pg={pg}: InAppProvider without primary Skill consent must reject system:research, got {:?}",
        iap_sys_err.err()
    );
    // Unmute research for subsequent tests.
    fixture
        .control
        .set_ability_mute(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 11).await,
                input: SetAbilityMute {
                    ability: AbilityIdentity::System {
                        name: "research".into(),
                    },
                    muted: false,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();

    // 4. `for_in_app_provider` rejects DirectHuman by construction, and
    //    `admit_space_management` rejects `AgentRun` `InAppProvider` callers (AccessDenied).
    let mgmt_iap_scope = InAppProviderScope {
        provider: local.resource.id.clone(),
        model: local.model.clone(),
        primary_space: shared_s.history.space_id.clone(),
        primary_project: Some(p1.clone()),
        primary_classes: [DocClass::UserDoc, DocClass::Skill].into(),
    };
    let mgmt_iap_grants = BTreeMap::from([(
        shared_s.history.space_id.clone(),
        ProviderSpaceGrant {
            read_classes: [DocClass::UserDoc, DocClass::Skill].into(),
            project_root: Some(p1_id.clone()),
        },
    )]);
    assert_eq!(
        human
            .auth()
            .for_in_app_provider(mgmt_iap_scope.clone(), mgmt_iap_grants.clone())
            .unwrap_err(),
        DomainError::validation(ValidationReason::InvalidAuthority)
    );
    let run_iap_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xDF, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            shared_s.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(mgmt_iap_scope, mgmt_iap_grants)
        .unwrap();
    let mgmt_err = fixture
        .control
        .change_membership(
            SpaceContext::new(run_iap_auth.clone(), shared_s.history.clone(), budget()).unwrap(),
            MembershipChange {
                command: CommandKey::from_bytes([
                    0xDF, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
                expected: ControlRevision::ZERO,
                member: PrincipalId::from_bytes([0xF9; 16]),
                role: Some(SpaceRole::Viewer),
            },
        )
        .await;
    assert!(
        matches!(mgmt_err, Err(PortError::Domain(DomainError::AccessDenied))),
        "pg={pg}: InAppProvider must be rejected by space management admission, got {mgmt_err:?}"
    );

    // 5. Project-confined `get_my_projects` + `recent_activity` + `read_changes` on `shared_s` / `p1`
    //    must expose `p1` (including subfolder changes) while hiding `p2` and `p3`.
    let p1_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xDE, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            shared_s.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            InAppProviderScope {
                provider: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: shared_s.history.space_id.clone(),
                primary_project: Some(p1.clone()),
                primary_classes: [DocClass::UserDoc, DocClass::Skill].into(),
            },
            std::collections::BTreeMap::from([(
                shared_s.history.space_id.clone(),
                ProviderSpaceGrant {
                    read_classes: [DocClass::UserDoc, DocClass::Skill].into(),
                    project_root: Some(p1_id.clone()),
                },
            )]),
        )
        .unwrap();
    let p1_run_acc = AccountContext::new(p1_run_auth.clone(), budget());
    let proj_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: p1_run_acc.clone(),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(p1.clone()),
                },
                request_key: CommandKey::from_bytes([
                    0xDF, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_my_projects",
            json!({}),
        )
        .await
        .unwrap();
    let proj_ids: BTreeSet<String> = proj_res.structured_content["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["projectId"].as_str().unwrap().to_owned())
        .collect();
    assert!(proj_ids.contains(p1_id.as_str()));
    assert!(!proj_ids.contains(p2_id.as_str()));
    assert!(!proj_ids.contains(p3_id.as_str()));

    let shared_head_seq = fixture
        .canonical
        .space(budget(), shared_s.history.space_id.clone())
        .await
        .unwrap()
        .last_seq;
    let ChangeReadResult::Log(page) = fixture
        .canonical
        .read_changes(
            SpaceContext::new(p1_run_auth.clone(), shared_s.history.clone(), budget()).unwrap(),
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: shared_s.history.clone(),
                    after: SpaceSeq::ZERO,
                },
                through: shared_head_seq,
                limit: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected ChangeReadResult::Log");
    };
    let folder_change_ids: BTreeSet<FolderId> = page
        .changes
        .iter()
        .filter_map(|c| match &c.entity {
            notarium_core::ports::EntityId::Folder(fid) => Some(fid.clone()),
            _ => None,
        })
        .collect();
    assert!(
        folder_change_ids.contains(&sub_notes[0].0),
        "pg={pg}: project-confined InAppProvider read_changes must include subfolder changes in p1: {folder_change_ids:?}"
    );
    assert!(
        !folder_change_ids.contains(&sub_notes[1].0)
            && !folder_change_ids.contains(&sub_notes[2].0),
        "pg={pg}: project-confined InAppProvider read_changes must exclude subfolder changes in sibling p2 and p3"
    );

    // 6. Project-confined schedules visibility (`list_schedules` / `get_schedule`) must show
    //    `sched_p1` while hiding Space-wide, `sched_p2`, and `sched_p3` schedules.
    let sched_role_id = NoteId::from_bytes([0xE7; 16]);
    let sched_role_created = fixture
        .canonical
        .create_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xE7; 16]),
                    hash: ContentDigest::from_bytes([0xE7; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: sched_role_id.clone(),
                    parent: Some(shared_ab_folder.folder.folder_id.clone()),
                    class: DocClass::Skill,
                    slug: "sched-role".into(),
                    carrier: "---\nclass: skill\nkind: role\nname: sched-role\n---\n# Sched Role\n\nSchedule role body\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let approved_role = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: shared_s.history.space_id.clone(),
                note_id: sched_role_id,
            },
        },
        scope: AbilityScope::Space(shared_s.history.space_id.clone()),
        revision: sched_role_created.revision,
    };
    let due_ts = Timestamp::parse("2026-12-03T03:00:00Z").unwrap();
    let sched_limits = RunLimits {
        max_steps: 2,
        max_tokens: 16_384,
        timeout_ms: 20_000,
    };
    let sched_wide = fixture
        .control
        .create_schedule(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 20).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0xE4; 16]),
                    definition: ScheduleDefinition {
                        space: shared_s.history.space_id.clone(),
                        project: None,
                        title: "Wide Sched".into(),
                        init_prompt: "wide".into(),
                        cron: "0 0 3 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: approved_role.clone(),
                        limits: sched_limits,
                    },
                    approved_skills: Vec::new(),
                    next_slot: due_ts,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let sched_p1 = fixture
        .control
        .create_schedule(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 21).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0xE5; 16]),
                    definition: ScheduleDefinition {
                        space: shared_s.history.space_id.clone(),
                        project: Some(p1.clone()),
                        title: "P1 Sched".into(),
                        init_prompt: "p1".into(),
                        cron: "0 0 3 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: approved_role.clone(),
                        limits: sched_limits,
                    },
                    approved_skills: Vec::new(),
                    next_slot: due_ts,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let sched_p2 = fixture
        .control
        .create_schedule(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 23).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0xE8; 16]),
                    definition: ScheduleDefinition {
                        space: shared_s.history.space_id.clone(),
                        project: Some(p2.clone()),
                        title: "P2 Sched".into(),
                        init_prompt: "p2".into(),
                        cron: "0 0 3 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: approved_role.clone(),
                        limits: sched_limits,
                    },
                    approved_skills: Vec::new(),
                    next_slot: due_ts,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let sched_p3 = fixture
        .control
        .create_schedule(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 22).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0xE6; 16]),
                    definition: ScheduleDefinition {
                        space: shared_s.history.space_id.clone(),
                        project: Some(p3.clone()),
                        title: "P3 Sched".into(),
                        init_prompt: "p3".into(),
                        cron: "0 0 3 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: approved_role.clone(),
                        limits: sched_limits,
                    },
                    approved_skills: Vec::new(),
                    next_slot: due_ts,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human_p1_auth = human.auth().restrict_to_project(&p1).unwrap();
    let listed_scheds = fixture
        .control
        .list_schedules(
            SpaceContext::new(human_p1_auth.clone(), shared_s.history.clone(), budget()).unwrap(),
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap();
    let sched_ids: BTreeSet<_> = listed_scheds.items.iter().map(|s| s.id.clone()).collect();
    assert!(sched_ids.contains(&sched_p1.id));
    assert!(!sched_ids.contains(&sched_wide.id));
    assert!(!sched_ids.contains(&sched_p2.id));
    assert!(!sched_ids.contains(&sched_p3.id));
    for hidden_id in [&sched_wide.id, &sched_p2.id, &sched_p3.id] {
        let got = fixture
            .control
            .get_schedule(
                SpaceContext::new(human_p1_auth.clone(), shared_s.history.clone(), budget())
                    .unwrap(),
                hidden_id.clone(),
            )
            .await;
        assert!(matches!(
            got,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }
    // An InAppProvider-narrowed context must be rejected outright from schedule reads.
    assert!(matches!(
        fixture
            .control
            .list_schedules(
                SpaceContext::new(run_iap_auth.clone(), shared_s.history.clone(), budget())
                    .unwrap(),
                ControlPageRequest::new(20, None).unwrap(),
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        fixture
            .control
            .get_schedule(
                SpaceContext::new(run_iap_auth.clone(), shared_s.history.clone(), budget())
                    .unwrap(),
                sched_p1.id.clone(),
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    // 7. `query_disclosure` under project-confined `p1` InAppProvider enforces project confinement.
    let iap_shared_sc =
        SpaceContext::new(run_iap_auth, shared_s.history.clone(), budget()).unwrap();
    let wide_disclosed = EmbeddingProviderPort::query_disclosure(
        &local.provider,
        iap_shared_sc.clone(),
        local.resource.id.clone(),
        emb_model.clone(),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        wide_disclosed.is_empty(),
        "pg={pg}: project-confined InAppProvider must disclose empty for project=None, got {wide_disclosed:?}"
    );
    let p1_disclosed = EmbeddingProviderPort::query_disclosure(
        &local.provider,
        iap_shared_sc,
        local.resource.id.clone(),
        emb_model,
        Some(p1.clone()),
        None,
    )
    .await
    .unwrap();
    assert!(
        p1_disclosed.contains(&DocClass::UserDoc) && !p1_disclosed.contains(&DocClass::AgentMemory),
        "pg={pg}: p1 query_disclosure must disclose UserDoc and never borrow p2's AgentMemory, got {p1_disclosed:?}"
    );

    // 8. Real `ScheduledRun` Keeper obtained via `claim_schedule` calling `list_context_sets`
    //    succeeds cleanly and returns ONLY context sets attached to its pinned project `p1`
    //    while hiding sibling `p3` context sets.
    let set_p1 = fixture
        .control
        .put_context_set(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 24).await,
                input: PutContextSet {
                    id: ContextSetId::from_bytes([0xEA; 16]),
                    home: shared_s.history.space_id.clone(),
                    name: "Keeper P1 Context".into(),
                    notes: vec![],
                    expected: None,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let p1_ctx_rev = fixture
        .control
        .context_scope(human.clone(), ContextScope::Project(p1.clone()))
        .await
        .unwrap()
        .revision;
    fixture
        .control
        .set_context_attachment(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 25).await,
                input: SetContextAttachment {
                    scope: ContextScope::Project(p1.clone()),
                    expected: p1_ctx_rev,
                    set: set_p1.id.clone(),
                    set_revision: set_p1.revision,
                    attached: true,
                },
            },
        )
        .await
        .unwrap();
    let set_p3 = fixture
        .control
        .put_context_set(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 26).await,
                input: PutContextSet {
                    id: ContextSetId::from_bytes([0xEB; 16]),
                    home: shared_s.history.space_id.clone(),
                    name: "Keeper P3 Hidden Context".into(),
                    notes: vec![],
                    expected: None,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let p3_ctx_rev = fixture
        .control
        .context_scope(human.clone(), ContextScope::Project(p3.clone()))
        .await
        .unwrap()
        .revision;
    fixture
        .control
        .set_context_attachment(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 27).await,
                input: SetContextAttachment {
                    scope: ContextScope::Project(p3.clone()),
                    expected: p3_ctx_rev,
                    set: set_p3.id.clone(),
                    set_revision: set_p3.revision,
                    attached: true,
                },
            },
        )
        .await
        .unwrap();
    let saved_clock = fixture
        .storage
        .clock
        .0
        .load(std::sync::atomic::Ordering::SeqCst);
    fixture.storage.clock.0.store(
        due_ts.unix_seconds() * 1000,
        std::sync::atomic::Ordering::SeqCst,
    );
    let claimed = fixture
        .control
        .claim_schedule(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
                budget: budget(),
            },
            ClaimSchedule {
                schedule: sched_p1.id.clone(),
                slot: due_ts,
                current_role: approved_role,
                expected: sched_p1.revision,
            },
        )
        .await
        .unwrap();
    fixture
        .storage
        .clock
        .0
        .store(saved_clock, std::sync::atomic::Ordering::SeqCst);
    let ScheduleClaim::Claimed {
        context: keeper_space_ctx,
        ..
    } = claimed
    else {
        panic!("expected ScheduledRun claim for sched_p1, got {claimed:?}");
    };
    let keeper_sets = fixture
        .control
        .list_context_sets(
            AccountContext::new(keeper_space_ctx.auth().clone(), budget()),
            shared_s.history.space_id.clone(),
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .expect("pg: real ScheduledRun Keeper list_context_sets must succeed");
    assert_eq!(
        keeper_sets.items.len(),
        1,
        "pg={pg}: project-pinned ScheduledRun Keeper must see only p1's context set, got {:?}",
        keeper_sets.items
    );
    assert_eq!(keeper_sets.items[0].id, set_p1.id);

    // 9. Explicit foreign `list_abilities(space: sec_s, q: miss)` records
    //    `sec_s` in `egress.skill_spaces` and commits BranchTaint, while unscoped
    //    `list_abilities(q: miss)` stays local with zero foreign witness or taint.
    let unscoped_miss_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xDE, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(iap_scope.clone(), iap_grants.clone())
        .unwrap();
    let local_miss = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(unscoped_miss_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xDF, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_abilities",
            json!({ "q": "definitely-missing-ability-xyz" }),
        )
        .await
        .unwrap();
    assert!(
        !unscoped_miss_auth.taint().is_tainted()
            && !local_miss
                .egress
                .skill_spaces
                .contains(&sec_s.history.space_id),
        "pg={pg}: unscoped list_abilities under InAppProvider must stay local: {:?}",
        local_miss.egress
    );
    let explicit_miss_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xDE, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_space.history.space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(iap_scope, iap_grants)
        .unwrap();
    let explicit_miss = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(explicit_miss_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xDF, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_abilities",
            json!({ "space": sec_s.slug, "q": "definitely-missing-ability-xyz" }),
        )
        .await
        .unwrap();
    assert!(
        explicit_miss_auth.taint().is_tainted()
            && explicit_miss
                .egress
                .skill_spaces
                .contains(&sec_s.history.space_id),
        "pg={pg}: explicit foreign list_abilities miss must taint and witness sec_s in skill_spaces: {:?}",
        explicit_miss.egress
    );

    // 10. Exact NoteEgressWitness `{ reference: p1_sub_note, class: UserDoc, project: Some(p1_id) }`
    //     passes `acquire_egress` while `p1` is active and fails `SourceMismatch` inside
    //     `verify_exact_witnesses_live_tx` once `p1` is trashed.
    let mut exact_scope = notarium_core::ports::BranchEgressScope::default();
    exact_scope.notes.insert(NoteEgressWitness {
        reference: NoteRef {
            space_id: shared_s.history.space_id.clone(),
            note_id: sub_notes[0].1.clone(),
        },
        class: DocClass::UserDoc,
        project: Some(p1_id.clone()),
    });
    let anchor_thread = ChatThreadId::from_bytes([0xE1; 16]);
    fixture
        .canonical
        .create_chat(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xE1; 16]),
                    hash: ContentDigest::from_bytes([0xE1; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: anchor_thread.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    owner: owner_id.clone(),
                    project_folder: Some(p1_id.clone()),
                    title: "Exact Witness Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let anchor_run_id = AgentRunId::from_bytes([0xE2; 16]);
    let anchor_run_auth = human
        .auth()
        .for_agent_run(
            anchor_run_id.clone(),
            shared_s.history.space_id.clone(),
            ChatAudience::Shared,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let anchor_run_ctx =
        SpaceContext::new(anchor_run_auth, shared_s.history.clone(), budget()).unwrap();
    fixture
        .canonical
        .claim_active_run(
            anchor_run_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: anchor_thread.clone(),
                run: anchor_run_id,
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let appended = fixture
        .canonical
        .append_chat(
            anchor_run_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xE2; 16]),
                    hash: ContentDigest::from_bytes([0xE2; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: anchor_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("read p1 note".into()),
                    tool_calls: vec![],
                    compacts_through: None,
                    egress_delta: Some(exact_scope),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: vec![],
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
            shared_ctx.clone(),
            ChatContentRead {
                thread: anchor_thread,
                leaf: appended.seq,
                entries: vec![appended.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();
    let mut lease_ok = fixture
        .canonical
        .acquire_egress(
            p1_run_acc.clone(),
            ProviderEgressRequest {
                origins: vec![chat_origin.clone()],
                primary: shared_s.history.clone(),
                project: Some(p1.clone()),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            notarium_core::ports::Cancellation::default(),
        )
        .await
        .expect("pg: active p1 note must pass acquire_egress for exact NoteEgressWitness");
    lease_ok.close().await.unwrap();
    // Move the witnessed note out of p1 into p2 (leaving BOTH p1 and the note Active!)
    // so acquire_egress passes check_project_active(p1) and active-lifecycle checks,
    // failing specifically on project placement mismatch in verify_exact_witnesses_live_tx.
    fixture
        .canonical
        .move_note(
            shared_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE2, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xE2; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::MoveNote {
                    note: sub_notes[0].1.clone(),
                    parent: Some(p2_id.clone()),
                    slug: "moved-out-of-p1".into(),
                },
            },
        )
        .await
        .unwrap();
    let lease_moved_confined = fixture
        .canonical
        .acquire_egress(
            p1_run_acc,
            ProviderEgressRequest {
                origins: vec![chat_origin.clone()],
                primary: shared_s.history.clone(),
                project: Some(p1.clone()),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            notarium_core::ports::Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            lease_moved_confined,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: moving witnessed note out of p1 must fail project-confined auth in verify_exact_witnesses_live_tx with ResourceNotFound, got {:?}",
        lease_moved_confined.err()
    );
    let lease_moved_wide = fixture
        .canonical
        .acquire_egress(
            human.clone(),
            ProviderEgressRequest {
                origins: vec![chat_origin],
                primary: shared_s.history.clone(),
                project: Some(p1),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            notarium_core::ports::Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            lease_moved_wide,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::SourceMismatch
        ),
        "pg={pg}: moving witnessed note out of active p1 must fail Space-wide auth in verify_exact_witnesses_live_tx with SourceMismatch, got {:?}",
        lease_moved_wide.err()
    );
    let _ = (sp1, space_skill_id, Lifecycle::Active);

    // 11. `BearerScope::Read` PAT `start_session(role)` replay after muting the role
    //     MUST succeed with `activeRole` omitted (never looping on Unavailable/RetrySameCommand).
    let pat_human = AccountContext::new(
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
    );
    let acct_rev = fixture
        .control
        .account(pat_human.clone(), owner_id.clone())
        .await
        .unwrap()
        .revision;
    let read_pat_created = fixture
        .control
        .create_pat(
            pat_human.clone(),
            CreatePat {
                name: "read-only-pat".into(),
                scope: BearerScope::Read,
                ability_write: false,
                selected_spaces: None,
                expires_at_ms: None,
                expected: acct_rev,
            },
        )
        .await
        .unwrap()
        .value;
    let read_pat_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Pat,
            read_pat_created.token.expose(),
        ))
        .await
        .unwrap();
    let read_pat_acc = AccountContext::new(read_pat_auth, budget());
    let ro_start_key = CommandKey::from_bytes([0xE3; 16]);
    let ro_start_args = json!({
        "session": { "name": "ro-pat-role-replay" },
        "role": "system:research",
    });
    let ro_first = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: read_pat_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: ro_start_key.clone(),
            },
            "start_session",
            ro_start_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        ro_first.structured_content["activeRole"]["name"],
        json!("research")
    );
    fixture
        .control
        .set_ability_mute(
            pat_human.clone(),
            AccountMutation {
                identity: identity(&fixture, &pat_human, 31).await,
                input: SetAbilityMute {
                    ability: AbilityIdentity::System {
                        name: "research".into(),
                    },
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let ro_replay = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: read_pat_acc,
                target: EgressTarget::ExternalMcp,
                request_key: ro_start_key,
            },
            "start_session",
            ro_start_args,
        )
        .await
        .expect("pg: BearerScope::Read start_session(role) replay after mute must succeed cleanly");
    assert!(
        ro_replay.structured_content.get("activeRole").is_none()
            || ro_replay.structured_content["activeRole"].is_null(),
        "pg={pg}: replayed start_session after role mute must omit activeRole: {}",
        ro_replay.structured_content
    );

    let _ = (sec_ctx, SpaceLifecycle::Active);
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_provider_scope_overflow_and_ability_atomicity_regressions() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_provider_scope_overflow_and_ability_atomicity_regressions(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_provider_scope_overflow_and_ability_atomicity_regressions() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_provider_scope_overflow_and_ability_atomicity_regressions(true).await;
}

async fn exercise_provider_scope_overflow_and_ability_atomicity_regressions(pg: bool) {
    use notarium_agents::keepers::KeeperScheduler;
    use notarium_core::{
        model::FolderRef,
        ports::{
            AcceptBatch, BatchItem, ControlPageRequest, DeleteDisposition, DeleteNote,
            PreferenceModelKind, ProviderPreferenceScope, ScheduleOutcome, ScheduleRunContext,
            ScheduleRunStatus, SetProviderPreference,
        },
    };
    use std::sync::atomic::Ordering;

    let fixture =
        RuntimeFixture::open_named(pg, "provider_scope_overflow_and_ability_atomicity").await;
    let owner_id = fixture.human.auth().principal().clone();
    let human_init = AccountContext::new(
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
    );

    // Create a Shared Space + project + Space-level role for the project-confined Keeper test.
    let shared_s = fixture
        .control
        .create_space(
            human_init.clone(),
            AccountMutation {
                identity: identity(&fixture, &human_init, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xD1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Keeper Negative Shared".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let personal_scope = fixture.personal_scope().await;

    // Wire real ProjectorHarness so `get_note` views and graph links execute on live projections.
    let proj_harness = ProjectorHarness::open(&fixture, "proj_overflow_atomicity").await;
    let projection = proj_harness.projector.engine();
    let search = Arc::new(SearchEngine::start(
        SearchConfig::new(proj_harness.root.clone(), VectorMode::Disabled),
        SearchDependencies::new(Arc::new(fixture.canonical.clone()), projection.clone()),
    ));
    search.start_space(personal_scope.scope().clone()).unwrap();
    search.start_space(shared_s.history.clone()).unwrap();
    assert!(
        fixture
            .projections
            .real
            .set(DerivedReads {
                projection_calls: Default::default(),
                notes: projection.note_reads(),
                projection: projection.clone(),
                search: search.clone(),
            })
            .is_ok()
    );

    // 1. Project-scoped Keeper with a Space-level role under a project-ONLY provider
    //    must fail closed BEFORE ever dialing the provider wire.
    let shared_rec = fixture
        .canonical
        .read_space(&shared_s.history.space_id)
        .await
        .unwrap();
    let keeper_proj_id = FolderId::from_bytes([0xD2; 16]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared_s.history.clone(),
            active_epoch: shared_rec.active_epoch,
            folder_id: keeper_proj_id.clone(),
            parent: None,
            slug: "keeper-only-proj".into(),
            display_name: "Keeper Only Proj".into(),
            is_project: true,
            project_slug: Some("keeper-only-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let keeper_proj = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: keeper_proj_id.clone(),
    };
    let keeper_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let keeper_local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture,
        &human,
        &keeper_listener,
        0x20,
        true,
        1024,
    )
    .await;
    let space_role_created = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0x28; 16]),
            },
            "create_ability",
            json!({
                "kind": "role",
                "name": "space-only-keeper-role",
                "description": "Space-level role",
                "instructions": "Space-level instructions.",
                "scope": { "kind": "space", "space": shared_s.slug },
            }),
        )
        .await
        .unwrap();
    let space_role_identity = AbilityIdentity::parse_mute_key(
        space_role_created.structured_content["ref"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let approval = fixture
        .control
        .schedule_ability_candidate(
            human.clone(),
            ScheduleAbilitySelection {
                space: shared_s.history.space_id.clone(),
                project: Some(keeper_proj.clone()),
                role: space_role_identity,
            },
        )
        .await
        .unwrap();
    // Attach provider ONLY to the project (NOT Space-wide!) + Personal for owner.
    let all_non_enc = BTreeSet::from([DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory]);
    approve_disclosure(
        &fixture,
        &human,
        &keeper_local,
        0x30,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared_s.history.space_id.clone(),
        },
        all_non_enc.clone(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &keeper_local,
        0x40,
        ProviderAttachmentTarget::Project(keeper_proj.clone()),
        all_non_enc.clone(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &keeper_local,
        0x50,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_scope.scope().space_id.clone(),
        },
        all_non_enc,
    )
    .await;
    keeper_local
        .provider
        .set_preference(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0x60).await,
                input: SetProviderPreference {
                    scope: ProviderPreferenceScope::Project(keeper_proj.clone()),
                    kind: PreferenceModelKind::Completion,
                    resource: keeper_local.resource.id.clone(),
                    model: keeper_local.model.clone(),
                },
            },
        )
        .await
        .unwrap();
    let clock = fixture.storage.clock.clone();
    let due_ts = Timestamp::parse("2023-11-12T03:00:00Z").unwrap();
    let tick_ts = Timestamp::parse("2023-11-12T03:05:00Z").unwrap();
    clock
        .0
        .store(due_ts.unix_seconds() * 1000, Ordering::SeqCst);
    let neg_schedule = fixture
        .control
        .create_schedule(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0x70).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0xDA; 16]),
                    definition: ScheduleDefinition {
                        space: shared_s.history.space_id.clone(),
                        project: Some(keeper_proj),
                        title: "Project Keeper Space-role Negative".into(),
                        init_prompt: "Must fail before dialing provider".into(),
                        cron: "0 0 3 * * Sun *".into(),
                        timezone: "UTC".into(),
                        approved_role: approval.approved_role,
                        limits: RunLimits {
                            max_steps: 4,
                            max_tokens: 100_000,
                            timeout_ms: 20_000,
                        },
                    },
                    approved_skills: approval.approved_skills,
                    next_slot: due_ts,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let scheduler = KeeperScheduler::new_local(
        keeper_local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    clock
        .0
        .store(tick_ts.unix_seconds() * 1000, Ordering::SeqCst);
    let tick_summary = scheduler.tick(tick_ts).await.unwrap();
    assert_eq!(
        tick_summary.claimed, 1,
        "pg={pg}: schedule must be claimed so Keeper admission failure is exercised: {tick_summary:?}"
    );
    assert!(
        timeout(Duration::from_millis(150), keeper_listener.accept())
            .await
            .is_err(),
        "pg={pg}: project-scoped Keeper with Space-level role under project-only provider MUST fail closed before hitting provider wire"
    );
    let keeper_runs = fixture
        .control
        .list_schedule_runs(
            ScheduleRunContext::Owner(Box::new(human.clone())),
            neg_schedule.id,
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(keeper_runs.items.len(), 1);
    assert_eq!(
        keeper_runs.items[0].status,
        ScheduleRunStatus::Terminal(ScheduleOutcome::Failed),
        "pg={pg}: blocked Keeper run must record Failed status: {:?}",
        keeper_runs.items[0]
    );

    // 2. `get_note` `describe_view` (> 50 rows) and `graph` (> 128 neighbors) under
    //    `InAppProvider` must witness the overflowing `(limit + 1)`-th note in `egress.notes`.
    let mut item_ids = BTreeSet::new();
    let mut view_batch = Vec::with_capacity(52);
    for idx in 0..52u8 {
        let nid = NoteId::from_bytes([0xE1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, idx]);
        item_ids.insert(nid.clone());
        view_batch.push(Mutation {
            identity: CommandIdentity {
                scope: personal_scope.scope().clone(),
                actor: owner_id.clone(),
                key: CommandKey::from_bytes([0xE1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, idx]),
                hash: ContentDigest::from_bytes([idx; 32]),
            },
            preconditions: Preconditions::default(),
            input: BatchItem::Create(CreateNote {
                note: nid,
                parent: None,
                slug: format!("ov-item-{idx:03}"),
                class: DocClass::UserDoc,
                carrier: format!("---\nkind: ov-item\n---\n# Item {idx:03}\n"),
                folder_page: false,
            }),
        });
    }
    let view_batch_res = fixture
        .canonical
        .accept_batch(personal_scope.clone(), AcceptBatch { items: view_batch })
        .await
        .unwrap();
    assert!(view_batch_res.items.iter().all(Result::is_ok));
    let view_key = ViewKey::from_bytes([0xE1; 16]);
    let view_note_id = NoteId::from_bytes([0xE1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xE1; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: view_note_id.clone(),
                    parent: None,
                    slug: "ov-view-note".into(),
                    class: DocClass::UserDoc,
                    carrier: format!(
                        "# Overflow View\n\n```nota\nid: {view_key}\ntype: table\n```\n"
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();

    // Create 130 target notes + hub note linking all 130 so `graph` overflows `MAX_LINK_NODES = 128`.
    let mut link_ids = BTreeSet::new();
    let mut hub_body = String::from("# Overflow Graph Hub\n\n");
    for chunk_start in [0u8, 65u8] {
        let mut batch = Vec::with_capacity(65);
        for idx in chunk_start..(chunk_start + 65) {
            let nid = NoteId::from_bytes([0xE2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, idx]);
            link_ids.insert(nid.clone());
            let slug = format!("ov-link-{idx:03}");
            hub_body.push_str(&format!("- [[{slug}]]\n"));
            batch.push(Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, idx,
                    ]),
                    hash: ContentDigest::from_bytes([idx.wrapping_add(100); 32]),
                },
                preconditions: Preconditions::default(),
                input: BatchItem::Create(CreateNote {
                    note: nid,
                    parent: None,
                    slug,
                    class: DocClass::UserDoc,
                    carrier: format!("# Link Target {idx:03}\n"),
                    folder_page: false,
                }),
            });
        }
        let batch_res = fixture
            .canonical
            .accept_batch(personal_scope.clone(), AcceptBatch { items: batch })
            .await
            .unwrap();
        assert!(batch_res.items.iter().all(Result::is_ok));
    }
    let hub_note_id = NoteId::from_bytes([0xE2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let hub_committed = fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xE2; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: hub_note_id.clone(),
                    parent: None,
                    slug: "ov-hub-note".into(),
                    class: DocClass::UserDoc,
                    carrier: hub_body,
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    projection
        .wait_for_projected(
            personal_scope.scope(),
            hub_committed.receipt.seq(),
            &budget(),
        )
        .await
        .unwrap();

    let run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE3; 16]),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let run_acc = AccountContext::new(run_auth, budget());
    let view_res = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: run_acc.clone(),
                target: EgressTarget::InAppProvider {
                    provider: keeper_local.resource.id.clone(),
                    model: keeper_local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xE3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_note",
            json!({"ref": view_note_id.to_string()}),
        )
        .await
        .unwrap();
    let view_obj = &view_res.structured_content["views"][0];
    let returned_view_ids: BTreeSet<String> = view_obj["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(returned_view_ids.len(), 50);
    assert_eq!(view_obj["rowsTruncated"], json!(true));
    let _ = &item_ids;
    let witnessed_view_overflow = view_res.egress.notes.iter().any(|witness| {
        witness.reference.note_id != view_note_id
            && !returned_view_ids.contains(witness.reference.note_id.as_str())
    });
    assert!(
        witnessed_view_overflow && view_res.egress.notes.len() >= 52,
        "pg={pg}: describe_view overflow must witness the 51st matching note in egress.notes (egress count={})",
        view_res.egress.notes.len()
    );

    let graph_res = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: run_acc,
                target: EgressTarget::InAppProvider {
                    provider: keeper_local.resource.id.clone(),
                    model: keeper_local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xE3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_note",
            json!({"ref": hub_note_id.to_string()}),
        )
        .await
        .unwrap();
    let returned_targets: BTreeSet<String> = graph_res.structured_content["links"]["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| edge["to"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(returned_targets.len(), 128);
    assert_eq!(
        graph_res.structured_content["links"]["status"],
        json!("incomplete")
    );
    let witnessed_graph_overflow = graph_res.egress.notes.iter().any(|witness| {
        link_ids.contains(&witness.reference.note_id)
            && !returned_targets.contains(witness.reference.note_id.as_str())
    });
    assert!(
        witnessed_graph_overflow,
        "pg={pg}: get_note graph overflow must witness the 129th neighbor in egress.notes (egress count={})",
        graph_res.egress.notes.len()
    );

    // 3. Pure-read `use_role` (`already_active == true`) stays read-only on replay
    //    and never marks committed / upgrades errors to CommitEffect::Unknown.
    let started = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xE4; 16]),
            },
            "start_session",
            json!({
                "session": { "name": "pure-read-role-check" },
                "role": "system:research",
            }),
        )
        .await
        .unwrap();
    let ses_id = started.structured_content["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let pure_key = CommandKey::from_bytes([0xE5; 16]);
    let pure_args = json!({
        "session": ses_id,
        "role": "system:research",
    });
    let pure_first = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: pure_key.clone(),
            },
            "use_role",
            pure_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(pure_first.structured_content["name"], json!("research"));
    let pure_second = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: pure_key.clone(),
            },
            "use_role",
            pure_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(pure_second.structured_content["name"], json!("research"));
    // Mute `system:research` and call with the same pure-read key: must fail cleanly with
    // ResourceNotFound (CommitEffect::NotCommitted), never Unavailable(Unknown).
    fixture
        .control
        .set_ability_mute(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xE6).await,
                input: SetAbilityMute {
                    ability: AbilityIdentity::System {
                        name: "research".into(),
                    },
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let pure_after_mute = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: pure_key,
            },
            "use_role",
            pure_args,
        )
        .await;
    assert!(
        matches!(
            pure_after_mute,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: pure-read use_role must stay read-only and never upgrade errors: {:?}",
        pure_after_mute.err()
    );

    // 4. Atomic `edit_ability` combined rename + content edit:
    //    stale `versionToken` must fail `RevisionConflict` without half-renaming the note;
    //    fresh `versionToken` atomically renames + updates content and replays idempotently.
    let created_ab = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xE7; 16]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "atomic-rename-src",
                "scope": { "kind": "space" },
                "instructions": "v1 body",
            }),
        )
        .await
        .unwrap();
    let ab_ref = created_ab.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let ab_v1 = created_ab.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let ab_note_id =
        NoteId::parse(created_ab.structured_content["noteId"].as_str().unwrap()).unwrap();
    let v2_edit = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xE8; 16]),
            },
            "edit_ability",
            json!({
                "ref": ab_ref,
                "versionToken": ab_v1,
                "instructions": "v2 body",
            }),
        )
        .await
        .unwrap();
    let ab_v2 = v2_edit.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(ab_v2, ab_v1);
    let stale_rename = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xE9; 16]),
            },
            "edit_ability",
            json!({
                "ref": ab_ref,
                "versionToken": ab_v1,
                "name": "atomic-rename-stale",
                "instructions": "stale body",
            }),
        )
        .await;
    assert!(
        matches!(
            stale_rename,
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
        ),
        "pg={pg}: combined rename+edit with stale versionToken must fail RevisionConflict, got {:?}",
        stale_rename.err()
    );
    let after_stale = fixture
        .canonical
        .get_note(
            personal_scope.clone(),
            GetNote {
                note: ab_note_id.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert!(
        after_stale
            .provenance
            .as_ref()
            .unwrap()
            .path
            .ends_with("/atomic-rename-src.md"),
        "pg={pg}: stale combined rename+edit must NOT partially rename the ability file: {:?}",
        after_stale.provenance
    );
    assert!(
        after_stale
            .document
            .explicit_read(personal_scope.auth())
            .unwrap()
            .contains("v2 body")
    );
    let atomic_key = CommandKey::from_bytes([0xEA; 16]);
    let atomic_args = json!({
        "ref": ab_ref,
        "versionToken": ab_v2,
        "name": "atomic-rename-dst",
        "instructions": "v3 atomic body",
    });
    let atomic_res = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: atomic_key.clone(),
            },
            "edit_ability",
            atomic_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        atomic_res.structured_content["name"],
        json!("atomic-rename-dst")
    );
    let ab_v3 = atomic_res.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let atomic_replay = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: atomic_key,
            },
            "edit_ability",
            atomic_args,
        )
        .await
        .unwrap();
    assert_eq!(
        atomic_replay.structured_content["versionToken"],
        json!(ab_v3)
    );
    assert_eq!(
        atomic_replay.structured_content["name"],
        json!("atomic-rename-dst")
    );
    let after_atomic = fixture
        .canonical
        .get_note(
            personal_scope.clone(),
            GetNote {
                note: ab_note_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert!(
        after_atomic
            .provenance
            .as_ref()
            .unwrap()
            .path
            .ends_with("/atomic-rename-dst.md")
    );

    // 5. Replaying `create_ability` and `delete_ability` after hard-purging the ability note
    //    must fail closed with `ResourceNotFound`.
    let purge_create_key = CommandKey::from_bytes([0xEB; 16]);
    let purge_create_args = json!({
        "kind": "skill",
        "name": "purge-replay-create",
        "scope": { "kind": "space" },
        "instructions": "to be purged",
    });
    let created_for_purge = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: purge_create_key.clone(),
            },
            "create_ability",
            purge_create_args.clone(),
        )
        .await
        .unwrap();
    let created_purge_id = NoteId::parse(
        created_for_purge.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    fixture
        .canonical
        .delete_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xEC; 16]),
                    hash: ContentDigest::from_bytes([0xEC; 32]),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: created_purge_id,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let replay_create_after_purge = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: purge_create_key,
            },
            "create_ability",
            purge_create_args,
        )
        .await;
    assert!(
        matches!(
            replay_create_after_purge,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: replaying create_ability after hard-purge must fail ResourceNotFound, got {:?}",
        replay_create_after_purge.err()
    );

    let created_for_del = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xED; 16]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "purge-replay-delete",
                "scope": { "kind": "space" },
                "instructions": "to be trashed then purged",
            }),
        )
        .await
        .unwrap();
    let del_ref = created_for_del.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let del_note_id = NoteId::parse(
        created_for_del.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let purge_del_key = CommandKey::from_bytes([0xEE; 16]);
    let purge_del_args = json!({ "ref": del_ref });
    keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: purge_del_key.clone(),
            },
            "delete_ability",
            purge_del_args.clone(),
        )
        .await
        .unwrap();
    fixture
        .canonical
        .delete_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id,
                    key: CommandKey::from_bytes([0xEF; 16]),
                    hash: ContentDigest::from_bytes([0xEF; 32]),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: del_note_id,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let replay_del_after_purge = keeper_local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human,
                target: EgressTarget::ExternalMcp,
                request_key: purge_del_key,
            },
            "delete_ability",
            purge_del_args,
        )
        .await;
    assert!(
        matches!(
            replay_del_after_purge,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: replaying delete_ability after hard-purge must fail ResourceNotFound, got {:?}",
        replay_del_after_purge.err()
    );

    search.shutdown().await;
    proj_harness.shutdown().await;
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_mcp_cursor_proposal_ability_seams() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_mcp_cursor_proposal_ability_seams(false).await;
}

#[tokio::test]
async fn postgres_mcp_cursor_proposal_ability_seams() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_mcp_cursor_proposal_ability_seams(true).await;
}

async fn exercise_mcp_cursor_proposal_ability_seams(pg: bool) {
    use notarium_core::{
        model::FolderRef,
        ports::{DeleteDisposition, DeleteNote},
    };

    let fixture = RuntimeFixture::open_named(pg, "mcp_cursor_proposal_ability_seams").await;
    let owner_id = fixture.human.auth().principal().clone();
    let human_init = AccountContext::new(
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
    );

    // Create two Shared Spaces:
    // - `skill_only_s`: consented ONLY for `DocClass::Skill` (no `UserDoc` / `AgentMemory`)
    // - `proj_only_s`: consented ONLY to one project `confined_proj`
    let skill_only_s = fixture
        .control
        .create_space(
            human_init.clone(),
            AccountMutation {
                identity: identity(&fixture, &human_init, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xF1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Skill Only Foreign".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let proj_only_s = fixture
        .control
        .create_space(
            human_init.clone(),
            AccountMutation {
                identity: identity(&fixture, &human_init, 2).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xF2; 16]),
                    kind: SpaceKind::Shared,
                    name: "Project Confined Primary".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let personal_scope = fixture.personal_scope().await;

    // Seed real projects in both Shared Spaces and two UserDoc notes in Personal for `list_notes` cursor.
    let skill_rec = fixture
        .canonical
        .read_space(&skill_only_s.history.space_id)
        .await
        .unwrap();
    let skill_proj_id = FolderId::from_bytes([0xF1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: skill_only_s.history.clone(),
            active_epoch: skill_rec.active_epoch,
            folder_id: skill_proj_id.clone(),
            parent: None,
            slug: "real-foreign-proj".into(),
            display_name: "Real Foreign Proj".into(),
            is_project: true,
            project_slug: Some("real-foreign-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let proj_rec = fixture
        .canonical
        .read_space(&proj_only_s.history.space_id)
        .await
        .unwrap();
    let confined_proj_id =
        FolderId::from_bytes([0xF2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: proj_only_s.history.clone(),
            active_epoch: proj_rec.active_epoch,
            folder_id: confined_proj_id.clone(),
            parent: None,
            slug: "confined-proj".into(),
            display_name: "Confined Proj".into(),
            is_project: true,
            project_slug: Some("confined-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let confined_proj = FolderRef {
        space_id: proj_only_s.history.space_id.clone(),
        folder_id: confined_proj_id.clone(),
    };

    let proj_harness = ProjectorHarness::open(&fixture, "proj_cursor_proposal_seams").await;
    let projection = proj_harness.projector.engine();
    let search = Arc::new(SearchEngine::start(
        SearchConfig::new(proj_harness.root.clone(), VectorMode::Disabled),
        SearchDependencies::new(Arc::new(fixture.canonical.clone()), projection.clone()),
    ));
    search.start_space(personal_scope.scope().clone()).unwrap();
    search.start_space(skill_only_s.history.clone()).unwrap();
    search.start_space(proj_only_s.history.clone()).unwrap();
    assert!(
        fixture
            .projections
            .real
            .set(DerivedReads {
                projection_calls: Default::default(),
                notes: projection.note_reads(),
                projection: projection.clone(),
                search: search.clone(),
            })
            .is_ok()
    );

    let mut last_personal_seq = SpaceSeq::ZERO;
    for idx in 1u8..=2 {
        let committed = fixture
            .canonical
            .create_note(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xF3, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xF3 + idx; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: NoteId::from_bytes([
                            0xF3, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        parent: None,
                        slug: format!("cursor-note-{idx}"),
                        class: DocClass::UserDoc,
                        carrier: format!("# Cursor Note {idx}\n"),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        last_personal_seq = committed.receipt.seq();
    }
    projection
        .wait_for_projected(personal_scope.scope(), last_personal_seq, &budget())
        .await
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 0x20, true, 1024,
    )
    .await;
    let all_non_enc = BTreeSet::from([DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory]);
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x30,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_scope.scope().space_id.clone(),
        },
        all_non_enc.clone(),
    )
    .await;
    // `skill_only_s`: Skill-only consent (no UserDoc, no AgentMemory).
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x40,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: skill_only_s.history.space_id.clone(),
        },
        BTreeSet::from([DocClass::Skill]),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x50,
        ProviderAttachmentTarget::Space(skill_only_s.history.space_id.clone()),
        BTreeSet::from([DocClass::Skill]),
    )
    .await;
    // `proj_only_s`: project-ONLY consent on `confined_proj`.
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x60,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: proj_only_s.history.space_id.clone(),
        },
        all_non_enc.clone(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x70,
        ProviderAttachmentTarget::Project(confined_proj.clone()),
        all_non_enc,
    )
    .await;

    // 1. Cross-Space cursor rejection on `list_notes` with a missing foreign project slug must
    //    reject with `ResourceNotFound` BEFORE `resolve_project`, keeping `BranchTaint` untainted.
    let personal_run_ctx = || {
        let auth = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xF4; 16]),
                personal_scope.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        AccountContext::new(auth, budget())
    };
    let page1 = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: personal_run_ctx(),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xF4, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_notes",
            json!({ "limit": 1 }),
        )
        .await
        .unwrap();
    let personal_cursor = page1.structured_content["nextCursor"]
        .as_str()
        .expect("personal list_notes limit=1 must emit nextCursor")
        .to_owned();
    let cross_cursor_acc = personal_run_ctx();
    let cross_cursor_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: cross_cursor_acc.clone(),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xF4, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_notes",
            json!({
                "project": format!("{}/missing-foreign-slug", skill_only_s.slug),
                "limit": 1,
                "cursor": personal_cursor,
            }),
        )
        .await;
    assert!(
        matches!(
            cross_cursor_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: cross-Space cursor must fail ResourceNotFound, got {:?}",
        cross_cursor_err.err()
    );
    assert!(
        !cross_cursor_acc.auth().taint().is_tainted(),
        "pg={pg}: cross-Space cursor reject with missing foreign slug must stay untainted"
    );

    // 2. Personal-chat proposals (`create_note`, `remember_about_project` with `versionToken`)
    //    targeting a foreign Skill-only Space must stay symmetrically untainted for BOTH missing
    //    and existing foreign project slugs.
    let prop_thread = ChatThreadId::from_bytes([0xF5; 16]);
    fixture
        .canonical
        .create_chat(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xF5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xF5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: prop_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Proposal Oracle Check".into(),
                },
            },
        )
        .await
        .unwrap();
    let prop_human = fixture
        .canonical
        .append_chat(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xF5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xF6; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: prop_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Propose in foreign space".into()),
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
    let prop_binding = notarium_agents::mcp::PersonalToolInvocation {
        owner: human.clone(),
        source: personal_scope.scope().clone(),
        thread: prop_thread,
        leaf: prop_human.seq,
    };
    let fake_rev = RevisionId::from_bytes([0x55; 16]).to_string();
    for (idx, (tool, args)) in [
        (
            "create_note",
            json!({
                "project": format!("{}/missing-foreign-slug", skill_only_s.slug),
                "title": "Probe Missing",
                "body": "# Probe Missing\n",
            }),
        ),
        (
            "create_note",
            json!({
                "project": format!("{}/real-foreign-proj", skill_only_s.slug),
                "title": "Probe Real",
                "body": "# Probe Real\n",
            }),
        ),
        (
            "remember_about_project",
            json!({
                "project": format!("{}/missing-foreign-slug", skill_only_s.slug),
                "category": "decisions",
                "observation": "probe missing",
                "versionToken": fake_rev,
            }),
        ),
        (
            "remember_about_project",
            json!({
                "project": format!("{}/real-foreign-proj", skill_only_s.slug),
                "category": "decisions",
                "observation": "probe real",
                "versionToken": fake_rev,
            }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let probe_acc = personal_run_ctx();
        let res = local
            .registry
            .call_personal_tool(
                McpInvocationContext {
                    account: probe_acc.clone(),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xF5,
                        (idx as u8) + 10,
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
                },
                prop_binding.clone(),
                tool,
                args,
            )
            .await;
        assert!(
            matches!(res, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "pg={pg}: {tool} case {idx} on Skill-only foreign Space must fail ResourceNotFound, got {:?}",
            res.err()
        );
        assert!(
            !probe_acc.auth().taint().is_tainted(),
            "pg={pg}: {tool} case {idx} on Skill-only foreign Space must stay symmetrically untainted"
        );
    }

    // 3. `list_abilities(view: "runtime", q: ...)` with `scope: None` must witness a shadowing
    //    note ability even when the winner itself does not match `q` (on both InAppProvider and ExternalMcp).
    let personal_rec = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap();
    let personal_proj_id =
        FolderId::from_bytes([0xF6, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal_scope.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: personal_proj_id,
            parent: None,
            slug: "shadow-proj".into(),
            display_name: "Shadow Proj".into(),
            is_project: true,
            project_slug: Some("shadow-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let personal_slug = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(50, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.history.space_id == personal_scope.scope().space_id)
        .unwrap()
        .slug;
    let personal_proj_handle = format!("{personal_slug}/shadow-proj");
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xF6, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "q-shadow-skill",
                "description": "unique-lower-needle-phrase",
                "scope": { "kind": "space" },
                "instructions": "Space version matched by q.",
            }),
        )
        .await
        .unwrap();
    let shadow_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xF6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "q-shadow-skill",
                "description": "override-without-original-phrase",
                "scope": { "kind": "project", "project": personal_proj_handle },
                "instructions": "Project winner shadowing space version.",
            }),
        )
        .await
        .unwrap();
    let shadow_note_id = NoteId::parse(
        shadow_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let shadow_q_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: personal_run_ctx(),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xF6, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "project": personal_proj_handle,
                "q": "unique-lower-needle-phrase",
            }),
        )
        .await
        .unwrap();
    assert!(
        shadow_q_res.structured_content["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "pg={pg}: lower-precedence space ability must be shadowed in runtime view"
    );
    assert!(
        shadow_q_res
            .egress
            .notes
            .iter()
            .any(|witness| witness.reference.note_id == shadow_note_id),
        "pg={pg}: list_abilities(view=runtime, q=...) with scope=None must witness shadowing Project note {shadow_note_id}, got {:?}",
        shadow_q_res.egress.notes
    );
    let ext_shadow_q_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xF6, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "project": personal_proj_handle,
                "q": "unique-lower-needle-phrase",
            }),
        )
        .await
        .unwrap();
    assert!(
        ext_shadow_q_res.structured_content["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "pg={pg}: lower-precedence space ability must remain shadowed under ExternalMcp"
    );

    // 4. Explicit `space` + `project` on a project-confined primary Space must succeed on
    //    `list_abilities` and `get_ability` under `InAppProvider`.
    let proj_handle = format!("{}/confined-proj", proj_only_s.slug);
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xF7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "confined-proj-skill",
                "scope": { "kind": "project", "project": proj_handle },
                "instructions": "Project-confined skill body.",
            }),
        )
        .await
        .unwrap();
    let confined_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xF7; 16]),
            proj_only_s.history.space_id.clone(),
            ChatAudience::Shared,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let confined_run_acc = AccountContext::new(confined_run_auth, budget());
    let listed_confined = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: confined_run_acc.clone(),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(confined_proj.clone()),
                },
                request_key: CommandKey::from_bytes([0xF7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            },
            "list_abilities",
            json!({
                "space": proj_only_s.slug,
                "project": proj_handle,
            }),
        )
        .await
        .expect("list_abilities with explicit space + project on project-confined primary Space must succeed");
    assert!(
        listed_confined.structured_content["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == json!("confined-proj-skill")),
        "pg={pg}: project-confined list_abilities must return confined-proj-skill"
    );
    let got_confined = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: confined_run_acc,
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(confined_proj),
                },
                request_key: CommandKey::from_bytes([0xF7, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            },
            "get_ability",
            json!({
                "ref": "confined-proj-skill",
                "space": proj_only_s.slug,
                "project": proj_handle,
            }),
        )
        .await
        .expect("get_ability with explicit space + project on project-confined primary Space must succeed");
    assert_eq!(
        got_confined.structured_content["name"],
        json!("confined-proj-skill")
    );

    // 5. Mute-only `edit_ability` replay after trashing/purging the underlying note succeeds
    //    cleanly without recording forbidden external audit entries.
    let mute_ab = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xF8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "mute-replay-degrade",
                "scope": { "kind": "space" },
                "instructions": "mute replay body",
            }),
        )
        .await
        .unwrap();
    let mute_ref = mute_ab.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let mute_note_id =
        NoteId::parse(mute_ab.structured_content["noteId"].as_str().unwrap()).unwrap();
    let mute_key = CommandKey::from_bytes([0xF8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let mute_args = json!({ "ref": mute_ref, "muted": true });
    let first_mute = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: mute_key.clone(),
            },
            "edit_ability",
            mute_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(first_mute.structured_content["muted"], json!(true));
    // Trash the note, replay mute-only edit_ability (must succeed), then purge and replay again (must degrade cleanly).
    fixture
        .canonical
        .delete_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xF8, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xF8; 32]),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: mute_note_id.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let replay_after_trash = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: mute_key.clone(),
            },
            "edit_ability",
            mute_args.clone(),
        )
        .await
        .expect("mute-only edit_ability replay after Trash must succeed");
    assert_eq!(replay_after_trash.structured_content["muted"], json!(true));
    fixture
        .canonical
        .delete_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id,
                    key: CommandKey::from_bytes([
                        0xF8, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xF9; 32]),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: mute_note_id,
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let replay_after_purge = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human,
                target: EgressTarget::ExternalMcp,
                request_key: mute_key,
            },
            "edit_ability",
            mute_args,
        )
        .await
        .expect("mute-only edit_ability replay after Purge must degrade cleanly");
    assert_eq!(replay_after_purge.structured_content["muted"], json!(true));

    search.shutdown().await;
    proj_harness.shutdown().await;
    fixture.close().await;
}

#[inline(never)]
fn box_step<'a, T, F>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + 'a>>
where
    F: std::future::Future<Output = T> + 'a,
{
    Box::pin(make())
}

#[tokio::test]
async fn sqlite_replay_purge_primary_project_and_explicit_space_seams() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    box_step(|| exercise_replay_purge_primary_project_and_explicit_space_seams(false)).await;
}

#[tokio::test]
async fn postgres_replay_purge_primary_project_and_explicit_space_seams() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    box_step(|| exercise_replay_purge_primary_project_and_explicit_space_seams(true)).await;
}

async fn exercise_replay_purge_primary_project_and_explicit_space_seams(pg: bool) {
    use notarium_agents::mcp::{ConfirmProposedDiff, PersonalToolInvocation};
    use notarium_core::{
        auth::{
            EngineAuthContext, InAppProviderScope, ProposalHumanAccess, ProviderSpaceGrant,
            VerifiedHuman,
        },
        model::FolderRef,
        ports::{
            ClaimChatRun, ClaimChatRunOutcome, DeleteDisposition, DeleteNote, ProviderToolCall,
            ProviderToolCallId,
        },
    };
    use std::collections::BTreeMap;

    let mut fixture =
        RuntimeFixture::open_named(pg, "replay_purge_primary_project_space_seams").await;
    let owner_id = fixture.human.auth().principal().clone();
    let human_init = AccountContext::new(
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
    );

    // Two Shared Spaces:
    // - `shared_s`: Space-wide provider consent (for explicit `space` ability lookups & proposals)
    // - `proj_only_s`: ONLY project-scoped provider consent on `confined_proj` (NO Space-wide attachment)
    let shared_s = fixture
        .control
        .create_space(
            human_init.clone(),
            AccountMutation {
                identity: identity(&fixture, &human_init, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xE1; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared Replay Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let proj_only_s = fixture
        .control
        .create_space(
            human_init.clone(),
            AccountMutation {
                identity: identity(&fixture, &human_init, 2).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xE2; 16]),
                    kind: SpaceKind::Shared,
                    name: "Project Only Primary".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let human = AccountContext::new(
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
    );
    let personal_scope = fixture.personal_scope().await;
    let personal_rec = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap();
    let personal_proj_id =
        FolderId::from_bytes([0xE0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal_scope.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: personal_proj_id.clone(),
            parent: None,
            slug: "home-proj".into(),
            display_name: "Home Proj".into(),
            is_project: true,
            project_slug: Some("home-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let personal_proj_ref = FolderRef {
        space_id: personal_scope.scope().space_id.clone(),
        folder_id: personal_proj_id.clone(),
    };
    let personal_proj_handle = format!("{}/home-proj", personal_rec.slug);

    let shared_rec = fixture
        .canonical
        .read_space(&shared_s.history.space_id)
        .await
        .unwrap();
    let shared_proj_id = FolderId::from_bytes([0xE1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared_s.history.clone(),
            active_epoch: shared_rec.active_epoch,
            folder_id: shared_proj_id.clone(),
            parent: None,
            slug: "team-proj".into(),
            display_name: "Team Proj".into(),
            is_project: true,
            project_slug: Some("team-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let shared_proj_handle = format!("{}/team-proj", shared_s.slug);

    let proj_rec = fixture
        .canonical
        .read_space(&proj_only_s.history.space_id)
        .await
        .unwrap();
    let confined_proj_id =
        FolderId::from_bytes([0xE2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: proj_only_s.history.clone(),
            active_epoch: proj_rec.active_epoch,
            folder_id: confined_proj_id.clone(),
            parent: None,
            slug: "confined-only".into(),
            display_name: "Confined Only".into(),
            is_project: true,
            project_slug: Some("confined-only".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let confined_proj_ref = FolderRef {
        space_id: proj_only_s.history.space_id.clone(),
        folder_id: confined_proj_id.clone(),
    };

    let proj_harness = ProjectorHarness::open(&fixture, "proj_replay_purge_seams").await;
    let projection = proj_harness.projector.engine();
    let search = Arc::new(SearchEngine::start(
        SearchConfig::new(proj_harness.root.clone(), VectorMode::Disabled),
        SearchDependencies::new(Arc::new(fixture.canonical.clone()), projection.clone()),
    ));
    search.start_space(personal_scope.scope().clone()).unwrap();
    search.start_space(shared_s.history.clone()).unwrap();
    search.start_space(proj_only_s.history.clone()).unwrap();
    assert!(
        fixture
            .projections
            .real
            .set(DerivedReads {
                projection_calls: Default::default(),
                notes: projection.note_reads(),
                projection: projection.clone(),
                search: search.clone(),
            })
            .is_ok()
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 0x21, true, 1024,
    )
    .await;
    let all_non_enc = BTreeSet::from([
        DocClass::UserDoc,
        DocClass::AgentMemory,
        DocClass::Skill,
        DocClass::Profile,
    ]);
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x31,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_scope.scope().space_id.clone(),
        },
        all_non_enc.clone(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x41,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared_s.history.space_id.clone(),
        },
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x51,
        ProviderAttachmentTarget::Space(shared_s.history.space_id.clone()),
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x61,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: proj_only_s.history.space_id.clone(),
        },
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x71,
        ProviderAttachmentTarget::Project(confined_proj_ref.clone()),
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    )
    .await;

    let purge_note = |seed: u8, note_id: NoteId| {
        let canonical = fixture.canonical.clone();
        let scope = personal_scope.clone();
        let actor = owner_id.clone();
        async move {
            canonical
                .delete_note(
                    scope.clone(),
                    Mutation {
                        identity: CommandIdentity {
                            scope: scope.scope().clone(),
                            actor,
                            key: CommandKey::from_bytes([seed; 16]),
                            hash: ContentDigest::from_bytes([seed; 32]),
                        },
                        preconditions: Preconditions::default(),
                        input: DeleteNote {
                            note: note_id,
                            disposition: DeleteDisposition::Purge,
                        },
                    },
                )
                .await
                .unwrap();
        }
    };

    // -------------------------------------------------------------------------
    // 1. Direct `create_note` and `create_notes` per-item `idempotencyKey` replay
    //    must fail closed after Hard-Purge on both ExternalMcp and InAppProvider.
    // -------------------------------------------------------------------------
    box_step(|| async {
    let ext_create_key = CommandKey::from_bytes([0xC1; 16]);
    let ext_create_args = json!({
        "project": personal_proj_handle,
        "title": "Purged Direct Note",
        "body": "# Purged Direct Note\nBody.\n",
    });
    let ext_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: ext_create_key.clone(),
            },
            "create_note",
            ext_create_args.clone(),
        )
        .await
        .unwrap();
    let ext_note_id =
        NoteId::parse(ext_created.structured_content["noteId"].as_str().unwrap()).unwrap();
    purge_note(0xC2, ext_note_id).await;
    let ext_replay = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: ext_create_key,
            },
            "create_note",
            ext_create_args,
        )
        .await;
    assert!(
        matches!(
            ext_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: ExternalMcp create_note replay after Purge must fail ResourceNotFound, got {:?}",
        ext_replay.err()
    );

    // Same for InAppProvider `create_note` replay after Purge:
    let iap_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xC3; 16]),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let iap_create_key = CommandKey::from_bytes([0xC4; 16]);
    let iap_create_args = json!({
        "project": personal_proj_handle,
        "title": "Purged InApp Note",
        "body": "# Purged InApp Note\nBody.\n",
    });
    let iap_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(iap_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(personal_proj_ref.clone()),
                },
                request_key: iap_create_key.clone(),
            },
            "create_note",
            iap_create_args.clone(),
        )
        .await
        .unwrap();
    let iap_note_id =
        NoteId::parse(iap_created.structured_content["noteId"].as_str().unwrap()).unwrap();
    purge_note(0xC5, iap_note_id).await;
    let iap_replay = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(iap_run_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(personal_proj_ref.clone()),
                },
                request_key: iap_create_key,
            },
            "create_note",
            iap_create_args,
        )
        .await;
    assert!(
        matches!(
            iap_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: InAppProvider create_note replay after Purge must fail ResourceNotFound, got {:?}",
        iap_replay.err()
    );

    // Per-item `idempotencyKey` reuse in `create_notes` after Purge must also fail closed:
    let batch_args = json!({
        "project": personal_proj_handle,
        "notes": [{
            "title": "Purged Batch Item",
            "body": "# Purged Batch Item\nBody.\n",
            "idempotencyKey": "item-purge-replay-1",
        }],
    });
    let batch_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xC6; 16]),
            },
            "create_notes",
            batch_args.clone(),
        )
        .await
        .unwrap();
    let batch_note_id = NoteId::parse(
        batch_created.structured_content["results"][0]["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    purge_note(0xC7, batch_note_id).await;
    let batch_replay = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xC8; 16]),
            },
            "create_notes",
            batch_args,
        )
        .await
        .unwrap();
    assert_eq!(
        batch_replay.structured_content["results"][0]["ok"],
        json!(false)
    );
    assert_eq!(
        batch_replay.structured_content["results"][0]["error"],
        json!("resource_not_found")
    );
    })
    .await;

    // -------------------------------------------------------------------------
    // 2. Confirmed proposals (`Create`, `Move`, `Rename`, `Delete`) must fail
    //    closed on `apply_proposed_diff` replay after Hard-Purge.
    // -------------------------------------------------------------------------
    let prop_thread = ChatThreadId::from_bytes([0xD0; 16]);
    let prop_run = AgentRunId::from_bytes([0xD0; 16]);
    fixture
        .canonical
        .create_chat(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xD0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xD0; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: prop_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Purge Proposal Replay".into(),
                },
            },
        )
        .await
        .unwrap();
    let prop_run_auth = human
        .auth()
        .for_agent_run(
            prop_run.clone(),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let prop_run_scope = SpaceContext::new(
        prop_run_auth.clone(),
        personal_scope.scope().clone(),
        budget(),
    )
    .unwrap();
    assert_eq!(
        fixture
            .canonical
            .claim_active_run(
                prop_run_scope.clone(),
                ClaimChatRun {
                    thread: prop_thread.clone(),
                    run: prop_run,
                    expected_leaf: ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed
    );
    prop_run_auth.taint().mark_external_read();

    // Create a note in Personal for confirmed Move / Rename / Delete proposals.
    let target_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xD0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_note",
            json!({
                "project": personal_proj_handle,
                "title": "Proposal Target",
                "body": "# Proposal Target\nInitial.\n",
            }),
        )
        .await
        .unwrap();
    let target_id = target_res.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let target_note_id = NoteId::parse(&target_id).unwrap();
    let personal_head = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    projection
        .wait_for_projected(personal_scope.scope(), personal_head, &budget())
        .await
        .unwrap();

    // Helper closure to record & confirm a personal-chat proposal on `prop_thread`.
    let mut leaf = ThreadEntrySeq::ZERO;
    let mut confirm_handles: Vec<(&str, ConfirmProposedDiff, NoteId)> = Vec::new();
    let proposal_cases = vec![
        (
            0xD1u8,
            "create_note",
            json!({
                "project": personal_proj_handle,
                "title": "Confirmed Created Note",
                "body": "# Confirmed Created Note\nBody.\n",
            }),
            None,
        ),
        (
            0xD3u8,
            "move_note",
            json!({
                "ref": target_id,
                "toFolder": "home-proj/sub",
            }),
            Some(target_note_id.clone()),
        ),
        (
            0xD5u8,
            "rename_note",
            json!({
                "ref": target_id,
                "title": "Proposal Target Renamed",
            }),
            Some(target_note_id.clone()),
        ),
        (
            0xD7u8,
            "delete_note",
            json!({
                "ref": target_id,
            }),
            Some(target_note_id.clone()),
        ),
    ];
    for (seed, tool, args, known_note) in proposal_cases {
        let call_key = CommandKey::from_bytes([seed; 16]);
        let model = fixture
            .canonical
            .append_chat(
                prop_run_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            seed, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([seed; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: prop_thread.clone(),
                        parent: leaf,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text(format!("Propose {tool}")),
                        tool_calls: vec![ProviderToolCall {
                            id: ProviderToolCallId::new(call_key.as_str().into()).unwrap(),
                            name: tool.into(),
                            arguments: args.as_object().unwrap().clone().into_iter().collect(),
                        }],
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
            .unwrap();
        let prep = local
            .registry
            .call_personal_tool(
                McpInvocationContext {
                    account: AccountContext::new(prop_run_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: call_key.clone(),
                },
                PersonalToolInvocation {
                    source: personal_scope.scope().clone(),
                    thread: prop_thread.clone(),
                    leaf: model.value.seq,
                    owner: human.clone(),
                },
                tool,
                args,
            )
            .await
            .unwrap_or_else(|e| panic!("pg={pg} prepare {tool} failed: {e:?}"));
        assert_eq!(
            prep.structured_content["outcome"],
            json!("approvalRequired")
        );
        let proposal = prep.proposal().expect("proposal payload");
        let tool_entry = fixture
            .canonical
            .append_chat(
                prop_run_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            seed, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([seed + 1; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: prop_thread.clone(),
                        parent: model.value.seq,
                        kind: ChatEntryKind::Tool { call_id: call_key },
                        body: ChatInputBody::Text(prep.content[0].text.clone()),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: Some(prep.egress.clone()),
                        interruption: None,
                        proposed_diff: Some(proposal.envelope().to_owned()),
                        proposed_effect: Some(proposal.effect()),
                        referenced_notes: Vec::new(),
                        tainted: true,
                    },
                },
            )
            .await
            .unwrap();
        leaf = tool_entry.value.seq;
        let confirm = ConfirmProposedDiff {
            source: personal_scope.scope().clone(),
            thread: prop_thread.clone(),
            entry: tool_entry.value.seq,
            proposal: proposal.id(),
        };
        let applied = local
            .registry
            .apply_proposed_diff(human.clone(), confirm.clone())
            .await
            .unwrap();
        let note_id = known_note
            .unwrap_or_else(|| NoteId::parse(applied.result["noteId"].as_str().unwrap()).unwrap());
        confirm_handles.push((tool, confirm, note_id));
    }
    // Hard-purge both the created note and the target note, then replay all 4 confirmations.
    let created_prop_note = confirm_handles[0].2.clone();
    purge_note(0xD9, created_prop_note).await;
    purge_note(0xDA, target_note_id).await;
    for (tool, confirm, _) in confirm_handles {
        let replay = local
            .registry
            .apply_proposed_diff(human.clone(), confirm)
            .await;
        assert!(
            matches!(
                replay,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: confirmed {tool} replay after Purge must fail ResourceNotFound, got {:?}",
            replay.err()
        );
    }

    // -------------------------------------------------------------------------
    // 3. `ToolRegistry::call` must sync backfilled `primary_project` into `call.target`
    //    when the caller passes `primary_project: None` on a project-pinned primary grant.
    // -------------------------------------------------------------------------
    box_step(|| async {
    let mut pinned_grants = BTreeMap::new();
    let mut proj_grant = human.auth().spaces()[&proj_only_s.history.space_id].clone();
    proj_grant.project_root = Some(confined_proj_id.clone());
    pinned_grants.insert(proj_only_s.history.space_id.clone(), proj_grant);
    if let Some(inst) = human.auth().instance_space() {
        pinned_grants.insert(inst.clone(), human.auth().spaces()[inst].clone());
    }
    let pinned_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE7; 16]),
            proj_only_s.history.space_id.clone(),
            ChatAudience::Shared,
            pinned_grants,
        )
        .unwrap();
    let backfill_list = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(pinned_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xE7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            },
            "list_abilities",
            json!({}),
        )
        .await
        .expect("list_abilities with project-pinned grant and primary_project: None must succeed via backfilled target");
    assert!(backfill_list.structured_content["items"].is_array());
    let backfill_notes = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(pinned_run_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([0xE7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            },
            "list_notes",
            json!({ "project": format!("{}/confined-only", proj_only_s.slug) }),
        )
        .await
        .expect("list_notes with project-pinned grant and primary_project: None must succeed via backfilled target");
    assert!(backfill_notes.structured_content["items"].is_array());
    })
    .await;

    // -------------------------------------------------------------------------
    // 4. Explicit `space` must override implicit `episode.project_hint` and
    //    `InAppProvider.primary_project` without ScopeMismatch or spurious taint,
    //    while explicit `project` + mismatched `space` still returns ScopeMismatch.
    // -------------------------------------------------------------------------
    box_step(|| async {
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xE8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "name": "shared-space-skill",
                    "scope": { "kind": "space", "space": shared_s.slug },
                    "instructions": "Shared space skill instructions.",
                }),
            )
            .await
            .unwrap();
        let instance_space_id = human
            .auth()
            .instance_space()
            .cloned()
            .expect("instance space");
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xE8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "name": "inst-global-skill",
                    "scope": { "kind": "instance" },
                    "instructions": "Instance skill instructions.",
                }),
            )
            .await
            .unwrap();
        let started = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xE8, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "start_session",
                json!({ "project": personal_proj_handle }),
            )
            .await
            .unwrap();
        let episode_id = started.structured_content["session"]["id"]
            .as_str()
            .unwrap()
            .to_owned();

        // External MCP: explicit `space` overrides `episode.project_hint` cleanly.
        let ext_list_shared = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xE8, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "list_abilities",
                json!({ "space": shared_s.slug, "session": episode_id }),
            )
            .await
            .expect("list_abilities(space, session) must override implicit episode project_hint");
        assert!(
            ext_list_shared.structured_content["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["name"] == json!("shared-space-skill"))
        );
        let ext_get_shared = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xE8, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_ability",
            json!({ "ref": "shared-space-skill", "space": shared_s.slug, "session": episode_id }),
        )
        .await
        .expect("get_ability(ref, space, session) must override implicit episode project_hint");
        assert_eq!(
            ext_get_shared.structured_content["name"],
            json!("shared-space-skill")
        );
        let ext_list_inst = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xE8, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_abilities",
            json!({ "space": instance_space_id.as_str(), "session": episode_id }),
        )
        .await
        .expect(
            "list_abilities(instance_space, session) must override implicit episode project_hint",
        );
        assert!(
            ext_list_inst.structured_content["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["name"] == json!("inst-global-skill"))
        );

        // In-app Personal chat with implicit `primary_project`:
        // - explicit `space: instance_space` succeeds with ZERO taint;
        // - explicit `space: shared_s` succeeds (no ScopeMismatch).
        let chat_run_inst = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xE9; 16]),
                personal_scope.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        let iap_list_inst = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(chat_run_inst.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: Some(personal_proj_ref.clone()),
                    },
                    request_key: CommandKey::from_bytes([
                        0xE9, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "list_abilities",
                json!({ "space": instance_space_id.as_str() }),
            )
            .await
            .expect(
                "in-app list_abilities(space: instance) must override implicit primary_project",
            );
        assert!(
            iap_list_inst.structured_content["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["name"] == json!("inst-global-skill"))
        );
        assert!(
            !chat_run_inst.taint().is_tainted(),
            "pg={pg}: listing Instance Space must not taint an in-app project-attached chat"
        );
        let iap_get_shared = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(chat_run_inst.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: Some(personal_proj_ref.clone()),
                    },
                    request_key: CommandKey::from_bytes([
                        0xE9, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "get_ability",
                json!({ "ref": "shared-space-skill", "space": shared_s.slug }),
            )
            .await
            .expect("in-app get_ability(space: shared) must override implicit primary_project");
        assert_eq!(
            iap_get_shared.structured_content["name"],
            json!("shared-space-skill")
        );
        assert!(
            chat_run_inst.taint().is_tainted(),
            "pg={pg}: reading a foreign Shared Space ability must taint the Personal chat"
        );

        // Static cross-Space incompatibility on `note:<S2>:<id>` with explicit `space` or
        // explicit `project` in `S1` must reject with `ResourceNotFound` and ZERO `S2` taint.
        let shared_skill_ref = iap_get_shared.structured_content["ref"]
            .as_str()
            .expect("shared skill ref")
            .to_owned();
        let chat_run_static = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xE9, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal_scope.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap();
        for (req_b, args) in [
            (
                4u8,
                json!({ "ref": shared_skill_ref, "space": personal_rec.slug }),
            ),
            (
                5u8,
                json!({ "ref": shared_skill_ref, "project": personal_proj_handle }),
            ),
        ] {
            let (err, egress) = *local
                .registry
                .call_tool_with_egress_for_test(
                    McpInvocationContext {
                        account: AccountContext::new(chat_run_static.clone(), budget()),
                        target: EgressTarget::InAppProvider {
                            provider: local.resource.id.clone(),
                            model: local.model.clone(),
                            primary_project: Some(personal_proj_ref.clone()),
                        },
                        request_key: CommandKey::from_bytes([
                            0xE9, req_b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    "get_ability",
                    args,
                )
                .await
                .err()
                .expect("incompatible explicit space/project with note:<S2>:<id> must fail");
            assert_eq!(err, PortError::Domain(DomainError::ResourceNotFound));
            assert!(
                !chat_run_static.taint().is_tainted() && egress.is_empty(),
                "pg={pg}: static mismatch on note:<S2>:<id> must not taint or emit S2 egress, got {egress:?}"
            );
        }

        // Runtime-injected `chat_episode` whose `project_hint == primary_project` must keep
        // `project_is_implicit_default = true`, allowing unscoped `get_ability(note:<S2>:<id>)`
        // for a Space-level ability in `S2`.
        let parsed_episode_id = notarium_core::ids::EpisodeId::parse(&episode_id).unwrap();
        let chat_run_with_ep = human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xE9, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal_scope.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap()
            .with_chat_episode(parsed_episode_id);
        let iap_ep_cross_space = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(chat_run_with_ep, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: Some(personal_proj_ref.clone()),
                    },
                    request_key: CommandKey::from_bytes([
                        0xE9, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "get_ability",
                json!({ "ref": shared_skill_ref, "session": episode_id }),
            )
            .await
            .expect("runtime-injected chat_episode matching primary_project must allow cross-Space Space-level note:<S2>:<id>");
        assert_eq!(
            iap_ep_cross_space.structured_content["name"],
            json!("shared-space-skill")
        );

        // Explicit mismatched `project` + `space` MUST still return ScopeMismatch.
        let explicit_mismatch = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xE9, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "list_abilities",
                json!({ "project": shared_proj_handle, "space": personal_rec.slug }),
            )
            .await;
        assert!(matches!(
            explicit_mismatch,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::ScopeMismatch
        ));
    })
    .await;

    // -------------------------------------------------------------------------
    // 5. `ChatService` interactive entry points (`start`, `enqueue_input`,
    //    `stop`, `redact_chat_entry`) reject `InAppProvider` and
    //    `ProposalHumanAccess::ReadOnly` via `live_account`, and DirectHuman
    //    cannot construct `InAppProvider`.
    // -------------------------------------------------------------------------
    box_step(|| async {
    let _ = confined_proj_ref;
    let chat_iap_scope = InAppProviderScope {
        provider: local.resource.id.clone(),
        model: local.model.clone(),
        primary_space: personal_scope.scope().space_id.clone(),
        primary_project: None,
        primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    };
    let chat_iap_grants = BTreeMap::from([(
        personal_scope.scope().space_id.clone(),
        ProviderSpaceGrant {
            read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
            project_root: None,
        },
    )]);
    assert_eq!(
        human
            .auth()
            .for_in_app_provider(chat_iap_scope.clone(), chat_iap_grants.clone())
            .unwrap_err(),
        DomainError::validation(ValidationReason::InvalidAuthority)
    );
    let iap_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xCF; 16]),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(chat_iap_scope, chat_iap_grants)
        .unwrap();
    let proposal_ro_auth = EngineAuthContext::for_proposal_human(
        human.auth(),
        VerifiedHuman::attest(
            human.auth().principal().clone(),
            human.auth().grant().clone(),
            human.auth().spaces().clone(),
            false,
        )
        .with_human_management(true)
        .with_credential(human.auth().credential().cloned().expect("credential")),
        ProposalHumanAccess::ReadOnly,
    )
    .unwrap();
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    for (idx, restricted) in [iap_run_auth, proposal_ro_auth].into_iter().enumerate() {
        let tag = 0xD0 + (idx as u8);
        let start_res = supervisor
            .start(
                AccountContext::new(restricted.clone(), budget()),
                notarium_agents::chats::StartChatRun {
                    scope: personal_scope.scope().clone(),
                    thread: prop_thread.clone(),
                    expected_leaf: notarium_core::ids::ThreadEntrySeq::new(1).unwrap(),
                    options: ChatRunOptions::default(),
                },
            )
            .await;
        assert!(
            matches!(start_res, Err(PortError::Domain(DomainError::AccessDenied))),
            "pg={pg}: AgentRunSupervisor::start must reject restricted auth via live_account, got {start_res:?}"
        );
        let submit_res = supervisor
            .enqueue_input(
                AccountContext::new(restricted.clone(), budget()),
                SubmitUserChatInput {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: human.auth().principal().clone(),
                        key: CommandKey::from_bytes([
                            tag, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([tag; 32]),
                    },
                    thread: prop_thread.clone(),
                    id: PendingInputId::from_bytes([
                        tag, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    expected_leaf: notarium_core::ids::ThreadEntrySeq::new(1).unwrap(),
                    body: "blocked".into(),
                    mentions_agent: false,
                },
                ChatRunOptions::default(),
            )
            .await;
        assert!(
            matches!(
                submit_res,
                Err(PortError::Domain(DomainError::AccessDenied))
            ),
            "pg={pg}: AgentRunSupervisor::enqueue_input must reject restricted auth via live_account, got {:?}",
            submit_res.err()
        );
        let stop_res = supervisor
            .stop(
                AccountContext::new(restricted.clone(), budget()),
                personal_scope.scope().clone(),
                prop_thread.clone(),
                AgentRunId::from_bytes([tag; 16]),
            )
            .await;
        assert!(
            matches!(stop_res, Err(PortError::Domain(DomainError::AccessDenied))),
            "pg={pg}: AgentRunSupervisor::stop must reject restricted auth, got {:?}",
            stop_res.err()
        );
        let redact_res = supervisor
            .redact_chat_entry(
                AccountContext::new(restricted, budget()),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: human.auth().principal().clone(),
                        key: CommandKey::from_bytes([
                            tag, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([tag; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: RedactChatEntry {
                        thread: prop_thread.clone(),
                        entry: notarium_core::ids::ThreadEntrySeq::new(1).unwrap(),
                        expected_thread_revision: RevisionId::from_bytes([0xD0; 16]),
                    },
                },
            )
            .await;
        assert!(
            matches!(
                redact_res,
                Err(PortError::Domain(DomainError::AccessDenied))
            ),
            "pg={pg}: AgentRunSupervisor::redact_chat_entry must reject restricted auth via live_account, got {redact_res:?}"
        );
    }
    supervisor.shutdown();
    })
    .await;

    // -------------------------------------------------------------------------
    // 6. `organize/links` replay after target reclassification to `EncryptedNote`
    //    must fail closed (`ResourceNotFound`) even when the historical revision
    //    remains `UserDoc`.
    // -------------------------------------------------------------------------
    let link_tool_entry = box_step(|| async {
    let link_src_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEA, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_note",
            json!({
                "project": personal_proj_handle,
                "title": "Link Source",
                "body": "Source body.\n",
            }),
        )
        .await
        .unwrap();
    let link_src_id = link_src_res.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let link_dst_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEA, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_note",
            json!({
                "project": personal_proj_handle,
                "title": "Link Target",
                "body": "Target body.\n",
            }),
        )
        .await
        .unwrap();
    let link_dst_id = link_dst_res.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let link_key = CommandKey::from_bytes([0xEA, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: link_key.clone(),
            },
            "link",
            json!({
                "from": link_src_id,
                "to": link_dst_id,
                "relation": "references",
            }),
        )
        .await
        .unwrap();
    // Also prepare a Personal-chat `link` proposal targeting `link_dst_id` BEFORE it is
    // reclassified to `EncryptedNote`, so `confirm_proposed_diff` directly exercises
    // `organize/links/proposal.rs::authorize_confirmed_link`'s `current_class()` check.
    let link_call_key = CommandKey::from_bytes([0xEA, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let link_args = json!({
        "from": link_src_id,
        "to": link_dst_id,
        "relation": "relates-to",
    });
    let link_model = fixture
        .canonical
        .append_chat(
            prop_run_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEA, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xEA; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: prop_thread.clone(),
                    parent: leaf,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Proposing link".into()),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(link_call_key.as_str().into()).unwrap(),
                        name: "link".into(),
                        arguments: link_args.as_object().unwrap().clone().into_iter().collect(),
                    }],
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
        .unwrap();
    let link_prop_prep = local
        .registry
        .call_personal_tool(
            McpInvocationContext {
                account: AccountContext::new(prop_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: link_call_key.clone(),
            },
            PersonalToolInvocation {
                source: personal_scope.scope().clone(),
                thread: prop_thread.clone(),
                leaf: link_model.value.seq,
                owner: human.clone(),
            },
            "link",
            link_args,
        )
        .await
        .unwrap();
    let link_proposal = link_prop_prep
        .proposal()
        .expect("tainted personal-chat link must yield proposal");
    let link_tool_entry = fixture
        .canonical
        .append_chat(
            prop_run_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEA, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xEB; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: prop_thread.clone(),
                    parent: link_model.value.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: link_call_key,
                    },
                    body: ChatInputBody::Text(link_prop_prep.content[0].text.clone()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(link_prop_prep.egress.clone()),
                    interruption: None,
                    proposed_diff: Some(link_proposal.envelope().to_owned()),
                    proposed_effect: Some(link_proposal.effect()),
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            },
        )
        .await
        .unwrap();
    let _ = link_tool_entry.value.seq;
    // Flip current head class to `encrypted-note` while the historical revision stays `user-doc`.
    let flipped = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE note_heads SET doc_class='encrypted-note' WHERE space_id='{}' AND note_id='{}'",
            personal_scope.scope().space_id.as_str(),
            link_dst_id,
        ))
        .await
        .unwrap();
    assert_eq!(flipped, 1);
    let link_confirm_after_encrypt = local
        .registry
        .apply_proposed_diff(
            human.clone(),
            ConfirmProposedDiff {
                source: personal_scope.scope().clone(),
                thread: prop_thread.clone(),
                entry: link_tool_entry.value.seq,
                proposal: link_proposal.id(),
            },
        )
        .await;
    assert!(
        matches!(
            link_confirm_after_encrypt,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: confirming link proposal after target reclassifies to EncryptedNote must fail closed in authorize_confirmed_link, got {:?}",
        link_confirm_after_encrypt.err()
    );
    let link_replay_after_encrypt = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: link_key,
            },
            "link",
            json!({
                "from": link_src_id,
                "to": link_dst_id,
                "relation": "references",
            }),
        )
        .await;
    assert!(
        matches!(
            link_replay_after_encrypt,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: replaying link after target reclassifies to EncryptedNote must fail closed, got {:?}",
        link_replay_after_encrypt.err()
    );
    link_tool_entry
    })
    .await;

    // 6b. `DocClass::Profile` write-ceiling & reclassification guard in note proposals:
    //     - A tainted `AgentRun` in Personal Space cannot prepare `edit_note`, `delete_note`,
    //       or `rename_note` proposals against a `DocClass::Profile` note (returns `SpaceReadOnly`).
    //     - If a `UserDoc` note targeted by a prepared proposal is later reclassified to
    //       `DocClass::Profile`, both `preview_proposed_diff` and `apply_proposed_diff` reject
    //       with `SpaceReadOnly`.
    box_step(|| async {
        let profile_note_id =
            NoteId::from_bytes([0xEA, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEA, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA2; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: profile_note_id.clone(),
                    parent: Some(personal_proj_id.clone()),
                    slug: "owner-profile-guard".into(),
                    class: DocClass::Profile,
                    carrier:
                        "---\nclass: profile\ntitle: Owner Profile\n---\n# Owner Profile\nBio.\n"
                            .into(),
                },
            },
        )
        .await
        .unwrap();
    for (idx, (tool, args)) in [
        (
            "edit_note",
            json!({
                "ref": profile_note_id.as_str(),
                "operation": "replace",
                "content": "# Tampered\n",
            }),
        ),
        ("delete_note", json!({ "ref": profile_note_id.as_str() })),
        (
            "rename_note",
            json!({ "ref": profile_note_id.as_str(), "title": "Renamed Profile" }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let prof_prop_err = local
            .registry
            .call_personal_tool(
                McpInvocationContext {
                    account: AccountContext::new(prop_run_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xEA,
                        0x21 + (idx as u8),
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
                },
                PersonalToolInvocation {
                    source: personal_scope.scope().clone(),
                    thread: prop_thread.clone(),
                    leaf: link_tool_entry.value.seq,
                    owner: human.clone(),
                },
                tool,
                args,
            )
            .await;
        assert!(
            matches!(
                prof_prop_err,
                Err(PortError::Domain(DomainError::SpaceReadOnly))
            ),
            "pg={pg}: tainted {tool} proposal against DocClass::Profile must fail with SpaceReadOnly, got {:?}",
            prof_prop_err.err()
        );
    }
    let reclass_prof_note_id =
        NoteId::from_bytes([0xEA, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEA, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: reclass_prof_note_id.clone(),
                    parent: Some(personal_proj_id.clone()),
                    slug: "reclass-to-profile".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Reclass Target\nOriginal body.\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let prof_edit_call_key =
        CommandKey::from_bytes([0xEA, 0x26, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let prof_edit_args = json!({
        "ref": reclass_prof_note_id.as_str(),
        "operation": "replace",
        "content": "# Reclass Target\nUpdated body.\n",
    });
    let prof_edit_model = fixture
        .canonical
        .append_chat(
            prop_run_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEA, 0x26, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xA6; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: prop_thread.clone(),
                    parent: link_tool_entry.value.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Proposing edit before reclass".into()),
                    tool_calls: vec![ProviderToolCall {
                        id: ProviderToolCallId::new(prof_edit_call_key.as_str().into()).unwrap(),
                        name: "edit_note".into(),
                        arguments: prof_edit_args
                            .as_object()
                            .unwrap()
                            .clone()
                            .into_iter()
                            .collect(),
                    }],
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
        .unwrap();
    let prof_edit_prep = local
        .registry
        .call_personal_tool(
            McpInvocationContext {
                account: AccountContext::new(prop_run_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: prof_edit_call_key.clone(),
            },
            PersonalToolInvocation {
                source: personal_scope.scope().clone(),
                thread: prop_thread.clone(),
                leaf: prof_edit_model.value.seq,
                owner: human.clone(),
            },
            "edit_note",
            prof_edit_args,
        )
        .await
        .unwrap();
    let prof_edit_proposal = prof_edit_prep
        .proposal()
        .expect("tainted edit_note on UserDoc must yield proposal");
    let prof_edit_tool_entry = fixture
        .canonical
        .append_chat(
            prop_run_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEA, 0x26, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xA7; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: prop_thread.clone(),
                    parent: prof_edit_model.value.seq,
                    kind: ChatEntryKind::Tool {
                        call_id: prof_edit_call_key,
                    },
                    body: ChatInputBody::Text(prof_edit_prep.content[0].text.clone()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(prof_edit_prep.egress.clone()),
                    interruption: None,
                    proposed_diff: Some(prof_edit_proposal.envelope().to_owned()),
                    proposed_effect: Some(prof_edit_proposal.effect()),
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            },
        )
        .await
        .unwrap();
    let prof_confirm_req = ConfirmProposedDiff {
        source: personal_scope.scope().clone(),
        thread: prop_thread.clone(),
        entry: prof_edit_tool_entry.value.seq,
        proposal: prof_edit_proposal.id(),
    };
    local
        .registry
        .preview_proposed_diff(human.clone(), prof_confirm_req.clone())
        .await
        .expect("preview must succeed while target note is still UserDoc");
    let flipped_prof = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE note_heads SET doc_class='profile' WHERE space_id='{}' AND note_id='{}'",
            personal_scope.scope().space_id.as_str(),
            reclass_prof_note_id.as_str(),
        ))
        .await
        .unwrap();
    assert_eq!(flipped_prof, 1);
    let prof_preview_after = local
        .registry
        .preview_proposed_diff(human.clone(), prof_confirm_req.clone())
        .await;
    assert!(
        matches!(
            prof_preview_after,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: preview_proposed_diff after reclassification to Profile must fail with SpaceReadOnly, got {:?}",
        prof_preview_after.err()
    );
    let prof_apply_after = local
        .registry
        .apply_proposed_diff(human.clone(), prof_confirm_req)
        .await;
    assert!(
        matches!(
            prof_apply_after,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: apply_proposed_diff after reclassification to Profile must fail with SpaceReadOnly, got {:?}",
        prof_apply_after.err()
    );
    })
    .await;

    // -------------------------------------------------------------------------
    // 7. Post-7-day-TTL (`mcp_dedup` expired) `create_note` and `create_ability`
    //    replays after Hard-Purge must still fail closed (`ResourceNotFound`).
    // -------------------------------------------------------------------------
    let ttl_note_key = CommandKey::from_bytes([0xEB, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let ttl_note_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: ttl_note_key.clone(),
            },
            "create_note",
            json!({
                "project": personal_proj_handle,
                "title": "Purged TTL Note",
                "body": "Ephemeral secret.\n",
            }),
        )
        .await
        .unwrap();
    let ttl_note_id =
        NoteId::parse_v1(ttl_note_res.structured_content["noteId"].as_str().unwrap()).unwrap();
    let ttl_ab_key = CommandKey::from_bytes([0xEB, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let ttl_ab_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: ttl_ab_key.clone(),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "purged-ttl-skill",
                "scope": { "kind": "space", "space": personal_rec.slug },
                "instructions": "Ephemeral skill.\n",
            }),
        )
        .await
        .unwrap();
    let ttl_ab_note_id =
        NoteId::parse_v1(ttl_ab_res.structured_content["noteId"].as_str().unwrap()).unwrap();
    for (idx, purge_id) in [&ttl_note_id, &ttl_ab_note_id].into_iter().enumerate() {
        fixture
            .canonical
            .delete_note(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: human.auth().principal().clone(),
                        key: CommandKey::from_bytes([
                            0xEB,
                            0x10 + (idx as u8),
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
                        hash: ContentDigest::from_bytes([0xEB + (idx as u8); 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: purge_id.clone(),
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .unwrap();
    }
    // Simulate >7-day `mcp_dedup` TTL expiration while canonical `command_receipts` remains intact.
    fixture
        .storage
        .observer
        .execute("DELETE FROM mcp_dedup")
        .await;
    let ttl_note_replay = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: ttl_note_key,
            },
            "create_note",
            json!({
                "project": personal_proj_handle,
                "title": "Purged TTL Note",
                "body": "Ephemeral secret.\n",
            }),
        )
        .await;
    assert!(
        matches!(
            ttl_note_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: post-TTL create_note replay after Hard-Purge must fail closed, got {:?}",
        ttl_note_replay.err()
    );
    let ttl_ab_replay = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: ttl_ab_key,
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "purged-ttl-skill",
                "scope": { "kind": "space", "space": personal_rec.slug },
                "instructions": "Ephemeral skill.\n",
            }),
        )
        .await;
    assert!(
        matches!(
            ttl_ab_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: post-TTL create_ability replay after Hard-Purge must fail closed, got {:?}",
        ttl_ab_replay.err()
    );

    // -------------------------------------------------------------------------
    // 8. Explicit `space` cleanly overrides `ProjectUnavailable` episode hints,
    //    shows all projects in `view: "authoring"`, and allows `use_role` to
    //    bind a cross-Space role by clearing the old `project_hint` (while
    //    preserving `already_active` fast path when unchanged).
    // -------------------------------------------------------------------------
    let shared_role_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "role",
                "name": "shared-space-role",
                "scope": { "kind": "space", "space": shared_s.slug },
                "instructions": "Shared space role instructions.",
            }),
        )
        .await
        .unwrap();
    let shared_role_ref = shared_role_created.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let shared_role_note_id = shared_role_created.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let shared_proj2_id = FolderId::from_bytes([0xEC, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared_s.history.clone(),
            active_epoch: shared_rec.active_epoch,
            folder_id: shared_proj2_id,
            parent: None,
            slug: "shared-proj-2".into(),
            display_name: "Shared Proj 2".into(),
            is_project: true,
            project_slug: Some("shared-proj-2".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let shared_proj2_handle = format!("{}/shared-proj-2", shared_s.slug);
    for (idx, (proj_h, skill_name)) in [
        (shared_proj_handle.as_str(), "shared-p1-skill"),
        (shared_proj2_handle.as_str(), "shared-p2-skill"),
    ]
    .into_iter()
    .enumerate()
    {
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC,
                        3 + (idx as u8),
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
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "name": skill_name,
                    "scope": { "kind": "project", "project": proj_h },
                    "instructions": format!("Instructions for {skill_name}."),
                }),
            )
            .await
            .unwrap();
    }
    let ep_shared_hint = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "start_session",
            json!({ "session": { "name": "authoring-space-override" }, "project": shared_proj_handle }),
        )
        .await
        .unwrap()
        .structured_content["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let authoring_list = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_abilities",
            json!({
                "view": "authoring",
                "space": shared_s.slug,
                "session": ep_shared_hint,
            }),
        )
        .await
        .expect("list_abilities(view=authoring, space) must return abilities from all projects");
    let authoring_names: Vec<&str> = authoring_list.structured_content["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["name"].as_str())
        .collect();
    assert!(
        authoring_names.contains(&"shared-p1-skill")
            && authoring_names.contains(&"shared-p2-skill"),
        "pg={pg}: authoring view with explicit space must include all projects, got {authoring_names:?}"
    );

    // Cross-Space `use_role(role, space, session)` clears old incompatible `project_hint`.
    let ep_personal_id = EpisodeId::parse(
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "start_session",
                json!({ "session": { "name": "cross-space-role-override" }, "project": personal_proj_handle }),
            )
            .await
            .unwrap()
            .structured_content["session"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    // Bind `system:research` first, then repeat to confirm `already_active` preserves `project_hint`.
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "use_role",
            json!({ "role": "system:research", "session": ep_personal_id.as_str() }),
        )
        .await
        .unwrap();
    let rev_before_noop = fixture
        .control
        .account(human.clone(), owner_id.clone())
        .await
        .unwrap()
        .revision;
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "use_role",
            json!({ "role": "system:research", "session": ep_personal_id.as_str() }),
        )
        .await
        .unwrap();
    let rev_after_noop = fixture
        .control
        .account(human.clone(), owner_id.clone())
        .await
        .unwrap()
        .revision;
    assert_eq!(
        rev_before_noop, rev_after_noop,
        "pg={pg}: already_active use_role must skip control.update_episode"
    );
    let ep_after_research = fixture
        .control
        .get_episode(human.clone(), ep_personal_id.clone())
        .await
        .unwrap();
    assert_eq!(
        ep_after_research.project_hint,
        Some(personal_proj_ref.clone())
    );

    let cross_role_key =
        CommandKey::from_bytes([0xEC, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    for _ in 0..2 {
        let activated = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: cross_role_key.clone(),
                },
                "use_role",
                json!({
                    "role": "shared-space-role",
                    "space": shared_s.slug,
                    "session": ep_personal_id.as_str(),
                }),
            )
            .await
            .expect(
                "use_role(space) must override cross-Space episode project_hint and replay cleanly",
            );
        assert_eq!(
            activated.structured_content["name"],
            json!("shared-space-role")
        );
    }
    let ep_after_cross = fixture
        .control
        .get_episode(human.clone(), ep_personal_id)
        .await
        .unwrap();
    assert_eq!(
        ep_after_cross.project_hint, None,
        "pg={pg}: cross-Space use_role with explicit space must clear incompatible project_hint"
    );
    assert!(ep_after_cross.active_role.is_some());

    // Episode with `ProjectUnavailable` hint still succeeds when explicit `space` is provided.
    let tmp_proj_id = FolderId::from_bytes([0xEC, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let (_, tmp_proj_rev, _) = fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal_scope.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: tmp_proj_id.clone(),
            parent: None,
            slug: "ephemeral-proj".into(),
            display_name: "Ephemeral Proj".into(),
            is_project: true,
            project_slug: Some("ephemeral-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let ep_unavail_id = EpisodeId::parse(
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "start_session",
                json!({
                    "session": { "name": "unavail-hint-ep" },
                    "project": format!("{}/ephemeral-proj", personal_rec.slug),
                }),
            )
            .await
            .unwrap()
            .structured_content["session"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    fixture
        .canonical
        .set_folder_lifecycle(
            personal_scope.scope(),
            personal_rec.active_epoch,
            &tmp_proj_id,
            &tmp_proj_rev,
            notarium_core::model::Lifecycle::Trashed,
            &owner_id,
            None,
        )
        .await
        .unwrap();
    let list_over_unavail = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "list_abilities",
            json!({ "space": shared_s.slug, "session": ep_unavail_id.as_str() }),
        )
        .await
        .expect("explicit space must override ProjectUnavailable episode hint in list_abilities");
    assert!(
        list_over_unavail.structured_content["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == json!("shared-space-role"))
    );
    let role_over_unavail = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "use_role",
            json!({
                "role": "shared-space-role",
                "space": shared_s.slug,
                "session": ep_unavail_id.as_str(),
            }),
        )
        .await
        .expect("explicit space must override ProjectUnavailable episode hint in use_role");
    assert_eq!(
        role_over_unavail.structured_content["name"],
        json!("shared-space-role")
    );

    // Space-narrowed PAT (two Shared Spaces, excluding Personal Space) attempting
    // `use_role(space: proj_only_s)` on an episode bound to `shared_s/shared_proj` tries to
    // clear `project_hint` -> `None`, which must fail BEFORE journaling `RoleBindPlan` into `mcp_dedup`.
    let owner_whoami = fixture.control.whoami(human.clone()).await.unwrap();
    let shared_only_pat = fixture
        .control
        .create_pat(
            human.clone(),
            CreatePat {
                name: "shared-only-role-check".into(),
                scope: BearerScope::Write,
                ability_write: true,
                selected_spaces: Some(vec![
                    shared_s.history.space_id.clone(),
                    proj_only_s.history.space_id.clone(),
                ]),
                expires_at_ms: None,
                expected: owner_whoami.account_revision,
            },
        )
        .await
        .unwrap()
        .value;
    let shared_only_auth = fixture
        .control
        .resolve(support::evidence(
            AuthEvidenceKind::Pat,
            shared_only_pat.token.expose(),
        ))
        .await
        .unwrap();
    let shared_only_acc = AccountContext::new(shared_only_auth.clone(), budget());
    // Narrowed PATs must reject named sessions (`ResourceNotFound`) while still
    // allowing unnamed project-scoped sessions.
    let narrowed_named_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: shared_only_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "start_session",
            json!({
                "session": { "name": "shared-only-proj-ep" },
                "project": shared_proj_handle,
            }),
        )
        .await;
    assert!(
        matches!(
            narrowed_named_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "Space-narrowed PAT must reject named start_session with ResourceNotFound, got {:?}",
        narrowed_named_err.err()
    );
    let shared_proj_ep_id = EpisodeId::parse(
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: shared_only_acc.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "start_session",
                json!({
                    "project": shared_proj_handle,
                }),
            )
            .await
            .unwrap()
            .structured_content["session"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let clear_reject_key =
        CommandKey::from_bytes([0xEC, 22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let clear_reject_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: shared_only_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: clear_reject_key.clone(),
            },
            "use_role",
            json!({
                "role": "system:research",
                "space": proj_only_s.slug,
                "session": shared_proj_ep_id.as_str(),
            }),
        )
        .await;
    assert!(
        matches!(
            clear_reject_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: space-narrowed PAT without Personal Space must not clear project_hint on use_role, got {:?}",
        clear_reject_err.err()
    );
    // Reusing `clear_reject_key` with different arguments under the SAME `shared_only_acc`
    // (same `GrantId` / `mcp_dedup` actor) must succeed rather than failing with
    // `IdempotencyKeyReused`, proving the rejected attempt never poisoned `mcp_dedup`.
    let clean_reuse = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: shared_only_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: clear_reject_key,
            },
            "use_role",
            json!({
                "role": "shared-space-role",
                "project": shared_proj_handle,
                "session": shared_proj_ep_id.as_str(),
            }),
        )
        .await
        .expect("rejected space-narrowed use_role must NOT poison mcp_dedup with RoleBindPlan");
    assert_eq!(
        clean_reuse.structured_content["name"],
        json!("shared-space-role")
    );

    // Pre-journal mute-scope authorization in `edit_ability(muted: true)`: a space-narrowed
    // PAT with `ability_write: true` must fail with `AbilityWriteForbidden` (not
    // `RevisionConflict` on stale `versionToken`) and must NOT journal `EditAbilityPlan`
    // into `mcp_dedup` (only the pre-handler `"invocation"` digest row `safe_result = 'true'`
    // may be recorded).
    let edit_inv_before = fixture
        .storage
        .observer
        .count(
            "SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_ability' AND safe_result='true'",
        )
        .await;
    let edit_plan_before = fixture
        .storage
        .observer
        .count(
            "SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_ability' AND safe_result<>'true'",
        )
        .await;
    let mute_reject_key =
        CommandKey::from_bytes([0xEC, 23, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let mute_reject_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: shared_only_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: mute_reject_key.clone(),
            },
            "edit_ability",
            json!({
                "ref": "system:research",
                "muted": true,
                "versionToken": "rev_00000000000000000000000000000000",
            }),
        )
        .await;
    assert!(
        matches!(
            mute_reject_err,
            Err(PortError::Domain(DomainError::AbilityWriteForbidden))
        ),
        "pg={pg}: space-narrowed PAT muting system ability must fail with AbilityWriteForbidden before versionToken/dedup, got {:?}",
        mute_reject_err.err()
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_ability' AND safe_result='true'")
            .await,
        edit_inv_before + 1,
        "pg={pg}: write tool invocation reservation row must be visible to the mcp_dedup query"
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_ability' AND safe_result<>'true'")
            .await,
        edit_plan_before,
        "pg={pg}: rejected edit_ability mute must NOT journal EditAbilityPlan into mcp_dedup"
    );
    // Confirm the same SQL predicate positively detects a committed `EditAbilityPlan` row.
    let valid_edit = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: shared_only_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 23, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "edit_ability",
            json!({
                "ref": shared_role_ref,
                "description": "Updated after rejected mute",
            }),
        )
        .await
        .expect("authorized edit_ability under shared_only_acc must succeed");
    assert_eq!(
        valid_edit.structured_content["description"],
        json!("Updated after rejected mute")
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_ability' AND safe_result<>'true'")
            .await,
        edit_plan_before + 1,
        "pg={pg}: authorized edit_ability must journal exactly 1 EditAbilityPlan row"
    );

    // Project-pinned `ExternalMcp` callers:
    // (a) `create_ability(scope: { kind: "space" })` fails with `ResourceNotFound` BEFORE
    //     journaling `CreateAbilityPlan` into `mcp_dedup`.
    // (b) `recent_activity` never discloses Space-wide `cursor`, `resyncRequired`, or
    //     hidden sibling-project `truncated`, and rejects `ra1:` cursors with `InvalidQuery`.
    let shared_proj_ref = FolderRef {
        space_id: shared_s.history.space_id.clone(),
        folder_id: shared_proj_id.clone(),
    };
    let pinned_ext_auth = shared_only_auth
        .restrict_to_project(&shared_proj_ref)
        .unwrap();
    let pinned_ext_acc = AccountContext::new(pinned_ext_auth, budget());
    let create_inv_before = fixture
        .storage
        .observer
        .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_ability' AND safe_result='true'")
        .await;
    let create_plan_before = fixture
        .storage
        .observer
        .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_ability' AND safe_result<>'true'")
        .await;
    let pinned_create_key =
        CommandKey::from_bytes([0xEC, 24, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let pinned_create_args = json!({
        "kind": "role",
        "name": "pinned-space-blocked-role",
        "scope": { "kind": "space", "space": shared_s.slug },
        "instructions": "Must fail before journaling.",
    });
    let pinned_create_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: pinned_ext_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: pinned_create_key.clone(),
            },
            "create_ability",
            pinned_create_args.clone(),
        )
        .await;
    assert!(
        matches!(
            pinned_create_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: project-pinned create_ability(scope: space) must fail with ResourceNotFound, got {:?}",
        pinned_create_err.err()
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_ability' AND safe_result='true'")
            .await,
        create_inv_before + 1,
        "pg={pg}: write tool invocation reservation row must be visible for create_ability"
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_ability' AND safe_result<>'true'")
            .await,
        create_plan_before,
        "pg={pg}: rejected project-pinned create_ability(scope: space) must NOT journal CreateAbilityPlan into mcp_dedup"
    );
    // Retrying the EXACT SAME `pinned_create_key` and arguments under unpinned `shared_only_acc`
    // (same PAT `GrantId`) must succeed fresh and journal `CreateAbilityPlan` once.
    let pinned_create_retry = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: shared_only_acc,
                target: EgressTarget::ExternalMcp,
                request_key: pinned_create_key,
            },
            "create_ability",
            pinned_create_args,
        )
        .await
        .expect(
            "unpinned retry with same key and args must succeed cleanly without poisoned CreateAbilityPlan",
        );
    assert_eq!(
        pinned_create_retry.structured_content["name"],
        json!("pinned-space-blocked-role")
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_ability' AND safe_result<>'true'")
            .await,
        create_plan_before + 1,
        "pg={pg}: unpinned create_ability must journal exactly 1 CreateAbilityPlan row"
    );

    // Project-pinned `start_session` must omit Space-wide `project.index.cut`,
    // whereas unpinned `start_session` includes it.
    let unpinned_start = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "start_session",
            json!({
                "session": { "name": "unpinned-cut-visibility" },
                "project": shared_proj_handle,
            }),
        )
        .await
        .unwrap();
    assert!(
        unpinned_start.structured_content["project"]["index"]["cut"].is_number(),
        "pg={pg}: unpinned start_session must include project.index.cut, got {}",
        unpinned_start.structured_content
    );
    let pinned_start = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: pinned_ext_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "start_session",
            json!({
                "project": shared_proj_handle,
            }),
        )
        .await
        .unwrap();
    assert!(
        pinned_start.structured_content["project"]["index"]
            .get("cut")
            .is_none(),
        "pg={pg}: project-pinned start_session must omit Space-wide project.index.cut, got {}",
        pinned_start.structured_content
    );
    assert!(
        pinned_start.structured_content["project"]["index"]["noteCount"].is_number(),
        "pg={pg}: project-pinned start_session must still populate project.index.noteCount, got {}",
        pinned_start.structured_content
    );

    // Project-pinned callers must not execute `rename_project` (neither via MCP nor
    // via direct canonical `rename_project`), closing the sibling-slug `PathConflict` oracle.
    for (idx, target_slug) in ["shared-proj-2", "unused-pinned-slug"]
        .into_iter()
        .enumerate()
    {
        let pinned_rename_err = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: pinned_ext_acc.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC,
                        27,
                        3 + (idx as u8),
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
                },
                "rename_project",
                json!({
                    "project": shared_proj_handle,
                    "slug": target_slug,
                }),
            )
            .await;
        assert!(
            matches!(
                pinned_rename_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: project-pinned MCP rename_project({target_slug}) must return ResourceNotFound without leaking sibling slugs, got {:?}",
            pinned_rename_err.err()
        );
    }
    let pinned_shared_ctx = SpaceContext::new(
        pinned_ext_acc.auth().clone(),
        shared_s.history.clone(),
        budget(),
    )
    .unwrap();
    let direct_pinned_rename = fixture
        .canonical
        .rename_project(
            pinned_shared_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: shared_s.history.clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEC, 27, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    hash: ContentDigest::from_bytes([0xE7; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::RenameProject {
                    folder: shared_proj_id.clone(),
                    project_slug: Some("shared-proj-2".into()),
                    display_name: None,
                },
            },
        )
        .await;
    assert!(
        matches!(
            direct_pinned_rename,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: direct canonical rename_project must reject project-pinned caller with ResourceNotFound, got {:?}",
        direct_pinned_rename.err()
    );

    // Content edit or deletion targeting a built-in system ability must fail with
    // `AbilityWriteForbidden` BEFORE `versionToken` checking (never `RevisionConflict`).
    let sys_edit_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "edit_ability",
            json!({
                "ref": "system:research",
                "instructions": "blocked edit",
                "versionToken": "rev_00000000000000000000000000000000",
            }),
        )
        .await;
    assert!(
        matches!(
            sys_edit_err,
            Err(PortError::Domain(DomainError::AbilityWriteForbidden))
        ),
        "pg={pg}: edit_ability on system ability with stale versionToken must return AbilityWriteForbidden, got {:?}",
        sys_edit_err.err()
    );
    let sys_delete_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "delete_ability",
            json!({
                "ref": "system:research",
            }),
        )
        .await;
    assert!(
        matches!(
            sys_delete_err,
            Err(PortError::Domain(DomainError::AbilityWriteForbidden))
        ),
        "pg={pg}: delete_ability on system ability must return AbilityWriteForbidden, got {:?}",
        sys_delete_err.err()
    );

    // Pre-journal write-lock & subtree checks (zero plan rows added to `mcp_dedup` on rejection):
    // (a) Write-locked `.abilities/` in `shared_s`: `edit_ability` with stale `versionToken`
    //     fails with `SpaceReadOnly` (before `RevisionConflict` and before journaling
    //     `EditAbilityPlan`), and `create_ability` fails with `SpaceReadOnly` before journaling
    //     `CreateAbilityPlan`.
    // (b) Write-locked descendant folder under `parent-f/locked-child`: `rename_folder` on
    //     `parent-f`, `create_note` targeting `parent-f/locked-child`, and `move_note` targeting
    //     `team-proj/parent-f/locked-child` all fail with `SpaceReadOnly` without journaling plans.
    box_step(|| async {
        let shared_owner_ctx =
            SpaceContext::new(human.auth().clone(), shared_s.history.clone(), budget()).unwrap();
    let shared_abilities_dir = fixture
        .canonical
        .resolve_folder_path(shared_owner_ctx.clone(), None, ".abilities".into())
        .await
        .unwrap()
        .expect("shared_s/.abilities exists")
        .reference
        .folder_id;
    fixture
        .canonical
        .set_folder_write_lock(shared_owner_ctx.clone(), shared_abilities_dir.clone(), true)
        .await
        .unwrap();
    let locked_edit_plans_before = fixture
        .storage
        .observer
        .count(
            "SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_ability' AND safe_result<>'true'",
        )
        .await;
    let locked_edit_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "edit_ability",
            json!({
                "ref": shared_role_ref,
                "instructions": "Blocked by write lock",
                "versionToken": "rev_00000000000000000000000000000000",
            }),
        )
        .await;
    assert!(
        matches!(
            locked_edit_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: edit_ability on write-locked ability with stale versionToken must return SpaceReadOnly, got {:?}",
        locked_edit_err.err()
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_ability' AND safe_result<>'true'")
            .await,
        locked_edit_plans_before,
        "pg={pg}: write-locked edit_ability must NOT journal EditAbilityPlan"
    );
    let locked_create_ab_plans_before = fixture
        .storage
        .observer
        .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_ability' AND safe_result<>'true'")
        .await;
    let locked_create_ab_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "locked-dir-skill",
                "scope": { "kind": "space", "space": shared_s.slug },
                "instructions": "Blocked by locked .abilities.",
            }),
        )
        .await;
    assert!(
        matches!(
            locked_create_ab_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: create_ability into write-locked .abilities must fail with SpaceReadOnly, got {:?}",
        locked_create_ab_err.err()
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_ability' AND safe_result<>'true'")
            .await,
        locked_create_ab_plans_before,
        "pg={pg}: write-locked create_ability must NOT journal CreateAbilityPlan"
    );
    fixture
        .canonical
        .set_folder_write_lock(shared_owner_ctx.clone(), shared_abilities_dir, false)
        .await
        .unwrap();

    let lock_parent_id =
        FolderId::from_bytes([0xEC, 27, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let lock_child_id = FolderId::from_bytes([0xEC, 27, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let shared_live_epoch = fixture
        .canonical
        .read_space(&shared_s.history.space_id)
        .await
        .unwrap()
        .active_epoch;
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared_s.history.clone(),
            active_epoch: shared_live_epoch,
            folder_id: lock_parent_id.clone(),
            parent: Some(shared_proj_id.clone()),
            slug: "lock-parent".into(),
            display_name: "Lock Parent".into(),
            is_project: false,
            project_slug: None,
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared_s.history.clone(),
            active_epoch: shared_live_epoch,
            folder_id: lock_child_id.clone(),
            parent: Some(lock_parent_id),
            slug: "locked-child".into(),
            display_name: "Locked Child".into(),
            is_project: false,
            project_slug: None,
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .set_folder_write_lock(shared_owner_ctx.clone(), lock_child_id.clone(), true)
        .await
        .unwrap();
    let rename_f_plans_before = fixture
        .storage
        .observer
        .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='rename_folder' AND safe_result<>'true'")
        .await;
    let rename_f_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "rename_folder",
            json!({
                "project": shared_proj_handle,
                "folder": "lock-parent",
                "name": "lock-parent-renamed",
            }),
        )
        .await;
    assert!(
        matches!(
            rename_f_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: rename_folder with write-locked descendant must return SpaceReadOnly, got {:?}",
        rename_f_err.err()
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='rename_folder' AND safe_result<>'true'")
            .await,
        rename_f_plans_before,
        "pg={pg}: rejected rename_folder with locked subtree must NOT journal folder-route"
    );
    let create_n_plans_before = fixture
        .storage
        .observer
        .count(
            "SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_note' AND safe_result<>'true'",
        )
        .await;
    let create_locked_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_note",
            json!({
                "project": shared_proj_handle,
                "path": "lock-parent/locked-child/nested",
                "title": "Blocked In Locked Subfolder",
                "body": "Body.\n",
            }),
        )
        .await;
    assert!(
        matches!(
            create_locked_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: create_note under write-locked subfolder must fail with SpaceReadOnly, got {:?}",
        create_locked_err.err()
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_note' AND safe_result<>'true'")
            .await,
        create_n_plans_before,
        "pg={pg}: rejected create_note under write-locked subfolder must NOT journal create_project"
    );
    let movable_note = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_note",
            json!({
                "project": shared_proj_handle,
                "title": "Movable Into Locked Guard",
                "body": "Body.\n",
            }),
        )
        .await
        .unwrap();
    let movable_note_id = movable_note.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let move_n_plans_before = fixture
        .storage
        .observer
        .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='move_note' AND safe_result<>'true'")
        .await;
    let move_locked_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 27, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "move_note",
            json!({
                "ref": movable_note_id,
                "toFolder": "team-proj/lock-parent/locked-child/deep",
            }),
        )
        .await;
    assert!(
        matches!(
            move_locked_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: move_note into write-locked subfolder must fail with SpaceReadOnly, got {:?}",
        move_locked_err.err()
    );
    assert_eq!(
        fixture
            .storage
            .observer
            .count(
                "SELECT COUNT(*) FROM mcp_dedup WHERE operation='move_note' AND safe_result<>'true'"
            )
            .await,
        move_n_plans_before,
        "pg={pg}: rejected move_note into write-locked subfolder must NOT journal note_route"
    );
    fixture
        .canonical
        .set_folder_write_lock(shared_owner_ctx.clone(), lock_child_id, false)
        .await
        .unwrap();
    })
    .await;

    // `runtime_abilities::interactive` must fail closed with `ResourceNotFound` inside
    // `runtime_abilities.rs` itself (not only via live `ControlService::get_episode`
    // diagnostics) when:
    // (a) the pinned note-backed role's live tip revision drifts from `episode.active_role`
    //     even if `get_episode` returned a pre-edit episode snapshot without `RoleUnavailable`;
    // (b) `note_heads.doc_class` is reclassified out of `DocClass::Skill` to `user-doc`
    //     (which remains readable by `rt_run_ctx` and permitted by `rt_sel.policy`) even if
    //     both `get_episode` and `ability_summary` returned stale pre-reclassification state.
    struct StaleEpisodeControl {
        inner: Arc<dyn ControlPort>,
        pinned_episode: Option<AgentEpisode>,
        revalidate_seq: Arc<std::sync::Mutex<std::collections::VecDeque<EngineAuthContext>>>,
    }
    struct RevokingSeqTelemetry {
        inner: Arc<dyn notarium_core::ports::AgentTelemetryPort>,
        revalidate_seq: Arc<std::sync::Mutex<std::collections::VecDeque<EngineAuthContext>>>,
    }
    impl notarium_core::ports::AgentTelemetryPort for RevokingSeqTelemetry {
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
        ) -> PortFuture<'_, ControlCommit<notarium_core::ports::TelemetrySettings>> {
            self.inner.update_telemetry_settings(ctx, request)
        }
        fn begin_agent_call(
            &self,
            ctx: AccountContext,
            request: notarium_core::ports::BeginAgentCall,
        ) -> PortFuture<'_, ()> {
            self.inner.begin_agent_call(ctx, request)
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
            let popped = self
                .revalidate_seq
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front();
            let inner = Arc::clone(&self.inner);
            Box::pin(async move {
                if let Some(fresh) = popped {
                    let check = account
                        .auth()
                        .check_external_read_not_narrowed(&fresh)
                        .and_then(|()| {
                            account.auth().check_external_not_narrowed(
                                &fresh,
                                request.check_writes,
                                request.check_ability_writes,
                            )
                        })
                        .and_then(|()| {
                            if request.require_write_bearer
                                && matches!(
                                    fresh.kind(),
                                    notarium_core::auth::PrincipalKind::Pat
                                        | notarium_core::auth::PrincipalKind::OAuth { .. }
                                )
                                && fresh.bearer_scope() != Some(BearerScope::Write)
                            {
                                Err(DomainError::AccessDenied)
                            } else {
                                Ok(())
                            }
                        })
                        .map_err(PortError::from);
                    if let Err(rev_err) = check {
                        let rejected_finish = notarium_core::ports::FinishAgentCall {
                            call: request.finish.call,
                            outcome: request.rejected_outcome.0,
                            failure: request.rejected_outcome.1,
                            output_bytes: 0,
                            detail: None,
                        };
                        inner
                            .finish_agent_call(maintenance, rejected_finish)
                            .await?;
                        return Ok(Err(rev_err));
                    }
                    if let Some(retrieval) = request.retrieval {
                        inner
                            .record_agent_retrieval(
                                AccountContext::new(fresh, account.budget),
                                retrieval,
                            )
                            .await?;
                    }
                    inner.finish_agent_call(maintenance, request.finish).await?;
                    return Ok(Ok(()));
                }
                inner
                    .finish_external_agent_call(account, maintenance, request)
                    .await
            })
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
        ) -> PortFuture<'_, ControlPage<notarium_core::ports::AgentCallInfo>> {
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
    impl ControlPort for StaleEpisodeControl {
        fn resolve_auth(&self, _: PreAuthContext) -> PortFuture<'_, EngineAuthContext> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn revalidate_auth(&self, ctx: AccountContext) -> PortFuture<'_, EngineAuthContext> {
            if let Some(next) = self
                .revalidate_seq
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
            {
                Box::pin(async move { Ok(next) })
            } else {
                self.inner.revalidate_auth(ctx)
            }
        }
        fn revalidate_chat_viewer(
            &self,
            _: AccountContext,
        ) -> PortFuture<'_, (EngineAuthContext, Option<std::time::Instant>)> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn fence_canonical_effect(
            &self,
            auth: EngineAuthContext,
            scope: SpaceContext,
            effect: CanonicalEffect,
        ) -> PortFuture<'_, SpaceContext> {
            self.inner.fence_canonical_effect(auth, scope, effect)
        }
        fn revalidate_proposal_human(
            &self,
            ctx: AccountContext,
            access: ProposalHumanAccess,
        ) -> PortFuture<'_, EngineAuthContext> {
            if access == ProposalHumanAccess::Write
                && let Some(next) = self
                    .revalidate_seq
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pop_front()
            {
                Box::pin(async move { Ok(next) })
            } else {
                self.inner.revalidate_proposal_human(ctx, access)
            }
        }
        fn whoami(&self, ctx: AccountContext) -> PortFuture<'_, PrincipalInfo> {
            self.inner.whoami(ctx)
        }
        fn list_spaces(
            &self,
            ctx: AccountContext,
            page: ControlPageRequest,
        ) -> PortFuture<'_, ControlPage<AccessibleSpace>> {
            self.inner.list_spaces(ctx, page)
        }
        fn list_projects(
            &self,
            ctx: AccountContext,
            visibility: notarium_core::ports::ProjectVisibility,
            page: ControlPageRequest,
        ) -> PortFuture<'_, ControlPage<ProjectInfo>> {
            self.inner.list_projects(ctx, visibility, page)
        }
        fn create_space(
            &self,
            _: AccountContext,
            _: AccountMutation<CreateSpace>,
        ) -> PortFuture<'_, ControlCommit<AccessibleSpace>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn change_membership(
            &self,
            _: SpaceContext,
            _: MembershipChange,
        ) -> PortFuture<'_, ControlCommit<MembershipResult>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn resume_membership_change(
            &self,
            _: AccountContext,
            _: notarium_core::model::HistoryScope,
            _: MembershipChange,
        ) -> PortFuture<'_, ControlCommit<MembershipResult>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn change_space_lifecycle(
            &self,
            _: SpaceContext,
            _: SpaceLifecycleChange,
        ) -> PortFuture<'_, ControlCommit<AccessibleSpace>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn start_or_resume_episode(
            &self,
            ctx: AccountContext,
            request: AccountMutation<StartEpisode>,
        ) -> PortFuture<'_, ControlCommit<EpisodeStartResult>> {
            self.inner.start_or_resume_episode(ctx, request)
        }
        fn get_episode(
            &self,
            ctx: AccountContext,
            episode: EpisodeId,
        ) -> PortFuture<'_, AgentEpisode> {
            if let Some(pinned) = self.pinned_episode.clone() {
                Box::pin(async move { Ok(pinned) })
            } else {
                self.inner.get_episode(ctx, episode)
            }
        }
        fn get_episode_by_name(
            &self,
            _: AccountContext,
            _: String,
        ) -> PortFuture<'_, Option<AgentEpisode>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn update_episode(
            &self,
            ctx: AccountContext,
            request: AccountMutation<EpisodeMutation>,
        ) -> PortFuture<'_, ControlCommit<AgentEpisode>> {
            self.inner.update_episode(ctx, request)
        }
        fn bootstrap_context(
            &self,
            ctx: AccountContext,
            episode: EpisodeId,
            space: Option<SpaceId>,
            page: ControlPageRequest,
        ) -> PortFuture<'_, BootstrapContext> {
            self.inner.bootstrap_context(ctx, episode, space, page)
        }
        fn ability_mute_filter(
            &self,
            ctx: AccountContext,
        ) -> PortFuture<'_, notarium_core::ports::AbilityMuteFilter> {
            self.inner.ability_mute_filter(ctx)
        }
        fn list_ability_mutes(
            &self,
            ctx: AccountContext,
        ) -> PortFuture<'_, BTreeSet<AbilityIdentity>> {
            self.inner.list_ability_mutes(ctx)
        }
        fn set_ability_mute(
            &self,
            ctx: AccountContext,
            request: AccountMutation<SetAbilityMute>,
        ) -> PortFuture<'_, ControlCommit<SetAbilityMute>> {
            self.inner.set_ability_mute(ctx, request)
        }
        fn narrow_auth_for_provider(
            &self,
            _: AccountContext,
            _: NarrowProviderAuth,
        ) -> PortFuture<'_, EngineAuthContext> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn lookup_mcp_dedup(
            &self,
            ctx: AccountContext,
            key: McpDedupKey,
        ) -> PortFuture<'_, Option<McpDedupHit>> {
            self.inner.lookup_mcp_dedup(ctx, key)
        }
        fn record_mcp_dedup(
            &self,
            ctx: AccountContext,
            record: McpDedupRecord,
        ) -> PortFuture<'_, McpDedupHit> {
            self.inner.record_mcp_dedup(ctx, record)
        }
        fn abort_tentative_mcp_dedup(
            &self,
            ctx: MaintenanceContext,
            owner: PrincipalId,
            actor: String,
            keys: Vec<CommandKey>,
            owner_call: RequestId,
        ) -> PortFuture<'_, ()> {
            self.inner
                .abort_tentative_mcp_dedup(ctx, owner, actor, keys, owner_call)
        }
        fn inspect_memory_target(
            &self,
            ctx: AccountContext,
            target: MemoryTarget,
            category: String,
        ) -> PortFuture<'_, MemoryTargetSnapshot> {
            self.inner.inspect_memory_target(ctx, target, category)
        }
        fn create_schedule(
            &self,
            _: AccountContext,
            _: AccountMutation<CreateSchedule>,
        ) -> PortFuture<'_, ControlCommit<AgentSchedule>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn schedule_ability_candidate(
            &self,
            _: AccountContext,
            _: ScheduleAbilitySelection,
        ) -> PortFuture<'_, ScheduleAbilityCandidate> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn get_schedule(&self, _: SpaceContext, _: ScheduleId) -> PortFuture<'_, AgentSchedule> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn list_schedules(
            &self,
            _: SpaceContext,
            _: ControlPageRequest,
        ) -> PortFuture<'_, ControlPage<AgentSchedule>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn update_schedule(
            &self,
            _: AccountContext,
            _: AccountMutation<UpdateSchedule>,
        ) -> PortFuture<'_, ControlCommit<AgentSchedule>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn delete_schedule(
            &self,
            _: AccountContext,
            _: AccountMutation<DeleteSchedule>,
        ) -> PortFuture<'_, ControlCommit<()>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn list_due_schedules(
            &self,
            _: MaintenanceContext,
            _: Timestamp,
            _: ControlPageRequest,
        ) -> PortFuture<'_, ControlPage<AgentSchedule>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn list_expired_schedule_runs(
            &self,
            _: MaintenanceContext,
            _: Timestamp,
            _: ControlPageRequest,
        ) -> PortFuture<'_, ControlPage<ScheduleRunReceipt>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn get_schedule_run(
            &self,
            _: ScheduleRunContext,
            _: ScheduleId,
            _: AgentRunId,
        ) -> PortFuture<'_, ScheduleRunReceipt> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn list_schedule_runs(
            &self,
            _: ScheduleRunContext,
            _: ScheduleId,
            _: ControlPageRequest,
        ) -> PortFuture<'_, ControlPage<ScheduleRunReceipt>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn claim_schedule(
            &self,
            _: MaintenanceContext,
            _: ClaimSchedule,
        ) -> PortFuture<'_, ScheduleClaim> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn record_schedule_result(
            &self,
            _: MaintenanceContext,
            _: ScheduleResult,
        ) -> PortFuture<'_, ScheduleRunReceipt> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn ensure_run_inactive(
            &self,
            _: AccountContext,
            _: SpaceId,
            _: AgentRunId,
        ) -> PortFuture<'_, ()> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn select_provider(
            &self,
            ctx: SpaceContext,
            request: SelectProvider,
        ) -> PortFuture<'_, ProviderSelection> {
            self.inner.select_provider(ctx, request)
        }
        fn update_provider_preference(
            &self,
            _: AccountContext,
            _: AccountMutation<SetProviderPreference>,
        ) -> PortFuture<'_, ControlCommit<SetProviderPreference>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn complete(
            &self,
            _: SpaceContext,
            _: CompletionRequest,
        ) -> PortFuture<'_, Box<dyn PortStream<CompletionEvent>>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
    }

    struct StaleSummaryCatalog {
        inner: Arc<dyn ControlCatalogPort>,
        pinned_summary: Option<notarium_core::ports::catalog::AbilitySummary>,
        summary_calls: Arc<std::sync::atomic::AtomicUsize>,
        list_calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl ControlCatalogPort for StaleSummaryCatalog {
        fn disclosure(
            &self,
            ctx: AccountContext,
            disclosure: CatalogDisclosure,
        ) -> PortFuture<'_, notarium_core::classes::CanonicalMetadataContent> {
            self.inner.disclosure(ctx, disclosure)
        }
        fn space(&self, budget: CallBudget, space: SpaceId) -> PortFuture<'_, CatalogSpace> {
            self.inner.space(budget, space)
        }
        fn agent_run_has_head(
            &self,
            _: CallBudget,
            _: SpaceId,
            _: AgentRunId,
        ) -> PortFuture<'_, bool> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn projects(
            &self,
            ctx: SpaceContext,
            visibility: notarium_core::ports::ProjectVisibility,
            page: ControlPageRequest,
        ) -> PortFuture<'_, ControlPage<ProjectInfo>> {
            self.inner.projects(ctx, visibility, page)
        }
        fn project(&self, ctx: SpaceContext, folder: FolderRef) -> PortFuture<'_, ProjectInfo> {
            self.inner.project(ctx, folder)
        }
        fn root_project(
            &self,
            ctx: SpaceContext,
        ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::ProjectInfo> {
            self.inner.root_project(ctx)
        }
        fn project_by_slug(&self, ctx: SpaceContext, slug: String) -> PortFuture<'_, ProjectInfo> {
            self.inner.project_by_slug(ctx, slug)
        }
        fn list_space_abilities(
            &self,
            ctx: SpaceContext,
            project: Option<FolderId>,
        ) -> PortFuture<'_, Vec<notarium_core::ports::catalog::AbilitySummary>> {
            self.list_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.list_space_abilities(ctx, project)
        }
        fn ability_summary(
            &self,
            ctx: AccountContext,
            identity: AbilityIdentity,
        ) -> PortFuture<'_, notarium_core::ports::catalog::AbilitySummary> {
            self.summary_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(pinned) = self.pinned_summary.clone() {
                Box::pin(async move { Ok(pinned) })
            } else {
                self.inner.ability_summary(ctx, identity)
            }
        }
        fn pin_schedule_abilities_checked(
            &self,
            _: AccountContext,
            _: Vec<AbilityRef>,
            _: BTreeSet<AbilityIdentity>,
        ) -> PortFuture<'_, notarium_core::ports::ScheduleAbilityPin> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn note(&self, ctx: AccountContext, note: NoteRef) -> PortFuture<'_, CatalogNote> {
            self.inner.note(ctx, note)
        }
        fn visible_notes_batch(
            &self,
            _: AccountContext,
            _: Vec<NoteRef>,
        ) -> PortFuture<'_, BTreeSet<NoteRef>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn locate_notes(
            &self,
            ctx: AccountContext,
            note: NoteId,
        ) -> PortFuture<'_, Vec<CatalogNote>> {
            self.inner.locate_notes(ctx, note)
        }
        fn folder(&self, ctx: AccountContext, folder: FolderRef) -> PortFuture<'_, CatalogFolder> {
            self.inner.folder(ctx, folder)
        }
        fn visible_folders_batch(
            &self,
            _: AccountContext,
            _: Vec<FolderRef>,
        ) -> PortFuture<'_, BTreeSet<FolderRef>> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn authorize_folder_subtree_write(
            &self,
            _: SpaceContext,
            _: FolderId,
            _: notarium_core::ports::FolderWriteCheck,
        ) -> PortFuture<'_, ()> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn preflight_folder_change(
            &self,
            _: SpaceContext,
            _: FolderId,
            _: RevisionId,
            _: notarium_core::ports::FolderChangePreflight,
        ) -> PortFuture<'_, notarium_core::ports::FolderPreflightOutcome> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn ensure_space(
            &self,
            _: CallBudget,
            _: EnsureCatalogSpace,
        ) -> PortFuture<'_, CatalogSpace> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn change_lifecycle(
            &self,
            _: CallBudget,
            _: notarium_core::receipt::AccountCommandIdentity,
            _: notarium_core::model::HistoryScope,
            _: notarium_core::auth::SpaceLifecycle,
        ) -> PortFuture<'_, CatalogSpace> {
            unimplemented!("unused in runtime_abilities::interactive stale-snapshot test")
        }
        fn inspect_memory_target(
            &self,
            ctx: AccountContext,
            target: MemoryTarget,
            category: String,
        ) -> PortFuture<'_, MemoryTargetSnapshot> {
            self.inner.inspect_memory_target(ctx, target, category)
        }
    }

    let real_control: Arc<dyn ControlPort> = Arc::new(ControlPlane::new(local.provider.clone()));
    let real_catalog: Arc<dyn ControlCatalogPort> = Arc::new(SystemAbilityCatalog::new(Arc::new(
        fixture.canonical.clone(),
    )));
    let rt_role_created = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 28, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "role",
                "name": "rt-guard-role",
                "scope": { "kind": "space", "space": personal_rec.slug },
                "instructions": "Initial runtime guard role instructions.",
            }),
        )
        .await
        .unwrap();
    let rt_role_ref = rt_role_created.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let rt_role_note_id = rt_role_created.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let rt_ep_id = EpisodeId::parse(
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 29, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "start_session",
                json!({ "session": { "name": "rt-guard-ep" } }),
            )
            .await
            .unwrap()
            .structured_content["session"]["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 30, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "use_role",
            json!({
                "role": "rt-guard-role",
                "space": personal_rec.slug,
                "session": rt_ep_id.as_str(),
            }),
        )
        .await
        .unwrap();
    let rt_run_ctx = SpaceContext::new(
        human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xEC, 31, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                personal_scope.scope().space_id.clone(),
                ChatAudience::Personal,
                human.auth().spaces().clone(),
            )
            .unwrap()
            .with_chat_episode(rt_ep_id.clone()),
        personal_scope.scope().clone(),
        budget(),
    )
    .unwrap();
    let rt_sel = local
        .provider
        .select_provider(
            rt_run_ctx.clone(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(local.resource.id.clone()),
                model: Some(local.model.clone()),
                project: None,
            },
        )
        .await
        .unwrap();
    let ep_at_r1 = fixture
        .control
        .get_episode(human.clone(), rt_ep_id.clone())
        .await
        .unwrap();
    assert!(
        ep_at_r1.diagnostics.is_empty() && ep_at_r1.active_role.is_some(),
        "pg={pg}: pre-edit episode snapshot must be healthy with active_role"
    );
    let rt_baseline = notarium_agents::mcp::runtime_abilities::interactive(
        &local.registry,
        &rt_run_ctx,
        &rt_sel,
        &rt_ep_id,
    )
    .await
    .expect("pg baseline runtime_abilities::interactive must load pinned role");
    assert_eq!(rt_baseline.parts.len(), 1);
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "edit_ability",
            json!({
                "ref": rt_role_ref,
                "instructions": "Edited runtime guard role instructions.",
            }),
        )
        .await
        .unwrap();
    let calls_a = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stale_ep_registry = ToolRegistry::new(
        Arc::new(StaleEpisodeControl {
            inner: real_control.clone(),
            pinned_episode: Some(ep_at_r1),
            revalidate_seq: Default::default(),
        }),
        Arc::new(StaleSummaryCatalog {
            inner: real_catalog.clone(),
            pinned_summary: None,
            summary_calls: calls_a.clone(),
            list_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let drifted = notarium_agents::mcp::runtime_abilities::interactive(
        &stale_ep_registry,
        &rt_run_ctx,
        &rt_sel,
        &rt_ep_id,
    )
    .await;
    assert_eq!(
        calls_a.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "pg={pg}: stale-episode drift test must bypass get_episode diagnostics and reach ability_summary + role.reference != reference"
    );
    assert!(
        matches!(
            drifted,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: runtime_abilities::interactive must reject edited role whose tip drifted from episode.active_role, got {:?}",
        drifted.err()
    );
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 33, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "use_role",
            json!({
                "role": "rt-guard-role",
                "space": personal_rec.slug,
                "session": rt_ep_id.as_str(),
            }),
        )
        .await
        .unwrap();
    let ep_at_r2 = fixture
        .control
        .get_episode(human.clone(), rt_ep_id.clone())
        .await
        .unwrap();
    assert!(
        ep_at_r2.diagnostics.is_empty() && ep_at_r2.active_role.is_some(),
        "pg={pg}: re-bound episode snapshot must be healthy with active_role"
    );
    let r2_identity = ep_at_r2
        .active_role
        .as_ref()
        .expect("re-bound active_role")
        .identity
        .clone();
    let summary_at_r2 = real_catalog
        .ability_summary(human.clone(), r2_identity)
        .await
        .unwrap();
    let calls_b = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stale_both_registry = ToolRegistry::new(
        Arc::new(StaleEpisodeControl {
            inner: real_control.clone(),
            pinned_episode: Some(ep_at_r2),
            revalidate_seq: Default::default(),
        }),
        Arc::new(StaleSummaryCatalog {
            inner: real_catalog.clone(),
            pinned_summary: Some(summary_at_r2),
            summary_calls: calls_b.clone(),
            list_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    assert_eq!(
        notarium_agents::mcp::runtime_abilities::interactive(
            &stale_both_registry,
            &rt_run_ctx,
            &rt_sel,
            &rt_ep_id,
        )
        .await
        .expect("re-bound role must load cleanly through pinned episode + summary before reclassification")
        .parts
        .len(),
        1
    );
    assert_eq!(calls_b.load(std::sync::atomic::Ordering::SeqCst), 1);
    let flipped_role = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE note_heads SET doc_class='user-doc' WHERE space_id='{}' AND note_id='{}'",
            personal_scope.scope().space_id.as_str(),
            rt_role_note_id,
        ))
        .await
        .unwrap();
    assert_eq!(flipped_role, 1);
    let reclassed = notarium_agents::mcp::runtime_abilities::interactive(
        &stale_both_registry,
        &rt_run_ctx,
        &rt_sel,
        &rt_ep_id,
    )
    .await;
    assert_eq!(
        calls_b.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "pg={pg}: stale-summary reclassification test must pass ability_summary and reach metadata.current_class() != DocClass::Skill"
    );
    assert!(
        matches!(
            reclassed,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: runtime_abilities::interactive must reject role whose live note_heads.doc_class left Skill for UserDoc, got {:?}",
        reclassed.err()
    );

    // Mid-call Space revocation after bare-`NoteId` `locate_notes` in `parse_explicit_identity_scoped`:
    // without revocation, `delete_ability(ref: "<bare_note_id>")` by a Viewer of `shared_s` returns
    // `SpaceReadOnly`; when `shared_s` access is revoked before `revalidate_external_reads`,
    // `external_audit.resource_facts` must collapse the error to `ResourceNotFound`.
    box_step(|| async {
    let personal_only_grants = BTreeMap::from([(
        personal_scope.scope().space_id.clone(),
        notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
    )]);
    let mut viewer_shared_grants = personal_only_grants.clone();
    viewer_shared_grants.insert(
        shared_s.history.space_id.clone(),
        notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Viewer,
            read_classes: DocClass::all(),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
    );
    let viewer_in_shared = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner_id.clone(),
            human.auth().grant().clone(),
            viewer_shared_grants,
            true,
        )
        .with_human_management(true)
        .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
    );
    let revoked_from_shared = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner_id.clone(),
            human.auth().grant().clone(),
            personal_only_grants.clone(),
            true,
        )
        .with_human_management(true)
        .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
    );
    let make_revoking_registry = |seq: Vec<EngineAuthContext>| {
        let shared_seq = Arc::new(std::sync::Mutex::new(seq.into()));
        ToolRegistry::new(
            Arc::new(StaleEpisodeControl {
                inner: real_control.clone(),
                pinned_episode: None,
                revalidate_seq: Arc::clone(&shared_seq),
            }),
            real_catalog.clone(),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            Arc::new(RevokingSeqTelemetry {
                inner: fixture.control.clone(),
                revalidate_seq: shared_seq,
            }),
        )
    };
    let no_revoke_reg =
        make_revoking_registry(vec![viewer_in_shared.clone(), viewer_in_shared.clone()]);
    let bare_before_revoke = no_revoke_reg
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(viewer_in_shared.clone(), budget()),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 33, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "delete_ability",
            json!({ "ref": shared_role_note_id }),
        )
        .await;
    assert!(
        matches!(
            bare_before_revoke,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: positive control without revocation must resolve bare NoteId and return SpaceReadOnly, got {:?}",
        bare_before_revoke.err()
    );
    let revoking_reg = make_revoking_registry(vec![viewer_in_shared.clone(), revoked_from_shared.clone()]);
    let bare_after_revoke = revoking_reg
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(viewer_in_shared.clone(), budget()),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 33, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "delete_ability",
            json!({ "ref": shared_role_note_id }),
        )
        .await;
    assert!(
        matches!(
            bare_after_revoke,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: mid-call Space revocation after bare-NoteId locate_notes must collapse SpaceReadOnly to ResourceNotFound, got {:?}",
        bare_after_revoke.err()
    );

    // Additional ExternalMcp mid-call revocation & narrowing regressions:
    // (a) canonical `note:<space>:<id>` in `delete_ability` and `edit_ability(muted: true)`
    let canonical_skill_ref = format!("note:{}:{}", shared_s.history.space_id, shared_role_note_id);
    let mut no_skill_shared_grants = personal_only_grants.clone();
    let mut userdoc_only = BTreeSet::new();
    userdoc_only.insert(DocClass::UserDoc);
    no_skill_shared_grants.insert(
        shared_s.history.space_id.clone(),
        notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Viewer,
            read_classes: userdoc_only.clone(),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
    );
    let no_skill_in_shared = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner_id.clone(),
            human.auth().grant().clone(),
            no_skill_shared_grants,
            true,
        )
        .with_human_management(true)
        .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
    );
    for (label, fresh_auth, key_b) in [
        ("full_revoke", revoked_from_shared.clone(), 3u8),
        ("skill_class_removed", no_skill_in_shared, 4u8),
    ] {
        let reg = make_revoking_registry(vec![viewer_in_shared.clone(), fresh_auth]);
        let res = reg
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(viewer_in_shared.clone(), budget()),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 33, key_b, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "delete_ability",
                json!({ "ref": canonical_skill_ref }),
            )
            .await;
        assert!(
            matches!(res, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "pg={pg} {label}: canonical note: ref delete_ability must collapse to ResourceNotFound, got {:?}",
            res.err()
        );
    }
    let mut pinned_shared_mute_grants = personal_only_grants.clone();
    pinned_shared_mute_grants.insert(
        shared_s.history.space_id.clone(),
        notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: Some(shared_proj_id.clone()),
        },
    );
    let pinned_mute_caller = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner_id.clone(),
            human.auth().grant().clone(),
            pinned_shared_mute_grants,
            true,
        )
        .with_human_management(true)
        .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
    );
    let mute_no_revoke =
        make_revoking_registry(vec![pinned_mute_caller.clone(), pinned_mute_caller.clone()])
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(pinned_mute_caller.clone(), budget()),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 33, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "edit_ability",
                json!({ "ref": canonical_skill_ref, "muted": true }),
            )
            .await;
    assert!(
        matches!(
            mute_no_revoke,
            Err(PortError::Domain(DomainError::AbilityWriteForbidden))
        ),
        "pg={pg}: positive control edit_ability(muted) for project-pinned caller must return AbilityWriteForbidden, got {:?}",
        mute_no_revoke.err()
    );
    let mute_after_revoke = make_revoking_registry(vec![
        pinned_mute_caller.clone(),
        revoked_from_shared.clone(),
    ])
    .call_tool(
        McpInvocationContext {
            account: AccountContext::new(pinned_mute_caller, budget()),
            target: EgressTarget::ExternalMcp,
            request_key: CommandKey::from_bytes([
                0xEC, 33, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
            ]),
        },
        "edit_ability",
        json!({ "ref": canonical_skill_ref, "muted": true }),
    )
    .await;
    assert!(
        matches!(
            mute_after_revoke,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: mid-call Space revocation on edit_ability(muted) must collapse to ResourceNotFound, got {:?}",
        mute_after_revoke.err()
    );

    // (b) `remember_about_user` error (`SpaceReadOnly`) on Viewer Personal Space + active Shared
    //     Space must collapse to `ResourceNotFound` when Personal Space is revoked mid-call.
    let shared_only_grants = BTreeMap::from([(
        shared_s.history.space_id.clone(),
        notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
    )]);
    let mut viewer_personal_grants = shared_only_grants.clone();
    viewer_personal_grants.insert(
        personal_scope.scope().space_id.clone(),
        notarium_core::auth::SpaceGrant {
            role: notarium_core::auth::SpaceRole::Viewer,
            read_classes: DocClass::all(),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
    );
    let viewer_personal = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner_id.clone(),
            human.auth().grant().clone(),
            viewer_personal_grants,
            true,
        )
        .with_human_management(true)
        .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
    );
    let revoked_personal = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            owner_id.clone(),
            human.auth().grant().clone(),
            shared_only_grants,
            true,
        )
        .with_human_management(true)
        .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
    );
    let mem_user_no_revoke =
        make_revoking_registry(vec![viewer_personal.clone(), viewer_personal.clone()])
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(viewer_personal.clone(), budget()),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 33, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "remember_about_user",
                json!({ "observation": "viewer-personal-check" }),
            )
            .await;
    assert!(
        matches!(
            mem_user_no_revoke,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "pg={pg}: positive control remember_about_user on Viewer personal space must return SpaceReadOnly, got {:?}",
        mem_user_no_revoke.err()
    );
    let mem_user_after_revoke =
        make_revoking_registry(vec![viewer_personal.clone(), revoked_personal])
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(viewer_personal, budget()),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 33, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "remember_about_user",
                json!({ "observation": "viewer-personal-check-revoked" }),
            )
            .await;
    assert!(
        matches!(
            mem_user_after_revoke,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: mid-call Personal Space revocation on remember_about_user must collapse to ResourceNotFound, got {:?}",
        mem_user_after_revoke.err()
    );

    // (c) `remember_about_project`, `link`, and active `edit_note` replay on success paths:
    //     mid-call class narrowing (removing AgentMemory or UserDoc while keeping another class)
    //     must collapse `Ok(payload)` to `ResourceNotFound`.
    let no_agent_mem = human
        .auth()
        .restrict_read_classes(&shared_s.history.space_id, &userdoc_only)
        .unwrap();
    let mem_proj_narrowed = make_revoking_registry(vec![human.auth().clone(), no_agent_mem])
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 33, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "remember_about_project",
            json!({
                "project": shared_proj_handle,
                "observation": "project-mem-narrowed",
            }),
        )
        .await;
    assert!(
        matches!(
            mem_proj_narrowed,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: mid-call AgentMemory read removal on remember_about_project must collapse Ok to ResourceNotFound, got {:?}",
        mem_proj_narrowed.err()
    );

    let audit_note_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 33, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_note",
            json!({
                "project": shared_proj_handle,
                "title": "Audit Target Note",
                "body": "Initial body.\n",
            }),
        )
        .await
        .unwrap();
    let audit_note_id = audit_note_res.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut mem_only = BTreeSet::new();
    mem_only.insert(DocClass::AgentMemory);
    let no_userdoc = human
        .auth()
        .restrict_read_classes(&shared_s.history.space_id, &mem_only)
        .unwrap();
    let link_narrowed = make_revoking_registry(vec![human.auth().clone(), no_userdoc.clone()])
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xEC, 33, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "link",
            json!({
                "from": audit_note_id,
                "relation": "relates_to",
                "toTitle": "Future Link Target",
            }),
        )
        .await;
    assert!(
        matches!(
            link_narrowed,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: mid-call UserDoc read removal on link must collapse Ok to ResourceNotFound, got {:?}",
        link_narrowed.err()
    );
    let edit_replay_key =
        CommandKey::from_bytes([0xEC, 33, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let edit_args = json!({
        "ref": audit_note_id,
        "operation": "append",
        "content": "\nAppended line.",
    });
    local
        .registry
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: edit_replay_key.clone(),
            },
            "edit_note",
            edit_args.clone(),
        )
        .await
        .unwrap();
    let edit_replay_narrowed = make_revoking_registry(vec![human.auth().clone(), no_userdoc])
        .call_tool(
            McpInvocationContext {
                account: human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: edit_replay_key,
            },
            "edit_note",
            edit_args,
        )
        .await;
    assert!(
        matches!(
            edit_replay_narrowed,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: mid-call UserDoc read removal on active edit_note replay must collapse Ok to ResourceNotFound, got {:?}",
        edit_replay_narrowed.err()
    );
    })
    .await;

    // Pre-journal `move_folder` cycle / self-move / project-to-non-root guard,
    // case-variant `.Abilities` & live scope check in `edit_ability`,
    // `resolve_role_skill_refs` slug-pool caching, and live `Skill` link proposal parity.
    box_step(|| async {
        let shared_owner_ctx =
            SpaceContext::new(human.auth().clone(), shared_s.history.clone(), budget()).unwrap();
        // 1. `move_folder` cycle / self-move / project-to-non-root pre-journal guard.
        for (idx, path) in [(1u8, "cyc-a/sub"), (2u8, "cyc-other")] {
            local
                .registry
                .call_tool(
                    McpInvocationContext {
                        account: human.clone(),
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([
                            0xEC, 36, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    "create_note",
                    json!({
                        "project": shared_proj_handle,
                        "path": path,
                        "title": format!("Cycle Seed {idx}"),
                        "body": "Seed.\n",
                    }),
                )
                .await
                .unwrap();
        }
        let move_f_plans_before = fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='move_folder' AND safe_result<>'true'")
            .await;
        let cycle_key =
            CommandKey::from_bytes([0xEC, 36, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let cycle_err = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: cycle_key.clone(),
                },
                "move_folder",
                json!({
                    "project": shared_proj_handle,
                    "folder": "cyc-a",
                    "toFolder": "cyc-a/sub",
                }),
            )
            .await;
        assert!(
            matches!(
                cycle_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidState
            ),
            "pg={pg}: move_folder into descendant must fail InvalidState, got {:?}",
            cycle_err.err()
        );
        let self_err = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 36, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "move_folder",
                json!({
                    "project": shared_proj_handle,
                    "folder": "cyc-a",
                    "toFolder": "cyc-a",
                }),
            )
            .await;
        assert!(
            matches!(
                self_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidState
            ),
            "pg={pg}: move_folder self-move must fail InvalidState, got {:?}",
            self_err.err()
        );
        assert_eq!(
            fixture
                .storage
                .observer
                .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='move_folder' AND safe_result<>'true'")
                .await,
            move_f_plans_before,
            "pg={pg}: rejected cycle/self move_folder calls must NOT journal folder-route"
        );
        // Move `cyc-a/sub` out to project root and recreate a fresh descendant `cyc-a/sub`
        // (shadowing the historical folder alias). Retrying `cycle_key` must NOT replay a
        // stale journaled `FolderRoute` pointing at the moved-out `sub` folder — it must
        // resolve `cyc-a/sub` freshly, reject with `InvalidState`, and leave `cyc-a` unmoved.
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 36, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "move_folder",
                json!({
                    "project": shared_proj_handle,
                    "folder": "cyc-a/sub",
                    "toFolder": "",
                }),
            )
            .await
            .unwrap();
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 36, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_note",
                json!({
                    "project": shared_proj_handle,
                    "path": "cyc-a/sub",
                    "title": "Fresh Child After Move",
                    "body": "Fresh.\n",
                }),
            )
            .await
            .unwrap();
        let retry_cycle_err = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: cycle_key,
                },
                "move_folder",
                json!({
                    "project": shared_proj_handle,
                    "folder": "cyc-a",
                    "toFolder": "cyc-a/sub",
                }),
            )
            .await;
        assert!(
            matches!(
                retry_cycle_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidState
            ),
            "pg={pg}: retrying previously rejected cycle key after child moved out must fail InvalidState (no stale folder-route replay), got {:?}",
            retry_cycle_err.err()
        );
        assert!(
            fixture
                .canonical
                .resolve_folder_path(shared_owner_ctx.clone(), None, "team-proj/cyc-a".into())
                .await
                .unwrap()
                .is_some(),
            "pg={pg}: cyc-a must remain at team-proj/cyc-a after rejected cycle retry"
        );
        assert!(
            fixture
                .canonical
                .resolve_folder_path(
                    shared_owner_ctx.clone(),
                    None,
                    "team-proj/sub/cyc-a".into(),
                )
                .await
                .unwrap()
                .is_none(),
            "pg={pg}: rejected cycle retry must NOT move cyc-a under moved-out sub"
        );

        // 2. Case-variant `.Abilities` folder + live scope check + `parsed` name/DuplicateKey
        //    in `edit_ability`.
        let case_proj_id =
            FolderId::from_bytes([0xEC, 37, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: shared_s.history.clone(),
                active_epoch: shared_rec.active_epoch,
                folder_id: case_proj_id.clone(),
                parent: None,
                slug: "case-proj".into(),
                display_name: "Case Proj".into(),
                is_project: true,
                project_slug: Some("case-proj".into()),
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let cap_ab_id = FolderId::from_bytes([0xEC, 37, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: shared_s.history.clone(),
                active_epoch: shared_rec.active_epoch,
                folder_id: cap_ab_id.clone(),
                parent: Some(case_proj_id.clone()),
                slug: ".Abilities".into(),
                display_name: ".Abilities".into(),
                is_project: false,
                project_slug: None,
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let case_proj_handle = format!("{}/case-proj", shared_s.slug);
        let cap_created = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 37, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "name": "cap-alpha",
                    "scope": { "kind": "project", "project": case_proj_handle },
                    "instructions": "Initial instructions in .Abilities.",
                }),
            )
            .await
            .unwrap();
        let cap_ref = cap_created.structured_content["ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let cap_edited = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 37, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "edit_ability",
                json!({
                    "ref": cap_ref,
                    "instructions": "Updated instructions inside case-variant .Abilities.",
                }),
            )
            .await;
        assert!(
            cap_edited.is_ok(),
            "pg={pg}: edit_ability must accept case-variant .Abilities folder, got {:?}",
            cap_edited.err()
        );
        // Stale summary vs live frontmatter race: pin summary at name="cap-alpha", rename live
        // note to "cap-beta", create another "cap-alpha", then edit_ability(name: "cap-alpha")
        // without versionToken -> must reject DuplicateKey (not skip check due to stale summary).
        let cap_note_id = NoteId::parse(
            cap_created.structured_content["noteId"].as_str().unwrap(),
        )
        .unwrap();
        let stale_cap_summary = real_catalog
            .ability_summary(
                human.clone(),
                AbilityIdentity::Note {
                    note: NoteRef {
                        space_id: shared_s.history.space_id.clone(),
                        note_id: cap_note_id.clone(),
                    },
                },
            )
            .await
            .unwrap();
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 37, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "edit_ability",
                json!({ "ref": cap_ref, "name": "cap-beta" }),
            )
            .await
            .unwrap();
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 37, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "name": "cap-alpha",
                    "scope": { "kind": "project", "project": case_proj_handle },
                    "instructions": "Second ability owning cap-alpha.",
                }),
            )
            .await
            .unwrap();
        let stale_reg = ToolRegistry::new(
            real_control.clone(),
            Arc::new(StaleSummaryCatalog {
                inner: real_catalog.clone(),
                pinned_summary: Some(stale_cap_summary),
                summary_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                list_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            fixture.control.clone(),
        );
        let dup_race_err = stale_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 37, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "edit_ability",
                json!({ "ref": cap_ref, "name": "cap-alpha" }),
            )
            .await;
        assert!(
            matches!(
                dup_race_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::DuplicateKey
            ),
            "pg={pg}: edit_ability must compare validated_name against live parsed name and reject DuplicateKey, got {:?}",
            dup_race_err.err()
        );
        // Move `.Abilities` into nested `docs/.Abilities`: live scope check must reject edits.
        let docs_dir_id =
            FolderId::from_bytes([0xEC, 37, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: shared_s.history.clone(),
                active_epoch: shared_rec.active_epoch,
                folder_id: docs_dir_id.clone(),
                parent: Some(case_proj_id.clone()),
                slug: "docs".into(),
                display_name: "Docs".into(),
                is_project: false,
                project_slug: None,
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        fixture
            .canonical
            .move_folder(
                shared_owner_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: shared_s.history.clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xEC, 37, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xA4; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: MoveFolder {
                        folder: cap_ab_id,
                        new_parent: Some(docs_dir_id),
                    },
                },
            )
            .await
            .unwrap();
        let moved_ab_err = stale_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 37, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "edit_ability",
                json!({ "ref": cap_ref, "instructions": "Must be rejected after move." }),
            )
            .await;
        assert!(
            matches!(
                moved_ab_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: edit_ability must reject note moved to nested docs/.Abilities even with stale summary, got {:?}",
            moved_ab_err.err()
        );

        // 3. `resolve_role_skill_refs` caches `slug_pool` once across multiple named skills.
        let mut named_skills = Vec::new();
        let mut first_personal_skill_note_id = String::new();
        for idx in 1u8..=4 {
            let s_name = format!("cached-skill-{idx}");
            let created_skill = local
                .registry
                .call_tool(
                    McpInvocationContext {
                        account: human.clone(),
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([
                            0xEC, 38, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    "create_ability",
                    json!({
                        "kind": "skill",
                        "name": s_name,
                        "scope": { "kind": "space", "space": personal_rec.slug },
                        "instructions": format!("Skill {idx} body."),
                    }),
                )
                .await
                .unwrap();
            if idx == 1 {
                first_personal_skill_note_id = created_skill.structured_content["noteId"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            }
            named_skills.push(s_name);
        }
        let list_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counting_reg = ToolRegistry::new(
            real_control.clone(),
            Arc::new(StaleSummaryCatalog {
                inner: real_catalog.clone(),
                pinned_summary: None,
                summary_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                list_calls: list_calls.clone(),
            }),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            fixture.control.clone(),
        );
        counting_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 38, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_ability",
                json!({
                    "kind": "role",
                    "name": "cached-multi-skill-role",
                    "scope": { "kind": "space", "space": personal_rec.slug },
                    "skills": named_skills,
                    "instructions": "Uses 4 cached skills.",
                }),
            )
            .await
            .unwrap();
        let observed_lists = list_calls.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            observed_lists <= 3,
            "pg={pg}: resolve_role_skill_refs with 4 named skills must cache slug_pool (expected <=3 list_space_abilities calls, got {observed_lists})"
        );

        // 4. Live `Skill` link proposal parity: must return `AbilityWriteForbidden` (not
        //    `SpaceReadOnly`), matching direct `link` and `note_tools` proposals.
        let current_prop_head = fixture
            .canonical
            .read_chat(
                personal_scope.clone(),
                ChatRead {
                    thread: prop_thread.clone(),
                    leaf: link_tool_entry.value.seq,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(1).unwrap(),
                },
            )
            .await
            .unwrap()
            .thread
            .head;
        let skill_link_err = local
            .registry
            .call_personal_tool(
                McpInvocationContext {
                    account: AccountContext::new(prop_run_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::from_bytes([
                        0xEC, 39, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                PersonalToolInvocation {
                    source: personal_scope.scope().clone(),
                    thread: prop_thread.clone(),
                    leaf: current_prop_head,
                    owner: human.clone(),
                },
                "link",
                json!({
                    "from": first_personal_skill_note_id,
                    "relation": "relates_to",
                    "toTitle": "Anything",
                }),
            )
            .await;
        assert!(
            matches!(
                skill_link_err,
                Err(PortError::Domain(DomainError::AbilityWriteForbidden))
            ),
            "pg={pg}: live Skill link proposal must fail with AbilityWriteForbidden (not SpaceReadOnly), got {:?}",
            skill_link_err.err()
        );
    })
    .await;

    // ExternalMcp mid-call narrowing/revocation & pre-journal hygiene regressions:
    // (1) `whoami`, `get_my_projects`, `start_session` (`project_bundle` counts & `index.cut`),
    //     `recent_activity` (Space-wide cursor), `use_role` replay (`project_hint`);
    // (2) `organize/folders` replay & locked-subtree `move_folder`/`rename_project` narrowing;
    // (3) `create_notes` replay `path_conflict` mid-call narrowing;
    // (4) pre-journal `PathConflict` / invalid target checks in `move_folder`, `rename_folder`,
    //     `rename_project`, `create_note` (`folderPage` & `links.to`) without `mcp_dedup` poisoning;
    // (5) `edit_ability(muted: true)` replay narrowing & `proposals::preview` for `Memory`.
    box_step(|| async {
        let make_revoking_registry = |seq: Vec<EngineAuthContext>| {
            let shared_seq = Arc::new(std::sync::Mutex::new(seq.into()));
            ToolRegistry::new(
                Arc::new(StaleEpisodeControl {
                    inner: real_control.clone(),
                    pinned_episode: None,
                    revalidate_seq: Arc::clone(&shared_seq),
                }),
                real_catalog.clone(),
                Arc::new(TestEngine(
                    fixture.canonical.clone(),
                    fixture.projections.clone(),
                )),
                Arc::new(RevokingSeqTelemetry {
                    inner: fixture.control.clone(),
                    revalidate_seq: shared_seq,
                }),
            )
        };
        let other_proj_id =
            FolderId::from_bytes([0xEC, 40, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: shared_s.history.clone(),
                active_epoch: shared_rec.active_epoch,
                folder_id: other_proj_id.clone(),
                parent: None,
                slug: "other-proj".into(),
                display_name: "Other Proj".into(),
                is_project: true,
                project_slug: Some("other-proj".into()),
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let pin_space = |space_id: &SpaceId, root: &FolderId| {
            let mut grants = human.auth().spaces().clone();
            grants.get_mut(space_id).unwrap().project_root = Some(root.clone());
            EngineAuthContext::for_human(
                VerifiedHuman::attest(
                    owner_id.clone(),
                    human.auth().grant().clone(),
                    grants,
                    human.auth().has_cap(notarium_core::auth::Cap::AbilityWrite),
                )
                .with_human_management(true)
                .with_instance_space(human.auth().instance_space().cloned())
                .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
            )
        };
        let drop_class = |space_id: &SpaceId, dropped: DocClass| {
            let mut grants = human.auth().spaces().clone();
            grants
                .get_mut(space_id)
                .unwrap()
                .read_classes
                .remove(&dropped);
            grants
                .get_mut(space_id)
                .unwrap()
                .write_classes
                .remove(&dropped);
            EngineAuthContext::for_human(
                VerifiedHuman::attest(
                    owner_id.clone(),
                    human.auth().grant().clone(),
                    grants,
                    human.auth().has_cap(notarium_core::auth::Cap::AbilityWrite),
                )
                .with_human_management(true)
                .with_instance_space(human.auth().instance_space().cloned())
                .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
            )
        };

        let shared_pinned_other = pin_space(&shared_s.history.space_id, &other_proj_id);
        let shared_pinned_team = pin_space(&shared_s.history.space_id, &shared_proj_id);
        let personal_pinned_home = pin_space(
            &personal_scope.scope().space_id,
            &FolderId::from_bytes([0xEC, 40, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
        );
        let shared_no_userdoc = drop_class(&shared_s.history.space_id, DocClass::UserDoc);
        let shared_no_skill = drop_class(&shared_s.history.space_id, DocClass::Skill);
        let shared_no_memory = drop_class(&shared_s.history.space_id, DocClass::AgentMemory);

        // 1a. `whoami` emitting `personalSpace` must reject mid-call `project_root` on personal Space.
        let whoami_rev = make_revoking_registry(vec![
            human.auth().clone(),
            personal_pinned_home.clone(),
        ]);
        let whoami_err = whoami_rev
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 41, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "whoami",
                json!({}),
            )
            .await;
        assert!(
            matches!(
                whoami_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: whoami must fail ResourceNotFound when personalSpace becomes project-pinned mid-call, got {:?}",
            whoami_err.err()
        );

        // 1b. `get_my_projects` must reject mid-call `project_root` hiding another emitted project.
        let projects_rev = make_revoking_registry(vec![
            human.auth().clone(),
            shared_pinned_other.clone(),
        ]);
        let projects_err = projects_rev
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 41, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "get_my_projects",
                json!({}),
            )
            .await;
        assert!(
            matches!(
                projects_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: get_my_projects must fail ResourceNotFound on mid-call project_root narrowing, got {:?}",
            projects_err.err()
        );

        // 1c. `start_session` with `project` (`project_bundle` counts + `index.cut`) must reject
        //     mid-call `UserDoc` removal AND mid-call `project_root` narrowing on the same project.
        for (idx, fresh_after) in [
            (3u8, shared_no_userdoc.clone()),
            (4u8, shared_pinned_team.clone()),
        ] {
            let sess_rev = make_revoking_registry(vec![human.auth().clone(), fresh_after]);
            let sess_err = sess_rev
                .call_tool(
                    McpInvocationContext {
                        account: human.clone(),
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([
                            0xEC, 41, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    "start_session",
                    json!({ "project": shared_proj_handle }),
                )
                .await;
            assert!(
                matches!(
                    sess_err,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                ),
                "pg={pg}: start_session({idx}) must fail ResourceNotFound on mid-call class/space-wide narrowing, got {:?}",
                sess_err.err()
            );
        }

        // 1e. `use_role` replay with `project_hint` must reject mid-call `project_root` to other project.
        let use_role_ep = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 41, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "start_session",
                json!({ "project": shared_proj_handle }),
            )
            .await
            .unwrap()
            .structured_content["session"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let use_role_key =
            CommandKey::from_bytes([0xEC, 41, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: use_role_key.clone(),
                },
                "use_role",
                json!({
                    "name": "research",
                    "session": use_role_ep,
                    "project": shared_proj_handle,
                }),
            )
            .await
            .unwrap();
        let use_role_rev = make_revoking_registry(vec![
            human.auth().clone(),
            shared_pinned_other.clone(),
        ]);
        let use_role_replay_err = use_role_rev
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: use_role_key,
                },
                "use_role",
                json!({
                    "name": "research",
                    "session": use_role_ep,
                    "project": shared_proj_handle,
                }),
            )
            .await;
        assert!(
            matches!(
                use_role_replay_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: use_role replay with project_hint must fail ResourceNotFound on mid-call project_root narrowing, got {:?}",
            use_role_replay_err.err()
        );

        // 2. `organize/folders`: replay narrowing (`move_folder`, `rename_project`) & locked source.
        let mv_src = FolderId::from_bytes([0xEC, 42, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let mv_dst = FolderId::from_bytes([0xEC, 42, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let mv_conflict_child =
            FolderId::from_bytes([0xEC, 42, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        for (fid, parent, slug) in [
            (&mv_src, shared_proj_id.clone(), "mv-audit-src"),
            (&mv_dst, shared_proj_id.clone(), "mv-audit-dst"),
            (&mv_conflict_child, mv_dst.clone(), "mv-audit-src"),
        ] {
            fixture
                .canonical
                .create_folder(CreateFolderSpec {
                    scope: shared_s.history.clone(),
                    active_epoch: shared_rec.active_epoch,
                    folder_id: fid.clone(),
                    parent: Some(parent),
                    slug: slug.into(),
                    display_name: slug.into(),
                    is_project: false,
                    project_slug: None,
                    actor: owner_id.clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
        }
        // 2a. Pre-journal `PathConflict` on `move_folder`, `rename_folder`, `rename_project`
        //     must reject BEFORE any `record_mcp_dedup(tentative=true)` call (verified via a
        //     counting `ControlPort` wrapper, not only post-abort DB row count).
        struct TentativeLockTrigger {
            nth: usize,
            canonical: notarium_canonical::CanonicalStore,
            ctx: SpaceContext,
            folder: FolderId,
        }
        struct CountingDedupControl {
            inner: Arc<dyn ControlPort>,
            tentative_records: Arc<std::sync::atomic::AtomicUsize>,
            aborted_tentatives: Arc<std::sync::atomic::AtomicUsize>,
            get_episode_calls: Arc<std::sync::atomic::AtomicUsize>,
            lock_after_nth_tentative: Arc<std::sync::Mutex<Option<TentativeLockTrigger>>>,
        }
        impl ControlPort for CountingDedupControl {
            fn resolve_auth(&self, ctx: PreAuthContext) -> PortFuture<'_, EngineAuthContext> {
                self.inner.resolve_auth(ctx)
            }
            fn revalidate_auth(&self, ctx: AccountContext) -> PortFuture<'_, EngineAuthContext> {
                self.inner.revalidate_auth(ctx)
            }
            fn revalidate_chat_viewer(
                &self,
                ctx: AccountContext,
            ) -> PortFuture<'_, (EngineAuthContext, Option<std::time::Instant>)> {
                self.inner.revalidate_chat_viewer(ctx)
            }
            fn fence_canonical_effect(
                &self,
                auth: EngineAuthContext,
                scope: SpaceContext,
                effect: CanonicalEffect,
            ) -> PortFuture<'_, SpaceContext> {
                self.inner.fence_canonical_effect(auth, scope, effect)
            }
            fn revalidate_proposal_human(
                &self,
                ctx: AccountContext,
                access: ProposalHumanAccess,
            ) -> PortFuture<'_, EngineAuthContext> {
                self.inner.revalidate_proposal_human(ctx, access)
            }
            fn whoami(&self, ctx: AccountContext) -> PortFuture<'_, PrincipalInfo> {
                self.inner.whoami(ctx)
            }
            fn list_spaces(
                &self,
                ctx: AccountContext,
                page: ControlPageRequest,
            ) -> PortFuture<'_, ControlPage<AccessibleSpace>> {
                self.inner.list_spaces(ctx, page)
            }
            fn list_projects(
                &self,
                ctx: AccountContext,
                visibility: notarium_core::ports::ProjectVisibility,
                page: ControlPageRequest,
            ) -> PortFuture<'_, ControlPage<ProjectInfo>> {
                self.inner.list_projects(ctx, visibility, page)
            }
            fn create_space(
                &self,
                ctx: AccountContext,
                request: AccountMutation<CreateSpace>,
            ) -> PortFuture<'_, ControlCommit<AccessibleSpace>> {
                self.inner.create_space(ctx, request)
            }
            fn change_membership(
                &self,
                ctx: SpaceContext,
                request: MembershipChange,
            ) -> PortFuture<'_, ControlCommit<MembershipResult>> {
                self.inner.change_membership(ctx, request)
            }
            fn resume_membership_change(
                &self,
                ctx: AccountContext,
                scope: notarium_core::model::HistoryScope,
                request: MembershipChange,
            ) -> PortFuture<'_, ControlCommit<MembershipResult>> {
                self.inner.resume_membership_change(ctx, scope, request)
            }
            fn change_space_lifecycle(
                &self,
                ctx: SpaceContext,
                request: SpaceLifecycleChange,
            ) -> PortFuture<'_, ControlCommit<AccessibleSpace>> {
                self.inner.change_space_lifecycle(ctx, request)
            }
            fn start_or_resume_episode(
                &self,
                ctx: AccountContext,
                request: AccountMutation<StartEpisode>,
            ) -> PortFuture<'_, ControlCommit<EpisodeStartResult>> {
                self.inner.start_or_resume_episode(ctx, request)
            }
            fn get_episode(
                &self,
                ctx: AccountContext,
                episode: EpisodeId,
            ) -> PortFuture<'_, AgentEpisode> {
                self.get_episode_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.inner.get_episode(ctx, episode)
            }
            fn get_episode_by_name(
                &self,
                ctx: AccountContext,
                name: String,
            ) -> PortFuture<'_, Option<AgentEpisode>> {
                self.inner.get_episode_by_name(ctx, name)
            }
            fn update_episode(
                &self,
                ctx: AccountContext,
                request: AccountMutation<EpisodeMutation>,
            ) -> PortFuture<'_, ControlCommit<AgentEpisode>> {
                self.inner.update_episode(ctx, request)
            }
            fn bootstrap_context(
                &self,
                ctx: AccountContext,
                episode: EpisodeId,
                space: Option<SpaceId>,
                page: ControlPageRequest,
            ) -> PortFuture<'_, BootstrapContext> {
                self.inner.bootstrap_context(ctx, episode, space, page)
            }
            fn ability_mute_filter(&self, ctx: AccountContext) -> PortFuture<'_, notarium_core::ports::AbilityMuteFilter> {
                self.inner.ability_mute_filter(ctx)
            }
            fn list_ability_mutes(
                &self,
                ctx: AccountContext,
            ) -> PortFuture<'_, BTreeSet<AbilityIdentity>> {
                self.inner.list_ability_mutes(ctx)
            }
            fn set_ability_mute(
                &self,
                ctx: AccountContext,
                request: AccountMutation<SetAbilityMute>,
            ) -> PortFuture<'_, ControlCommit<SetAbilityMute>> {
                self.inner.set_ability_mute(ctx, request)
            }
            fn narrow_auth_for_provider(
                &self,
                ctx: AccountContext,
                request: NarrowProviderAuth,
            ) -> PortFuture<'_, EngineAuthContext> {
                self.inner.narrow_auth_for_provider(ctx, request)
            }
            fn lookup_mcp_dedup(
                &self,
                ctx: AccountContext,
                key: McpDedupKey,
            ) -> PortFuture<'_, Option<McpDedupHit>> {
                self.inner.lookup_mcp_dedup(ctx, key)
            }
            fn record_mcp_dedup(
                &self,
                ctx: AccountContext,
                record: McpDedupRecord,
            ) -> PortFuture<'_, McpDedupHit> {
                let inner = self.inner.clone();
                let tentative_records = self.tentative_records.clone();
                let lock_hook = self.lock_after_nth_tentative.clone();
                Box::pin(async move {
                    let is_tentative = record.tentative;
                    let hit = inner.record_mcp_dedup(ctx, record).await?;
                    if is_tentative {
                        let nth = tentative_records
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                            + 1;
                        let trigger = {
                            let mut guard = lock_hook.lock().unwrap();
                            if guard.as_ref().is_some_and(|t| t.nth == nth) {
                                guard.take()
                            } else {
                                None
                            }
                        };
                        if let Some(t) = trigger {
                            t.canonical
                                .set_folder_write_lock(t.ctx, t.folder, true)
                                .await
                                .expect("lock folder immediately after tentative plan write");
                        }
                    }
                    Ok(hit)
                })
            }
            fn abort_tentative_mcp_dedup(
                &self,
                ctx: MaintenanceContext,
                owner: PrincipalId,
                actor: String,
                keys: Vec<CommandKey>,
                owner_call: RequestId,
            ) -> PortFuture<'_, ()> {
                self.aborted_tentatives
                    .fetch_add(keys.len(), std::sync::atomic::Ordering::SeqCst);
                self.inner
                    .abort_tentative_mcp_dedup(ctx, owner, actor, keys, owner_call)
            }
            fn inspect_memory_target(
                &self,
                ctx: AccountContext,
                target: MemoryTarget,
                category: String,
            ) -> PortFuture<'_, MemoryTargetSnapshot> {
                self.inner.inspect_memory_target(ctx, target, category)
            }
            fn create_schedule(
                &self,
                ctx: AccountContext,
                request: AccountMutation<CreateSchedule>,
            ) -> PortFuture<'_, ControlCommit<AgentSchedule>> {
                self.inner.create_schedule(ctx, request)
            }
            fn schedule_ability_candidate(
                &self,
                ctx: AccountContext,
                selection: ScheduleAbilitySelection,
            ) -> PortFuture<'_, ScheduleAbilityCandidate> {
                self.inner.schedule_ability_candidate(ctx, selection)
            }
            fn get_schedule(
                &self,
                ctx: SpaceContext,
                schedule: ScheduleId,
            ) -> PortFuture<'_, AgentSchedule> {
                self.inner.get_schedule(ctx, schedule)
            }
            fn list_schedules(
                &self,
                ctx: SpaceContext,
                page: ControlPageRequest,
            ) -> PortFuture<'_, ControlPage<AgentSchedule>> {
                self.inner.list_schedules(ctx, page)
            }
            fn update_schedule(
                &self,
                ctx: AccountContext,
                request: AccountMutation<UpdateSchedule>,
            ) -> PortFuture<'_, ControlCommit<AgentSchedule>> {
                self.inner.update_schedule(ctx, request)
            }
            fn delete_schedule(
                &self,
                ctx: AccountContext,
                request: AccountMutation<DeleteSchedule>,
            ) -> PortFuture<'_, ControlCommit<()>> {
                self.inner.delete_schedule(ctx, request)
            }
            fn list_due_schedules(
                &self,
                ctx: MaintenanceContext,
                now: Timestamp,
                page: ControlPageRequest,
            ) -> PortFuture<'_, ControlPage<AgentSchedule>> {
                self.inner.list_due_schedules(ctx, now, page)
            }
            fn list_expired_schedule_runs(
                &self,
                ctx: MaintenanceContext,
                now: Timestamp,
                page: ControlPageRequest,
            ) -> PortFuture<'_, ControlPage<ScheduleRunReceipt>> {
                self.inner.list_expired_schedule_runs(ctx, now, page)
            }
            fn get_schedule_run(
                &self,
                ctx: ScheduleRunContext,
                schedule: ScheduleId,
                run: AgentRunId,
            ) -> PortFuture<'_, ScheduleRunReceipt> {
                self.inner.get_schedule_run(ctx, schedule, run)
            }
            fn list_schedule_runs(
                &self,
                ctx: ScheduleRunContext,
                schedule: ScheduleId,
                page: ControlPageRequest,
            ) -> PortFuture<'_, ControlPage<ScheduleRunReceipt>> {
                self.inner.list_schedule_runs(ctx, schedule, page)
            }
            fn claim_schedule(
                &self,
                ctx: MaintenanceContext,
                request: ClaimSchedule,
            ) -> PortFuture<'_, ScheduleClaim> {
                self.inner.claim_schedule(ctx, request)
            }
            fn record_schedule_result(
                &self,
                ctx: MaintenanceContext,
                result: ScheduleResult,
            ) -> PortFuture<'_, ScheduleRunReceipt> {
                self.inner.record_schedule_result(ctx, result)
            }
            fn ensure_run_inactive(
                &self,
                ctx: AccountContext,
                space: SpaceId,
                run: AgentRunId,
            ) -> PortFuture<'_, ()> {
                self.inner.ensure_run_inactive(ctx, space, run)
            }
            fn select_provider(
                &self,
                ctx: SpaceContext,
                request: SelectProvider,
            ) -> PortFuture<'_, ProviderSelection> {
                self.inner.select_provider(ctx, request)
            }
            fn update_provider_preference(
                &self,
                ctx: AccountContext,
                request: AccountMutation<SetProviderPreference>,
            ) -> PortFuture<'_, ControlCommit<SetProviderPreference>> {
                self.inner.update_provider_preference(ctx, request)
            }
            fn complete(
                &self,
                ctx: SpaceContext,
                request: CompletionRequest,
            ) -> PortFuture<'_, Box<dyn PortStream<CompletionEvent>>> {
                self.inner.complete(ctx, request)
            }
        }
        let tentative_writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let aborted_tentatives = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let get_episode_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lock_after_nth_tentative = Arc::new(std::sync::Mutex::new(None));
        let counting_dedup_reg = ToolRegistry::new(
            Arc::new(CountingDedupControl {
                inner: real_control.clone(),
                tentative_records: tentative_writes.clone(),
                aborted_tentatives: aborted_tentatives.clone(),
                get_episode_calls: get_episode_calls.clone(),
                lock_after_nth_tentative: lock_after_nth_tentative.clone(),
            }),
            real_catalog.clone(),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            fixture.control.clone(),
        );
        let mv_conflict_err = counting_dedup_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 42, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "move_folder",
                json!({
                    "project": shared_proj_handle,
                    "folder": "mv-audit-src",
                    "toFolder": "mv-audit-dst",
                }),
            )
            .await;
        assert!(
            matches!(
                mv_conflict_err,
                Err(PortError::Domain(DomainError::PathConflict { .. }))
            ),
            "pg={pg}: move_folder into folder with colliding sibling must fail PathConflict, got {:?}",
            mv_conflict_err.err()
        );
        assert_eq!(
            tentative_writes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "pg={pg}: move_folder PathConflict must never invoke record_mcp_dedup(tentative=true)"
        );
        // `list_notes` with `session` (NO explicit `project`) must fetch the episode
        // at most once on BOTH page 1 and cursor continuation.
        box_step(|| async {
            let ln_ep = local
                .registry
                .call_tool(
                    McpInvocationContext {
                        account: human.clone(),
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([
                            0xEC, 42, 40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    "start_session",
                    json!({ "project": shared_proj_handle }),
                )
                .await
                .expect("start_session for list_notes session continuation check")
                .structured_content["session"]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            for idx in 1u8..=2 {
                local
                    .registry
                    .call_tool(
                        McpInvocationContext {
                            account: human.clone(),
                            target: EgressTarget::ExternalMcp,
                            request_key: CommandKey::from_bytes([
                                0xEC, 42, 41, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                            ]),
                        },
                        "create_note",
                        json!({
                            "project": shared_proj_handle,
                            "title": format!("Session Page Note {idx}"),
                            "body": format!("Body {idx}\n"),
                        }),
                    )
                    .await
                    .unwrap();
            }
            get_episode_calls.store(0, std::sync::atomic::Ordering::SeqCst);
            let ln_sess_p1 = counting_dedup_reg
                .call_tool(
                    McpInvocationContext {
                        account: human.clone(),
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([
                            0xEC, 42, 42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    "list_notes",
                    json!({ "session": ln_ep, "limit": 1 }),
                )
                .await
                .expect("list_notes(session) page 1")
                .structured_content;
            assert!(
                get_episode_calls.load(std::sync::atomic::Ordering::SeqCst) <= 1,
                "pg={pg}: list_notes(session) page 1 must call get_episode at most once"
            );
            let ln_sess_cursor = ln_sess_p1["nextCursor"]
                .as_str()
                .expect("list_notes(session) page 1 must emit nextCursor");
            get_episode_calls.store(0, std::sync::atomic::Ordering::SeqCst);
            let _ln_sess_p2 = counting_dedup_reg
                .call_tool(
                    McpInvocationContext {
                        account: human.clone(),
                        target: EgressTarget::ExternalMcp,
                        request_key: CommandKey::from_bytes([
                            0xEC, 42, 43, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    "list_notes",
                    json!({ "session": ln_ep, "limit": 1, "cursor": ln_sess_cursor }),
                )
                .await
                .expect("list_notes(session, cursor) page 2");
            assert!(
                get_episode_calls.load(std::sync::atomic::Ordering::SeqCst) <= 1,
                "pg={pg}: list_notes(session, cursor) continuation must call get_episode at most once"
            );
        })
        .await;
        let rn_conflict_err = counting_dedup_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 42, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "rename_folder",
                json!({
                    "project": shared_proj_handle,
                    "folder": "mv-audit-src",
                    "name": "mv-audit-dst",
                }),
            )
            .await;
        assert!(
            matches!(
                rn_conflict_err,
                Err(PortError::Domain(DomainError::PathConflict { .. }))
            ),
            "pg={pg}: rename_folder onto existing sibling must fail PathConflict, got {:?}",
            rn_conflict_err.err()
        );
        assert_eq!(
            tentative_writes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "pg={pg}: rename_folder PathConflict must never invoke record_mcp_dedup(tentative=true)"
        );
        let rp_abilities_err = counting_dedup_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 42, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "rename_project",
                json!({
                    "project": shared_proj_handle,
                    "slug": ".abilities",
                }),
            )
            .await;
        assert!(
            matches!(
                rp_abilities_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidPathComponent
            ),
            "pg={pg}: rename_project to .abilities must fail InvalidPathComponent, got {:?}",
            rp_abilities_err.err()
        );
        let rp_conflict_err = counting_dedup_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 42, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "rename_project",
                json!({
                    "project": shared_proj_handle,
                    "slug": "other-proj",
                }),
            )
            .await;
        assert!(
            matches!(
                rp_conflict_err,
                Err(PortError::Domain(DomainError::PathConflict { .. }))
            ),
            "pg={pg}: rename_project onto existing project slug must fail PathConflict, got {:?}",
            rp_conflict_err.err()
        );
        assert_eq!(
            tentative_writes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "pg={pg}: rejected rename_project must never invoke record_mcp_dedup(tentative=true)"
        );

        // 2b. `move_folder` replay mid-call `project_root` narrowing & `rename_project` mid-call
        //     `project_root` narrowing onto the SAME project (violating `space_wide`).
        let mv_replay_key =
            CommandKey::from_bytes([0xEC, 42, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: mv_replay_key.clone(),
                },
                "move_folder",
                json!({
                    "project": shared_proj_handle,
                    "folder": "mv-audit-src",
                    "toFolder": "",
                }),
            )
            .await
            .unwrap();
        let mv_rev = make_revoking_registry(vec![
            human.auth().clone(),
            shared_pinned_other.clone(),
        ]);
        let mv_replay_err = mv_rev
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: mv_replay_key,
                },
                "move_folder",
                json!({
                    "project": shared_proj_handle,
                    "folder": "mv-audit-src",
                    "toFolder": "",
                }),
            )
            .await;
        assert!(
            matches!(
                mv_replay_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: move_folder replay must fail ResourceNotFound on mid-call project_root narrowing, got {:?}",
            mv_replay_err.err()
        );
        let rp_rev = make_revoking_registry(vec![
            human.auth().clone(),
            shared_pinned_team.clone(),
        ]);
        let rp_narrow_err = rp_rev
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 42, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "rename_project",
                json!({
                    "project": shared_proj_handle,
                    "slug": "team-proj",
                }),
            )
            .await;
        assert!(
            matches!(
                rp_narrow_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: rename_project must fail ResourceNotFound when narrowed to project_root mid-call, got {:?}",
            rp_narrow_err.err()
        );
        box_step(|| async {
        // 3. `create_notes` replay returning `Ok({ results: [{ ok: false, error: "path_conflict" }] })`
        //    must reject mid-call `project_root` narrowing AND `UserDoc` removal.
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 43, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_note",
                json!({
                    "project": shared_proj_handle,
                    "title": "Existing Batch Target",
                    "fileName": "dup-batch.md",
                    "body": "Existing.\n",
                }),
            )
            .await
            .unwrap();
        let batch_conflict_key =
            CommandKey::from_bytes([0xEC, 43, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let batch_first = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: batch_conflict_key.clone(),
                },
                "create_notes",
                json!({
                    "project": shared_proj_handle,
                    "notes": [{
                        "title": "Colliding Batch Item",
                        "fileName": "dup-batch.md",
                        "body": "Conflict.\n",
                    }],
                }),
            )
            .await
            .unwrap();
        assert_eq!(batch_first.structured_content["results"][0]["ok"], false);
        assert_eq!(
            batch_first.structured_content["results"][0]["error"],
            "path_conflict"
        );
        for (idx, fresh_after) in [
            (1u8, shared_pinned_other.clone()),
            (2u8, shared_no_userdoc.clone()),
        ] {
            let batch_rev = make_revoking_registry(vec![human.auth().clone(), fresh_after]);
            let batch_replay_err = batch_rev
                .call_tool(
                    McpInvocationContext {
                        account: human.clone(),
                        target: EgressTarget::ExternalMcp,
                        request_key: batch_conflict_key.clone(),
                    },
                    "create_notes",
                    json!({
                        "project": shared_proj_handle,
                        "notes": [{
                            "title": "Colliding Batch Item",
                            "fileName": "dup-batch.md",
                            "body": "Conflict.\n",
                        }],
                    }),
                )
                .await;
            assert!(
                matches!(
                    batch_replay_err,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                ),
                "pg={pg}: create_notes path_conflict replay ({idx}) must fail ResourceNotFound on mid-call narrowing, got {:?}",
                batch_replay_err.err()
            );
        }

        // 4. `create_note` pre-journal checks: existing `folderPage` cover note and bad `links.to`
        //    must fail before journaling `create_project`.
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 44, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_note",
                json!({
                    "project": shared_proj_handle,
                    "path": "mv-audit-src",
                    "folderPage": true,
                    "title": "Folder Cover",
                    "body": "Cover.\n",
                }),
            )
            .await
            .unwrap();
        let cn_plans_before = fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_note' AND safe_result<>'true'")
            .await;
        tentative_writes.store(0, std::sync::atomic::Ordering::SeqCst);
        let dup_cover_err = counting_dedup_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 44, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_note",
                json!({
                    "project": shared_proj_handle,
                    "path": "mv-audit-src",
                    "folderPage": true,
                    "title": "Second Cover",
                    "body": "Conflict.\n",
                }),
            )
            .await;
        assert!(
            matches!(
                dup_cover_err,
                Err(PortError::Domain(DomainError::PathConflict { .. }))
            ),
            "pg={pg}: duplicate folderPage create_note must fail PathConflict, got {:?}",
            dup_cover_err.err()
        );
        let bad_link_err = counting_dedup_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 44, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_note",
                json!({
                    "project": shared_proj_handle,
                    "title": "Bad Link Target",
                    "body": "Link.\n",
                    "links": [{
                        "relation": "relates_to",
                        "to": NoteId::from_bytes([0xFE; 16]).as_str(),
                    }],
                }),
            )
            .await;
        assert!(
            matches!(
                bad_link_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: create_note with missing links.to must fail ResourceNotFound, got {:?}",
            bad_link_err.err()
        );
        assert_eq!(
            tentative_writes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "pg={pg}: rejected folderPage conflict and missing links.to must never invoke record_mcp_dedup(tentative=true)"
        );
        assert_eq!(
            fixture
                .storage
                .observer
                .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_note' AND safe_result<>'true'")
                .await,
            cn_plans_before,
            "pg={pg}: rejected folderPage conflict and missing links.to must not journal create_project"
        );

        // 5a. `edit_ability(muted: true)` replay must audit `Skill` and `space_wide`.
        let canonical_skill_ref = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "name": "mute-replay-skill",
                    "scope": { "kind": "space", "space": shared_rec.slug },
                    "instructions": "Skill used to test mute replay revalidation.",
                }),
            )
            .await
            .unwrap()
            .structured_content["ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let mute_replay_key =
            CommandKey::from_bytes([0xEC, 45, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: mute_replay_key.clone(),
                },
                "edit_ability",
                json!({ "ref": canonical_skill_ref, "muted": true }),
            )
            .await
            .unwrap();
        for (idx, fresh_after) in [
            (1u8, shared_no_skill.clone()),
            (2u8, shared_pinned_team.clone()),
        ] {
            let mute_rev = make_revoking_registry(vec![human.auth().clone(), fresh_after]);
            let mute_replay_err = mute_rev
                .call_tool(
                    McpInvocationContext {
                        account: human.clone(),
                        target: EgressTarget::ExternalMcp,
                        request_key: mute_replay_key.clone(),
                    },
                    "edit_ability",
                    json!({ "ref": canonical_skill_ref, "muted": true }),
                )
                .await;
            assert!(
                matches!(
                    mute_replay_err,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                ),
                "pg={pg}: edit_ability(muted) replay ({idx}) must fail ResourceNotFound on mid-call Skill/space_wide removal, got {:?}",
                mute_replay_err.err()
            );
        }
        // Clean up mute so later tests stay unaffected.
        local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 45, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "edit_ability",
                json!({ "ref": canonical_skill_ref, "muted": false }),
            )
            .await
            .unwrap();

        // 5b. `preview_proposed_diff` for `ProposedAction::Memory` must audit `AgentMemory`
        //     on the detached human context and fail closed if `AgentMemory` is removed mid-call.
        let mem_head = fixture
            .canonical
            .read_chat(
                personal_scope.clone(),
                ChatRead {
                    thread: prop_thread.clone(),
                    leaf: link_tool_entry.value.seq,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(1).unwrap(),
                },
            )
            .await
            .unwrap()
            .thread
            .head;
        let mem_call_key =
            CommandKey::from_bytes([0xEC, 46, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let mem_args = json!({
            "project": shared_proj_handle,
            "category": "decisions",
            "observation": "Prefers concise diffs.",
        });
        let mem_run_ctx = SpaceContext::new(
            prop_run_auth.clone(),
            personal_scope.scope().clone(),
            budget(),
        )
        .unwrap();
        let mem_model = fixture
            .canonical
            .append_chat(
                mem_run_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xEC, 46, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xE8; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: prop_thread.clone(),
                        parent: mem_head,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text("Proposing memory".into()),
                        tool_calls: vec![ProviderToolCall {
                            id: ProviderToolCallId::new(mem_call_key.as_str().into()).unwrap(),
                            name: "remember_about_project".into(),
                            arguments: mem_args
                                .as_object()
                                .unwrap()
                                .clone()
                                .into_iter()
                                .collect(),
                        }],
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
            .unwrap();
        let mem_prep = local
            .registry
            .call_personal_tool(
                McpInvocationContext {
                    account: AccountContext::new(prop_run_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: None,
                    },
                    request_key: mem_call_key.clone(),
                },
                PersonalToolInvocation {
                    source: personal_scope.scope().clone(),
                    thread: prop_thread.clone(),
                    leaf: mem_model.value.seq,
                    owner: human.clone(),
                },
                "remember_about_project",
                mem_args,
            )
            .await
            .unwrap();
        let mem_proposal = mem_prep.proposal().expect("memory tool produces proposal");
        let mem_entry = fixture
            .canonical
            .append_chat(
                mem_run_ctx,
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xEC, 46, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xE9; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: prop_thread.clone(),
                        parent: mem_model.value.seq,
                        kind: ChatEntryKind::Tool {
                            call_id: mem_call_key,
                        },
                        body: ChatInputBody::Text(mem_prep.content[0].text.clone()),
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: Some(mem_prep.egress.clone()),
                        interruption: None,
                        proposed_diff: Some(mem_proposal.envelope().to_owned()),
                        proposed_effect: Some(mem_proposal.effect()),
                        referenced_notes: Vec::new(),
                        tainted: true,
                    },
                },
            )
            .await
            .unwrap();
        let mem_confirm_req = ConfirmProposedDiff {
            source: personal_scope.scope().clone(),
            thread: prop_thread.clone(),
            entry: mem_entry.value.seq,
            proposal: mem_proposal.id(),
        };
        local
            .registry
            .preview_proposed_diff(human.clone(), mem_confirm_req.clone())
            .await
            .expect("memory proposal preview must succeed when AgentMemory is readable");
        let mem_preview_rev = make_revoking_registry(vec![
            human.auth().clone(),
            shared_no_memory,
        ]);
        let mem_preview_err = mem_preview_rev
            .preview_proposed_diff(human.clone(), mem_confirm_req.clone())
            .await;
        assert!(
            matches!(
                mem_preview_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: preview_proposed_diff(Memory) must fail ResourceNotFound when AgentMemory is removed mid-call, got {:?}",
            mem_preview_err.err()
        );

        // 5c. `preview_proposed_diff(Memory)` must fail `SpaceReadOnly` when `write_classes`
        //     lacks `AgentMemory` (even when `AgentMemory` remains readable and role is Editor/Owner).
        let shared_no_memory_write = {
            let mut grants = human.auth().spaces().clone();
            grants
                .get_mut(&shared_s.history.space_id)
                .unwrap()
                .write_classes
                .remove(&DocClass::AgentMemory);
            EngineAuthContext::for_human(
                VerifiedHuman::attest(
                    owner_id.clone(),
                    human.auth().grant().clone(),
                    grants,
                    human.auth().has_cap(notarium_core::auth::Cap::AbilityWrite),
                )
                .with_human_management(true)
                .with_instance_space(human.auth().instance_space().cloned())
                .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
            )
        };
        let mem_preview_ro_rev = make_revoking_registry(vec![
            human.auth().clone(),
            shared_no_memory_write,
        ]);
        let mem_preview_ro_err = mem_preview_ro_rev
            .preview_proposed_diff(human.clone(), mem_confirm_req)
            .await;
        assert!(
            matches!(
                mem_preview_ro_err,
                Err(PortError::Domain(DomainError::SpaceReadOnly))
            ),
            "pg={pg}: preview_proposed_diff(Memory) must fail SpaceReadOnly when AgentMemory write_class is removed, got {:?}",
            mem_preview_ro_err.err()
        );

        // 6. Linearizable `mcp_dedup` tentative plan lifecycle:
        //    (a) deterministic pre-commit `DomainError` aborts tentative plans while preserving `"invocation"`;
        //    (b) solo tentative plan can only be aborted by its creator `owner_call`;
        //    (c) concurrent reader (`caller != owner_call`) promotes `'tentative' -> 'shared'`
        //        so creator abort never deletes a plan another caller has already observed.
        let edit_target = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 47, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_note",
                json!({
                    "project": shared_proj_handle,
                    "title": "Tentative Abort Target",
                    "body": "Original content.\n",
                }),
            )
            .await
            .unwrap();
        let edit_target_id = edit_target.structured_content["noteId"]
            .as_str()
            .unwrap()
            .to_owned();
        let edit_plans_before = fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_note' AND safe_result<>'true'")
            .await;
        let bad_edit_key =
            CommandKey::from_bytes([0xEC, 47, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let bad_edit_err = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: bad_edit_key.clone(),
                },
                "edit_note",
                json!({
                    "ref": edit_target_id,
                    "operation": "findReplace",
                    "find": "nonexistent-needle",
                    "content": "x",
                }),
            )
            .await;
        assert!(
            matches!(
                bad_edit_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: unmatched findReplace must fail ResourceNotFound, got {:?}",
            bad_edit_err.err()
        );
        assert_eq!(
            fixture
                .storage
                .observer
                .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='edit_note' AND safe_result<>'true'")
                .await,
            edit_plans_before,
            "pg={pg}: deterministic pre-commit edit_note failure must leave zero tentative plan rows"
        );
        let reused_err = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: bad_edit_key,
                },
                "edit_note",
                json!({
                    "ref": edit_target_id,
                    "operation": "append",
                    "content": "Different payload on same request key.\n",
                }),
            )
            .await;
        assert!(
            matches!(
                reused_err,
                Err(PortError::Domain(DomainError::IdempotencyKeyReused))
            ),
            "pg={pg}: committed invocation row must survive tentative plan abort and enforce IdempotencyKeyReused, got {:?}",
            reused_err.err()
        );

        let call_a = RequestId::from_bytes([0xEC, 47, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let call_b = RequestId::from_bytes([0xEC, 47, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let dedup_actor = human.auth().grant().as_str().to_owned();
        let dedup_hash = ContentDigest::from_bytes([0x7A; 32]);
        let k_solo = CommandKey::from_bytes([0xEC, 47, 12, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let k_shared =
            CommandKey::from_bytes([0xEC, 47, 13, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let maint = || MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
            budget: budget(),
        };
        for key in [&k_solo, &k_shared] {
            let rec = real_control
                .record_mcp_dedup(
                    human.clone(),
                    notarium_core::ports::McpDedupRecord {
                        key: notarium_core::ports::McpDedupKey {
                            actor: dedup_actor.clone(),
                            request_key: key.clone(),
                            request_hash: dedup_hash,
                            operation: "tentative_lifecycle".into(),
                            caller: Some(call_a.clone()),
                        },
                        safe_result: "{\"ok\":true}".into(),
                        effect: notarium_core::ports::AgentEffect::None,
                        ttl_ms: 60_000,
                        tentative: true,
                    },
                )
                .await
                .unwrap();
            assert!(!rec.replayed);
        }
        // Wrong caller abort must NOT delete `k_solo`.
        real_control
            .abort_tentative_mcp_dedup(
                maint(),
                owner_id.clone(),
                dedup_actor.clone(),
                vec![k_solo.clone()],
                call_b.clone(),
            )
            .await
            .unwrap();
        assert!(
            real_control
                .lookup_mcp_dedup(
                    human.clone(),
                    notarium_core::ports::McpDedupKey {
                        actor: dedup_actor.clone(),
                        request_key: k_solo.clone(),
                        request_hash: dedup_hash,
                        operation: "tentative_lifecycle".into(),
                        caller: Some(call_a.clone()),
                    },
                )
                .await
                .unwrap()
                .is_some(),
            "pg={pg}: abort from a different call_id must not delete creator's tentative plan"
        );
        // Creator abort deletes unshared `k_solo`.
        real_control
            .abort_tentative_mcp_dedup(
                maint(),
                owner_id.clone(),
                dedup_actor.clone(),
                vec![k_solo.clone()],
                call_a.clone(),
            )
            .await
            .unwrap();
        assert!(
            real_control
                .lookup_mcp_dedup(
                    human.clone(),
                    notarium_core::ports::McpDedupKey {
                        actor: dedup_actor.clone(),
                        request_key: k_solo,
                        request_hash: dedup_hash,
                        operation: "tentative_lifecycle".into(),
                        caller: Some(call_a.clone()),
                    },
                )
                .await
                .unwrap()
                .is_none(),
            "pg={pg}: creator abort must delete unshared tentative plan"
        );
        // Concurrent reader `call_b` promotes `k_shared` from `'tentative'` -> `'shared'`;
        // subsequent creator abort by `call_a` must leave `k_shared` intact.
        let shared_hit = real_control
            .lookup_mcp_dedup(
                human.clone(),
                notarium_core::ports::McpDedupKey {
                    actor: dedup_actor.clone(),
                    request_key: k_shared.clone(),
                    request_hash: dedup_hash,
                    operation: "tentative_lifecycle".into(),
                    caller: Some(call_b.clone()),
                },
            )
            .await
            .unwrap();
        assert!(shared_hit.is_some());
        real_control
            .abort_tentative_mcp_dedup(
                maint(),
                owner_id.clone(),
                dedup_actor.clone(),
                vec![k_shared.clone()],
                call_a,
            )
            .await
            .unwrap();
        assert!(
            real_control
                .lookup_mcp_dedup(
                    human.clone(),
                    notarium_core::ports::McpDedupKey {
                        actor: dedup_actor.clone(),
                        request_key: k_shared,
                        request_hash: dedup_hash,
                        operation: "tentative_lifecycle".into(),
                        caller: Some(call_b),
                    },
                )
                .await
                .unwrap()
                .is_some(),
            "pg={pg}: creator abort must never delete a tentative plan already promoted to shared"
        );
        // (d) Monotonic `tentative -> committed` promotion via `record_mcp_dedup(tentative=false)`
        //     must prevent creator abort from deleting the finalized row.
        let k_promoted =
            CommandKey::from_bytes([0xEC, 47, 14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let call_c = RequestId::from_bytes([0xEC, 47, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        real_control
            .record_mcp_dedup(
                human.clone(),
                notarium_core::ports::McpDedupRecord {
                    key: notarium_core::ports::McpDedupKey {
                        actor: dedup_actor.clone(),
                        request_key: k_promoted.clone(),
                        request_hash: dedup_hash,
                        operation: "tentative_lifecycle".into(),
                        caller: Some(call_c.clone()),
                    },
                    safe_result: "{\"ok\":true}".into(),
                    effect: notarium_core::ports::AgentEffect::None,
                    ttl_ms: 60_000,
                    tentative: true,
                },
            )
            .await
            .unwrap();
        real_control
            .record_mcp_dedup(
                human.clone(),
                notarium_core::ports::McpDedupRecord {
                    key: notarium_core::ports::McpDedupKey {
                        actor: dedup_actor.clone(),
                        request_key: k_promoted.clone(),
                        request_hash: dedup_hash,
                        operation: "tentative_lifecycle".into(),
                        caller: Some(call_c.clone()),
                    },
                    safe_result: "{\"ok\":true}".into(),
                    effect: notarium_core::ports::AgentEffect::None,
                    ttl_ms: 60_000,
                    tentative: false,
                },
            )
            .await
            .unwrap();
        real_control
            .abort_tentative_mcp_dedup(
                maint(),
                owner_id.clone(),
                dedup_actor.clone(),
                vec![k_promoted.clone()],
                call_c.clone(),
            )
            .await
            .unwrap();
        assert!(
            real_control
                .lookup_mcp_dedup(
                    human.clone(),
                    notarium_core::ports::McpDedupKey {
                        actor: dedup_actor,
                        request_key: k_promoted,
                        request_hash: dedup_hash,
                        operation: "tentative_lifecycle".into(),
                        caller: Some(call_c),
                    },
                )
                .await
                .unwrap()
                .is_some(),
            "pg={pg}: creator abort must never delete a key promoted from tentative to committed"
        );

        // (e) Batch `create_notes` all-items-failed (`PathConflict` on item with `idempotencyKey`
        //     + `links: [{to}]`) must abort both item `create_link_targets` and batch `create_project`
        //     so zero tentative rows remain and retrying the item key with a free filename succeeds.
        let cn_plans_before = fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_notes' AND safe_result<>'true'")
            .await;
        let cn_fail_res = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 47, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_notes",
                json!({
                    "project": shared_proj_handle,
                    "notes": [{
                        "title": "Tentative Abort Target",
                        "body": "Collides with existing slug.\n",
                        "idempotencyKey": "batch-item-k0-abort",
                        "links": [{ "relation": "relates_to", "to": edit_target_id }],
                    }],
                }),
            )
            .await
            .unwrap();
        assert_eq!(cn_fail_res.structured_content["results"][0]["ok"], json!(false));
        assert_eq!(
            fixture
                .storage
                .observer
                .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='create_notes' AND safe_result<>'true'")
                .await,
            cn_plans_before,
            "pg={pg}: all-failed create_notes batch must abort create_project and item create_link_targets"
        );
        let cn_retry_ok = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 47, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_notes",
                json!({
                    "project": shared_proj_handle,
                    "notes": [{
                        "title": "Tentative Abort Retry Free",
                        "body": "Now succeeds without IdempotencyKeyReused.\n",
                        "idempotencyKey": "batch-item-k0-abort",
                        "links": [{ "relation": "relates_to", "to": edit_target_id }],
                    }],
                }),
            )
            .await
            .expect("retrying aborted item-level idempotencyKey with fixed title must succeed");
        assert_eq!(cn_retry_ok.structured_content["results"][0]["ok"], json!(true));

        // (f) Batch `link_many` absorbing per-item domain rejections MUST abort failed
        //     `link-route-*` plans AFTER they were actually persisted in `mcp_dedup`, while
        //     preserving the neighboring committed item's plan.
        let lm_plans_before = fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='link_many' AND safe_result<>'true'")
            .await;
        let locked_lm_dir =
            FolderId::from_bytes([0xEC, 47, 22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: shared_s.history.clone(),
                active_epoch: shared_rec.active_epoch,
                folder_id: locked_lm_dir.clone(),
                parent: Some(shared_proj_id.clone()),
                slug: "lm-abort-dir".into(),
                display_name: "LM Abort Dir".into(),
                is_project: false,
                project_slug: None,
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let lm_ok_src = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 47, 22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                },
                "create_note",
                json!({
                    "project": shared_proj_handle,
                    "title": "Link Many Committed Sibling",
                    "body": "Sibling body.\n",
                }),
            )
            .await
            .unwrap();
        let lm_ok_src_id = lm_ok_src.structured_content["noteId"]
            .as_str()
            .unwrap()
            .to_owned();
        let lm_src = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 47, 23, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_note",
                json!({
                    "project": shared_proj_handle,
                    "path": "lm-abort-dir",
                    "title": "Link Many Abort Source",
                    "body": "Body.\n",
                }),
            )
            .await
            .unwrap();
        let lm_src_id = lm_src.structured_content["noteId"].as_str().unwrap().to_owned();
        let shared_owner_ctx =
            SpaceContext::new(human.auth().clone(), shared_s.history.clone(), budget()).unwrap();
        // Keep `locked_lm_dir` UNLOCKED during planning so `link-route-1` is genuinely written
        // to `mcp_dedup`, then lock `locked_lm_dir` immediately after the 2nd tentative plan write
        // so canonical commit for item 1 fails with `SpaceReadOnly` while item 0 succeeds.
        tentative_writes.store(0, std::sync::atomic::Ordering::SeqCst);
        aborted_tentatives.store(0, std::sync::atomic::Ordering::SeqCst);
        *lock_after_nth_tentative.lock().unwrap() = Some(TentativeLockTrigger {
            nth: 2,
            canonical: fixture.canonical.clone(),
            ctx: shared_owner_ctx.clone(),
            folder: locked_lm_dir.clone(),
        });
        let lm_res = counting_dedup_reg
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xEC, 47, 24, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "link_many",
                json!({
                    "links": [
                        {
                            "from": lm_ok_src_id,
                            "to": edit_target_id,
                            "relation": "relates_to",
                        },
                        {
                            "from": lm_src_id,
                            "to": edit_target_id,
                            "relation": "relates_to",
                        },
                    ],
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            lm_res.structured_content["results"][0]["ok"],
            json!(true),
            "pg={pg}: sibling item 0 must commit cleanly"
        );
        assert_eq!(
            lm_res.structured_content["results"][1]["ok"],
            json!(false),
            "pg={pg}: item 1 must report absorbed failure"
        );
        assert_eq!(
            lm_res.structured_content["results"][1]["error"],
            json!("space_read_only"),
            "pg={pg}: item 1 must fail with exact space_read_only after post-plan lock, got {:?}",
            lm_res.structured_content
        );
        assert_eq!(
            tentative_writes.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "pg={pg}: both link-route-0 and link-route-1 must have been genuinely inserted into mcp_dedup before commit"
        );
        assert_eq!(
            aborted_tentatives.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "pg={pg}: per-item cleanup must call abort_tentative_mcp_dedup for the failed link-route-1 key"
        );
        assert_eq!(
            fixture
                .storage
                .observer
                .count("SELECT COUNT(*) FROM mcp_dedup WHERE operation='link_many' AND safe_result<>'true'")
                .await,
            lm_plans_before + 1,
            "pg={pg}: link_many must retain committed item 0 plan while deleting aborted item 1 plan"
        );
        fixture
            .canonical
            .set_folder_write_lock(shared_owner_ctx.clone(), locked_lm_dir, false)
            .await
            .unwrap();
        })
        .await;
    })
    .await;

    // `BranchEgressScope { system_ability: true }` must fail closed in `acquire_egress`
    // for callers with `can_view_any_system_ability() == false` (e.g., `Skill`-less
    // `AgentRun` or `Keeper` without pinned system abilities) while succeeding for
    // authorized callers.
    let sys_scope_thread =
        ChatThreadId::from_bytes([0xEC, 34, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEC, 34, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xE4; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: sys_scope_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "System Ability Egress Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let sys_run_id = AgentRunId::from_bytes([0xEC, 35, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let sys_run_auth = human
        .auth()
        .for_agent_run(
            sys_run_id.clone(),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let sys_run_ctx = SpaceContext::new(
        sys_run_auth.clone(),
        personal_scope.scope().clone(),
        budget(),
    )
    .unwrap();
    fixture
        .canonical
        .claim_active_run(
            sys_run_ctx.clone(),
            notarium_core::ports::ClaimChatRun {
                thread: sys_scope_thread.clone(),
                run: sys_run_id,
                expected_leaf: ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    let sys_branch_scope = notarium_core::ports::BranchEgressScope {
        system_ability: true,
        ..Default::default()
    };
    let sys_entry = fixture
        .canonical
        .append_chat(
            sys_run_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xEC, 35, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xE5; 32]),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: sys_scope_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("derived from system ability".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(sys_branch_scope),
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
    let sys_chat_origin = fixture
        .canonical
        .read_chat_contents(
            personal_scope.clone(),
            ChatContentRead {
                thread: sys_scope_thread,
                leaf: sys_entry.seq,
                entries: vec![sys_entry.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();
    let mut sys_lease_ok = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(sys_run_auth, budget()),
            ProviderEgressRequest {
                origins: vec![sys_chat_origin.clone()],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            notarium_core::ports::Cancellation::default(),
        )
        .await
        .expect("pg: Skill-authorized AgentRun must pass acquire_egress for system_ability scope");
    sys_lease_ok.close().await.unwrap();
    let no_skill_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xEC, 36, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            std::collections::BTreeMap::from([(
                personal_scope.scope().space_id.clone(),
                notarium_core::auth::SpaceGrant {
                    role: notarium_core::auth::SpaceRole::Owner,
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    write_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let no_skill_egress_err = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(no_skill_run_auth, budget()),
            ProviderEgressRequest {
                origins: vec![sys_chat_origin],
                primary: personal_scope.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            notarium_core::ports::Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            no_skill_egress_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: Skill-less AgentRun must be rejected on BranchEgressScope.system_ability, got {:?}",
        no_skill_egress_err.err()
    );

    // -------------------------------------------------------------------------
    // 9. Failed project-targeted `search` on a consented foreign Space under
    //    `InAppProvider`:
    //    - A post-boundary domain error (`commits_on_error == true`, e.g.
    //      missing foreign project slug) commits `BranchTaint` and records
    //      the Space witness in `ToolCallFailure.egress`.
    //    - A transient operational failure (`commits_on_error == false`, e.g.
    //      `Cancelled` from a shut-down search runtime) rolls back both
    //      `ToolCallFailure.egress` and `BranchTaint` cleanly.
    // -------------------------------------------------------------------------
    let primary_space_id = personal_scope.scope().space_id.clone();
    let foreign_space_id = shared_s.history.space_id.clone();
    let domain_err_run = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xEE, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
            primary_space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let Err(domain_boxed) = local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(domain_err_run.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xEE, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                ]),
            },
            "search",
            json!({
                "query": "foreign-error-origin",
                "project": format!("{}/missing-foreign-project", shared_s.slug),
            }),
        )
        .await
    else {
        panic!("pg={pg}: search targeting missing project in consented foreign Space must fail");
    };
    let (domain_search_err, domain_failed_egress) = *domain_boxed;
    assert!(
        matches!(
            domain_search_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: missing project in consented foreign Space must return ResourceNotFound, got {domain_search_err:?}"
    );
    assert!(
        domain_err_run.taint().is_tainted(),
        "pg={pg}: domain-error search after observing foreign Space must commit BranchTaint"
    );
    assert!(
        domain_failed_egress.spaces().contains(&foreign_space_id),
        "pg={pg}: domain-error search after observing foreign Space must record Space origin in ToolCallFailure.egress, got {domain_failed_egress:?}"
    );

    search.shutdown().await;
    let err_egress_run = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xEE, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            primary_space_id,
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let Err(boxed_err) = local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(err_egress_run.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xEE, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "search",
            json!({ "query": "foreign-error-origin", "project": shared_proj_handle }),
        )
        .await
    else {
        panic!("pg={pg}: search against shut-down search runtime must fail");
    };
    let (search_err, failed_egress) = *boxed_err;
    assert!(
        !notarium_core::auth::PendingTaint::commits_on_error(&search_err),
        "pg={pg}: shut-down search runtime must return a non-committing operational error, got {search_err:?}"
    );
    assert!(
        !err_egress_run.taint().is_tainted(),
        "pg={pg}: transient/cancelled search error must not commit BranchTaint ({search_err:?})"
    );
    assert!(
        failed_egress.is_empty(),
        "pg={pg}: transient/cancelled search error must roll back ToolCallFailure.egress, got {failed_egress:?}"
    );

    proj_harness.shutdown().await;
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_mcp_schema_fence_mute_cas_and_recent_activity_pagination() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_mcp_schema_fence_mute_cas_and_recent_activity_pagination(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_mcp_schema_fence_mute_cas_and_recent_activity_pagination() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_mcp_schema_fence_mute_cas_and_recent_activity_pagination(true)).await;
}

async fn check_encrypted_export_access(
    fixture: &RuntimeFixture,
    human: &AccountContext,
    personal_scope: &SpaceContext,
    pg: bool,
) {
    let owner_id = fixture.human.auth().principal();
    let no_enc_auth = human
        .auth()
        .restrict_read_classes(
            &personal_scope.scope().space_id,
            &BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
        )
        .unwrap();
    let no_enc_scope =
        SpaceContext::new(no_enc_auth, personal_scope.scope().clone(), budget()).unwrap();
    let register = async |ctx: &SpaceContext| {
        let delegation =
            notarium_core::auth::JobDelegation::capture(ctx.auth(), ctx.scope()).unwrap();
        fixture
            .control
            .register_archive_job(budget(), &delegation)
            .await
            .unwrap()
    };
    let (limited, registration) = register(&no_enc_scope).await;
    let enc_create_denied = fixture
        .canonical
        .create_archive_job(
            limited,
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xFD, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xFD; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::ContentJobKind::Export {
                    notes: vec![],
                    encrypted: true,
                },
            },
            registration,
        )
        .await;
    assert!(
        matches!(
            enc_create_denied,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "pg={pg}: encrypted export without EncryptedNote read must fail AccessDenied, got {enc_create_denied:?}"
    );
    // Positive control: human with EncryptedNote creates the job, then caller without EncryptedNote
    // cannot list or cancel it.
    let (full, registration) = register(personal_scope).await;
    let enc_job = fixture
        .canonical
        .create_archive_job(
            full,
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xFD, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xFD; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::ContentJobKind::Export {
                    notes: vec![],
                    encrypted: true,
                },
            },
            registration,
        )
        .await
        .expect("human with EncryptedNote must create encrypted Export job")
        .value;
    let listed_no_enc = fixture
        .canonical
        .list_jobs(
            no_enc_scope.clone(),
            notarium_core::query::ReadRequest::Open {
                query: notarium_core::ports::JobQuery {
                    states: vec![],
                    limit: PageLimit::new(50).unwrap(),
                },
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    assert!(
        !listed_no_enc.items.iter().any(|j| j.id == enc_job.id),
        "pg={pg}: list_jobs without EncryptedNote must hide encrypted Export jobs"
    );
    let cancel_no_enc = fixture
        .canonical
        .cancel_job(
            no_enc_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xFD, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4,
                    ]),
                    hash: ContentDigest::from_bytes([0xFD; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CancelJob {
                    job: enc_job.id,
                    expected_lease: enc_job.lease,
                },
            },
        )
        .await;
    assert!(
        matches!(
            cancel_no_enc,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: cancel_job(Export encrypted=true) without EncryptedNote must fail ResourceNotFound, got {cancel_no_enc:?}"
    );
}

async fn exercise_mcp_schema_fence_mute_cas_and_recent_activity_pagination(pg: bool) {
    let (fixture, human, proj_id, search, proj_harness) = Box::pin(check_schema_and_mute(pg)).await;
    Box::pin(check_ability_pagination(
        pg, &fixture, human, proj_id, &search,
    ))
    .await;
    search.shutdown().await;
    proj_harness.shutdown().await;
    fixture.close().await;
}

// Poll each group independently on the default test stack.
async fn check_schema_and_mute(
    pg: bool,
) -> (
    RuntimeFixture,
    AccountContext,
    FolderId,
    Arc<SearchEngine>,
    ProjectorHarness,
) {
    use notarium_canonical::UpdateSpaceSchema;
    use notarium_core::{
        model::FolderRef,
        patch::CarrierEditOrigin,
        query::{FieldSchema, FieldType, ScalarType},
        span::ByteSpan,
    };
    use std::collections::{BTreeMap, BTreeSet};

    let mut fixture = RuntimeFixture::open_named(pg, "mcp_schema_mute_recent_pag").await;
    let owner_id = fixture.human.auth().principal().clone();
    let human = AccountContext::new(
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
    );
    let personal_scope = fixture.personal_scope().await;
    let personal_rec = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap();
    let proj_id = FolderId::from_bytes([0xF1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal_scope.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: proj_id.clone(),
            parent: None,
            slug: "main-proj".into(),
            display_name: "Main Proj".into(),
            is_project: true,
            project_slug: Some("main-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let proj_handle = format!("{}/main-proj", personal_rec.slug);

    let proj_harness = ProjectorHarness::open(&fixture, "proj_schema_mute_recent").await;
    let projection = proj_harness.projector.engine();
    let search = Arc::new(SearchEngine::start(
        SearchConfig::new(proj_harness.root.clone(), VectorMode::Disabled),
        SearchDependencies::new(Arc::new(fixture.canonical.clone()), projection.clone()),
    ));
    search.start_space(personal_scope.scope().clone()).unwrap();
    assert!(
        fixture
            .projections
            .real
            .set(DerivedReads {
                projection_calls: Default::default(),
                notes: projection.note_reads(),
                projection: projection.clone(),
                search: search.clone(),
            })
            .is_ok()
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 0x31, true, 1024,
    )
    .await;
    let all_non_enc = BTreeSet::from([
        DocClass::UserDoc,
        DocClass::AgentMemory,
        DocClass::Skill,
        DocClass::Profile,
    ]);
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x40,
        ProviderAttachmentTarget::Project(notarium_core::model::FolderRef {
            space_id: personal_scope.scope().space_id.clone(),
            folder_id: proj_id.clone(),
        }),
        all_non_enc.clone(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &human,
        &local,
        0x45,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_scope.scope().space_id.clone(),
        },
        all_non_enc,
    )
    .await;

    let ext_call = |seed: u8| McpInvocationContext {
        account: human.clone(),
        target: EgressTarget::ExternalMcp,
        request_key: CommandKey::from_bytes([0xF2, seed, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    };

    // 1. MCP schema rejects invalid `link` (missing target / both targets), `use_role {}`,
    //    and `use_skill {}` BEFORE reserving the invocation key, so retrying with fixed args
    //    under the EXACT SAME `request_key` succeeds without `IdempotencyKeyReused`.
    let n_src = local
        .registry
        .call_tool(
            ext_call(1),
            "create_note",
            json!({
                "project": proj_handle,
                "title": "Schema Link Source",
                "body": "Line 1\rLine 2\r",
            }),
        )
        .await
        .unwrap();
    let n_src_id = n_src.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let n_dst = local
        .registry
        .call_tool(
            ext_call(2),
            "create_note",
            json!({
                "project": proj_handle,
                "title": "Schema Link Target",
                "body": "Target body.\n",
            }),
        )
        .await
        .unwrap();
    let n_dst_id = n_dst.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();

    let link_missing = local
        .registry
        .call_tool(
            ext_call(3),
            "link",
            json!({ "from": n_src_id, "relation": "relates_to" }),
        )
        .await;
    assert!(
        matches!(
            link_missing,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "pg={pg}: link without to/toTitle must fail ValidationReason::InvalidQuery, got {:?}",
        link_missing.err()
    );
    let link_both = local
        .registry
        .call_tool(
            ext_call(3),
            "link",
            json!({
                "from": n_src_id,
                "relation": "relates_to",
                "to": n_dst_id,
                "toTitle": "Schema Link Target",
            }),
        )
        .await;
    assert!(
        matches!(
            link_both,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "pg={pg}: link with both to and toTitle must fail ValidationReason::InvalidQuery, got {:?}",
        link_both.err()
    );
    // Exact same request_key `ext_call(3)` must now succeed because schema rejection did NOT reserve it!
    local
        .registry
        .call_tool(
            ext_call(3),
            "link",
            json!({
                "from": n_src_id,
                "relation": "relates_to",
                "to": n_dst_id,
            }),
        )
        .await
        .expect("retrying fixed link with same request_key after schema rejection must succeed");

    // 2. `edit_note` handles bare CR (`\r`) YAML frontmatter + body line endings cleanly
    //    (verifying read-back carrier integrity) and Canonical enforces
    //    `Preconditions::schema_revision` atomically against concurrent schema updates.
    let cr_note_id = NoteId::from_bytes([0xF2, 0xCC, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xF2, 0xCC, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xF2; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: cr_note_id.clone(),
                    parent: Some(proj_id.clone()),
                    slug: "bare-cr-frontmatter".into(),
                    class: DocClass::UserDoc,
                    carrier: "---\rtitle: Bare CR Title\r---\rLine 1\rLine 2\r".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let edited_cr = local
        .registry
        .call_tool(
            ext_call(4),
            "edit_note",
            json!({
                "ref": cr_note_id,
                "operation": "append",
                "content": "Line 3\n",
            }),
        )
        .await
        .expect("edit_note append on bare-CR frontmatter+body note must succeed");
    assert!(edited_cr.structured_content["versionToken"].is_string());
    let cr_snap = fixture
        .canonical
        .get_note(
            personal_scope.clone(),
            GetNote {
                note: cr_note_id.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let cr_text = cr_snap.document.explicit_read(human.auth()).unwrap();
    let cr_parsed = notarium_syntax::frontmatter::analyze(cr_text, DocClass::UserDoc).unwrap();
    assert_eq!(
        cr_parsed.fields.as_ref().and_then(|f| f.get("title")),
        Some(&notarium_core::value::YamlValue::String(
            "Bare CR Title".into()
        ))
    );
    let cr_body = cr_parsed.carrier.body.slice(cr_text).unwrap();
    assert!(
        cr_body.contains("Line 1") && cr_body.contains("Line 2") && cr_body.contains("Line 3"),
        "pg={pg}: bare-CR edited carrier must preserve lines 1-3, got {cr_body:?}"
    );

    let schema_note_id = NoteId::from_bytes([0xF3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let schema_v1 = fixture
        .canonical
        .update_space_schema(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xF3; 16]),
                    hash: ContentDigest::from_bytes([0xF3; 32]),
                },
                preconditions: Preconditions::default(),
                input: UpdateSpaceSchema {
                    schema_note: schema_note_id.clone(),
                    parent: None,
                    slug: "space-schema".into(),
                    carrier: "---\ntitle: Space Schema\n---\n".into(),
                    schema: BTreeMap::from([(
                        "priority".into(),
                        FieldSchema {
                            kind: FieldType::Scalar(ScalarType::String),
                            nullable: true,
                        },
                    )]),
                    expected_schema_revision: None,
                },
            },
        )
        .await
        .unwrap();
    let stale_schema_rev = RevisionId::from_bytes([0xF4; 16]);
    let dst_snap = fixture
        .canonical
        .get_note(
            personal_scope.clone(),
            GetNote {
                note: NoteId::parse(&n_dst_id).unwrap(),
                revision: None,
                causal: CausalBasis::Exact(notarium_core::receipt::ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    let dst_source = dst_snap
        .document
        .explicit_read(personal_scope.auth())
        .unwrap();
    let dst_parsed = notarium_syntax::carrier::Carrier::scan(dst_source).unwrap();
    let stale_plan = notarium_syntax::patch::plan(
        dst_source,
        dst_parsed.body,
        vec![(
            CarrierEditOrigin::Body,
            ByteSpan::new(dst_parsed.body.start(), dst_parsed.body.end()).unwrap(),
            "Mutated.\n".into(),
        )],
    )
    .unwrap();
    let stale_schema_edit = fixture
        .canonical
        .edit_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xF4; 16]),
                    hash: ContentDigest::from_bytes([0xF4; 32]),
                },
                preconditions: Preconditions {
                    schema_revision: Some(Some(stale_schema_rev)),
                    ..Preconditions::default()
                },
                input: EditNote {
                    note: NoteId::parse(&n_dst_id).unwrap(),
                    plan: stale_plan,
                },
            },
        )
        .await;
    assert!(
        matches!(
            stale_schema_edit,
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
        ),
        "pg={pg}: edit_note with stale Preconditions::schema_revision must fail RevisionConflict, got {stale_schema_edit:?}"
    );

    // 3. `edit_ability(muted: true, versionToken: R1)` MUST reject stale R1 with
    //    `RevisionConflict` without muting R2, and `edit_ability` handles EOF `---` without newline.
    let ab_created = local
        .registry
        .call_tool(
            ext_call(5),
            "create_ability",
            json!({
                "kind": "skill",
                "name": "cas-mute-skill",
                "scope": { "kind": "project", "project": proj_handle },
                "instructions": "Initial body",
            }),
        )
        .await
        .unwrap();
    let ab_ref = ab_created.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let ab_r1 = ab_created.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let ab_edited = local
        .registry
        .call_tool(
            ext_call(6),
            "edit_ability",
            json!({
                "ref": ab_ref,
                "versionToken": ab_r1,
                "instructions": "Updated body v2",
            }),
        )
        .await
        .unwrap();
    let ab_r2 = ab_edited.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(ab_r1, ab_r2);
    let stale_mute_err = local
        .registry
        .call_tool(
            ext_call(7),
            "edit_ability",
            json!({
                "ref": ab_ref,
                "versionToken": ab_r1,
                "muted": true,
            }),
        )
        .await;
    assert!(
        matches!(
            stale_mute_err,
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
        ),
        "pg={pg}: edit_ability(muted=true, versionToken=R1) after R2 must fail RevisionConflict, got {:?}",
        stale_mute_err.err()
    );
    // `use_skill {}` rejected before key reservation -> same key with valid selector succeeds (and skill is NOT muted!).
    let use_skill_empty = local
        .registry
        .call_tool(ext_call(8), "use_skill", json!({}))
        .await;
    assert!(
        matches!(
            use_skill_empty,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "pg={pg}: use_skill {{}} must fail ValidationReason::InvalidQuery, got {:?}",
        use_skill_empty.err()
    );
    let skill_loaded = local
        .registry
        .call_tool(
            ext_call(8),
            "use_skill",
            json!({ "ref": ab_ref, "project": proj_handle }),
        )
        .await
        .expect("retrying use_skill with same key after schema rejection must succeed and skill must remain unmuted");
    assert_eq!(
        skill_loaded.structured_content["instructions"],
        json!("Updated body v2")
    );

    // Seed an ability note ending at EOF `---` with NO trailing newline and verify
    // `edit_ability(instructions: ...)` writes valid frontmatter + body that re-parses cleanly.
    let abilities_folder = fixture
        .canonical
        .resolve_folder_path(
            personal_scope.clone(),
            Some(proj_id.clone()),
            ".abilities".into(),
        )
        .await
        .unwrap()
        .expect(".abilities folder must exist after create_ability");
    let eof_skill_id = NoteId::from_bytes([0xF2, 0xEE, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let eof_created = fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xF2, 0xEE, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xEE; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: eof_skill_id.clone(),
                    parent: Some(abilities_folder.reference.folder_id),
                    slug: "eof".into(),
                    class: DocClass::Skill,
                    carrier: "---\r\nkind: skill\r\nname: eof\r\n---".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    // One token for the name and 99 for the instructions. Counting even
    // half of the CRLF appended by the editor would exceed this budget.
    let instructions = "a".repeat(297);
    let eof_edited = local
        .registry
        .call_tool(
            ext_call(21),
            "edit_ability",
            json!({
                "ref": eof_skill_id,
                "versionToken": eof_created.value.revision,
                "instructions": instructions,
            }),
        )
        .await
        .expect("pg edit_ability on EOF --- without trailing newline must succeed");
    assert!(eof_edited.structured_content["versionToken"].is_string());
    let eof_loaded = local
        .registry
        .call_tool(
            ext_call(22),
            "use_skill",
            json!({ "ref": eof_skill_id, "project": proj_handle, "budgetTokens": 100 }),
        )
        .await
        .expect("use_skill must parse ability edited from EOF --- without trailing newline");
    assert_eq!(eof_loaded.structured_content["instructions"], instructions);
    assert_eq!(eof_loaded.structured_content["usedTokens"], 100);

    // 4. `use_role {}` rejected before key reservation -> same key with valid selector succeeds;
    //    and `use_role` degrades an oversized (>32 KiB) optional attached skill into `omittedSkills`
    //    instead of aborting the call with `BudgetExceeded`.
    local
        .registry
        .call_tool(
            ext_call(19),
            "create_ability",
            json!({
                "kind": "skill",
                "name": "huge-optional-skill",
                "description": "Oversized optional skill",
                "scope": { "kind": "project", "project": proj_handle },
                "instructions": "x".repeat(34_000),
            }),
        )
        .await
        .unwrap();
    let role_created = local
        .registry
        .call_tool(
            ext_call(9),
            "create_ability",
            json!({
                "kind": "role",
                "name": "role-with-huge-skill",
                "scope": { "kind": "project", "project": proj_handle },
                "instructions": "Concise role instructions.",
                "skills": ["huge-optional-skill"],
            }),
        )
        .await
        .unwrap();
    let role_ref = role_created.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let use_role_empty = local
        .registry
        .call_tool(ext_call(23), "use_role", json!({}))
        .await;
    assert!(
        matches!(
            use_role_empty,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "pg={pg}: use_role {{}} must fail ValidationReason::InvalidQuery, got {:?}",
        use_role_empty.err()
    );
    let role_loaded = local
        .registry
        .call_tool(
            ext_call(23),
            "use_role",
            json!({ "ref": role_ref, "project": proj_handle }),
        )
        .await
        .expect("retrying use_role with same key after schema rejection must succeed");
    assert_eq!(
        role_loaded.structured_content["instructions"],
        json!("Concise role instructions.")
    );
    let iap_run = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xF6; 16]),
            personal_scope.scope().space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    let proj_ref = FolderRef {
        space_id: personal_scope.scope().space_id.clone(),
        folder_id: proj_id.clone(),
    };
    let role_res = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: AccountContext::new(iap_run.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: local.resource.id.clone(),
                    model: local.model.clone(),
                    primary_project: Some(proj_ref.clone()),
                },
                request_key: CommandKey::from_bytes([0xF6; 16]),
            },
            "use_role",
            json!({ "ref": role_ref, "project": proj_handle }),
        )
        .await
        .expect("use_role must degrade >32 KiB optional attached skill to omittedSkills");
    assert!(
        role_res.structured_content["omittedSkills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == json!("huge-optional-skill")),
        "pg={pg}: >32 KiB attached skill must appear in omittedSkills: {:?}",
        role_res.structured_content
    );

    // 5. `list_notes` cursor continuation succeeds after the Space schema removes the filtered field.
    for i in 0..3u8 {
        fixture
            .canonical
            .create_note(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xF8, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xF8; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: NoteId::from_bytes([
                            0xF8, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        parent: Some(proj_id.clone()),
                        slug: format!("priority-note-{i}"),
                        class: DocClass::UserDoc,
                        carrier: format!(
                            "---\ntitle: Priority Note {i}\npriority: high\n---\nBody {i}\n"
                        ),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }
    let head_seq_1 = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    projection
        .wait_for_projected(personal_scope.scope(), head_seq_1, &budget())
        .await
        .unwrap();
    let page1 = local
        .registry
        .call_tool(
            ext_call(30),
            "list_notes",
            json!({
                "project": proj_handle,
                "field": ["note.priority:high"],
                "limit": 1,
            }),
        )
        .await
        .unwrap();
    let list_cursor = page1.structured_content["nextCursor"]
        .as_str()
        .expect("list_notes page 1 must return nextCursor")
        .to_owned();
    // Remove `priority` from Space schema, then continue using `list_cursor`.
    let schema_v2 = fixture
        .canonical
        .update_space_schema(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([0xF7; 16]),
                    hash: ContentDigest::from_bytes([0xF7; 32]),
                },
                preconditions: Preconditions::default(),
                input: UpdateSpaceSchema {
                    schema_note: schema_note_id.clone(),
                    parent: None,
                    slug: "space-schema".into(),
                    carrier: "---\ntitle: Space Schema Empty\n---\n".into(),
                    schema: BTreeMap::new(),
                    expected_schema_revision: Some(schema_v1.value.schema_revision),
                },
            },
        )
        .await
        .unwrap();
    let head_seq_2 = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    projection
        .wait_for_projected(personal_scope.scope(), head_seq_2, &budget())
        .await
        .unwrap();
    // Fresh `list_notes` without a cursor must reject the removed field with `InvalidQuery`.
    let fresh_after_schema = local
        .registry
        .call_tool(
            ext_call(31),
            "list_notes",
            json!({
                "project": proj_handle,
                "field": ["note.priority:high"],
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            fresh_after_schema,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidQuery
        ),
        "pg={pg}: fresh list_notes after removing priority from schema must fail InvalidQuery, got {:?}",
        fresh_after_schema.err()
    );
    // Changing `field` on cursor continuation must fail `CursorScopeMismatch` (not `InvalidQuery`),
    // proving canonical field filters are bound into the cursor fingerprint before any schema lookup.
    let mismatch_cursor = local
        .registry
        .call_tool(
            ext_call(32),
            "list_notes",
            json!({
                "project": proj_handle,
                "field": ["note.other:low"],
                "limit": 1,
                "cursor": list_cursor.clone(),
            }),
        )
        .await;
    assert!(
        matches!(
            mismatch_cursor,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: cursor continuation with altered field must fail CursorScopeMismatch, got {:?}",
        mismatch_cursor.err()
    );
    // Continuing with the matching `field` MUST bypass schema recompilation (never `InvalidQuery`),
    // reaching the projection engine's `ReadRequest::Continue` (yielding either the next page or
    // `CursorStale` if the schema rebuild retired the retained read).
    let page2 = local
        .registry
        .call_tool(
            ext_call(33),
            "list_notes",
            json!({
                "project": proj_handle,
                "field": ["note.priority:high"],
                "limit": 1,
                "cursor": list_cursor,
            }),
        )
        .await;
    match page2 {
        Ok(res) => {
            assert_eq!(res.structured_content["items"].as_array().unwrap().len(), 1);
        }
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == notarium_core::error::ValidationReason::CursorStale => {}
        Err(other) => panic!(
            "pg={pg}: list_notes cursor continuation after schema removal must NOT fail InvalidQuery; expected page or CursorStale, got {other:?}"
        ),
    }

    let active_epoch = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap()
        .active_epoch;
    let proj_a_id = fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal_scope.scope().clone(),
            active_epoch,
            folder_id: FolderId::from_bytes([0xFD, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
            parent: None,
            slug: "proj-a-isolated".into(),
            display_name: "Proj A Isolated".into(),
            is_project: true,
            project_slug: Some("proj-a-isolated".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap()
        .0
        .folder_id;
    let proj_b_id = fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal_scope.scope().clone(),
            active_epoch,
            folder_id: FolderId::from_bytes([0xFD, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
            parent: None,
            slug: "proj-b-noisy".into(),
            display_name: "Proj B Noisy".into(),
            is_project: true,
            project_slug: Some("proj-b-noisy".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap()
        .0
        .folder_id;
    let note_a_id = NoteId::from_bytes([0xFD, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xFD, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xFD; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note_a_id.clone(),
                    parent: Some(proj_a_id.clone()),
                    slug: "proj-a-lone-note".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Project A Lone Note\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let proj_a_ref = FolderRef {
        space_id: personal_scope.scope().space_id.clone(),
        folder_id: proj_a_id.clone(),
    };
    let _ = (&proj_id, &proj_handle, &proj_ref, &iap_run);

    // 8. Canonical `NoteWritePort::link` rejects raw NoteId / path-traversal `AuthoredName`
    //    via SSOT `notarium-syntax` validation (`InvalidPathComponent`).
    for bad_authored in [n_dst_id.clone(), "../escape".into(), "a/b".into()] {
        let bad_link = fixture
            .canonical
            .link(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xFD,
                            5,
                            bad_authored.len() as u8,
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
                        hash: ContentDigest::from_bytes([0xFD; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: Link {
                        source: note_a_id.clone(),
                        relation: "relates".into(),
                        target: notarium_core::ports::LinkTarget::AuthoredName(
                            bad_authored.clone(),
                        ),
                        target_title: None,
                    },
                },
            )
            .await;
        assert!(
            matches!(
                bad_link,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidPathComponent
            ),
            "pg={pg}: canonical link with invalid AuthoredName `{bad_authored}` must fail InvalidPathComponent, got {bad_link:?}"
        );
    }

    // 9. Canonical `Export { encrypted: true }` requires `DocClass::EncryptedNote` across
    //    `create_archive_job`, `list_jobs`, and `cancel_job`.
    Box::pin(check_encrypted_export_access(
        &fixture,
        &human,
        &personal_scope,
        pg,
    ))
    .await;

    // 10. Deterministic pre-write validation in `rename_note` (`title: "index"`) and
    //     `edit_note` (`findReplace` miss) fails BEFORE journaling `note_route`:
    //     - trashing a probe note after failed `rename_note` causes same-key retry to see
    //       `ResourceNotFound` (proving no `note_route` replay entry was journaled);
    //     - appending the needle after failed `edit_note` causes same-key retry to resolve
    //       the fresh revision and succeed cleanly.
    let rename_probe_id = NoteId::from_bytes([0xFD, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xFD, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xFD; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: rename_probe_id.clone(),
                    parent: Some(proj_a_id.clone()),
                    slug: "rename-probe-note".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Rename Probe\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let bad_rename = local
        .registry
        .call_tool(
            ext_call(91),
            "rename_note",
            json!({ "ref": rename_probe_id, "title": "index" }),
        )
        .await;
    assert!(
        matches!(
            bad_rename,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidPathComponent
        ),
        "pg={pg}: rename_note to 'index' on non-folder-page must fail InvalidPathComponent, got {:?}",
        bad_rename.err()
    );
    fixture
        .canonical
        .delete_note(
            personal_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xFD, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xFD; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::DeleteNote {
                    note: rename_probe_id.clone(),
                    disposition: notarium_core::ports::DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let trashed_retry_rename = local
        .registry
        .call_tool(
            ext_call(91),
            "rename_note",
            json!({ "ref": rename_probe_id, "title": "index" }),
        )
        .await;
    assert!(
        matches!(
            trashed_retry_rename,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: retrying rename_note with same request_key after trashing note must see ResourceNotFound (not replayed note_route), got {:?}",
        trashed_retry_rename.err()
    );

    let bad_edit = local
        .registry
        .call_tool(
            ext_call(92),
            "edit_note",
            json!({
                "ref": note_a_id,
                "operation": "findReplace",
                "find": "NEEDLE_BEFORE_APPEND",
                "content": "REPLACED_AFTER_APPEND",
            }),
        )
        .await;
    assert!(
        matches!(
            bad_edit,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: edit_note findReplace miss must fail ResourceNotFound, got {:?}",
        bad_edit.err()
    );
    local
        .registry
        .call_tool(
            ext_call(93),
            "edit_note",
            json!({
                "ref": note_a_id,
                "operation": "append",
                "content": "NEEDLE_BEFORE_APPEND\n",
            }),
        )
        .await
        .unwrap();
    local
        .registry
        .call_tool(
            ext_call(92),
            "edit_note",
            json!({
                "ref": note_a_id,
                "operation": "findReplace",
                "find": "NEEDLE_BEFORE_APPEND",
                "content": "REPLACED_AFTER_APPEND",
            }),
        )
        .await
        .expect("retrying edit_note with same request_key after needle appears must resolve fresh revision and succeed");

    // 11. `notarium-search` empty-query shortcut ordering:
    //     (a) pure caller-side filter syntax (`version: 99`) fails `UnsupportedQueryVersion`
    //         BEFORE folder existence probes (zero folder existence oracle);
    //     (b) valid syntax (`version: 1`) + Space-schema-disclosing type mismatch against an
    //         inaccessible folder (`proj_b_id`) fails `ResourceNotFound` BEFORE Space schema
    //         validation (while the same filter on accessible `proj_a_id` fails `InvalidQuery`).
    box_step(|| async {
        let pure_syntax_search = search
            .search(
                SpaceContext::new(
                    human.auth().restrict_to_project(&proj_a_ref).unwrap(),
                    personal_scope.scope().clone(),
                    budget(),
                )
                .unwrap(),
                notarium_core::ports::SearchQuery {
                    exclude_space_service: false,
                    text: String::new(),
                    filter: notarium_core::query::FieldFilterAstV1 {
                        version: 99,
                        predicate: notarium_core::query::Predicate::Exists {
                            key: "nonexistent_schema_field".into(),
                        },
                    },
                    classes: [DocClass::UserDoc].into(),
                    folder: Some(proj_b_id.clone()),
                    causal: CausalBasis::Await(Default::default()),
                    include_chats: false,
                    top_k: PageLimit::new(10).unwrap(),
                    model: None,
                },
            )
            .await;
        assert!(
            matches!(
                pure_syntax_search,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::UnsupportedQueryVersion
            ),
            "pg={pg}: pure syntax error (version 99) must fail UnsupportedQueryVersion before folder probes, got {pure_syntax_search:?}"
        );
        // Seed a declared numeric field in personal Space schema so valid syntax with a
        // wrong scalar type discloses Space schema unless blocked by folder auth first.
        let schema_note_committed = fixture
            .canonical
            .update_space_schema(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xFB, 11, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        hash: ContentDigest::from_bytes([0xFB; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_canonical::UpdateSpaceSchema {
                        schema_note: schema_note_id.clone(),
                        parent: None,
                        slug: "space-schema".into(),
                        carrier: "---\ntitle: Space Schema Number\n---\n".into(),
                        schema: BTreeMap::from([(
                            "priority".into(),
                            notarium_core::query::FieldSchema {
                                kind: notarium_core::query::FieldType::Scalar(
                                    notarium_core::query::ScalarType::Number,
                                ),
                                nullable: false,
                            },
                        )]),
                        expected_schema_revision: Some(schema_v2.value.schema_revision),
                    },
                },
            )
            .await
            .unwrap();
        let schema_causal =
            CausalBasis::Await(notarium_core::receipt::AwaitWatermarks::from_receipts([
                schema_note_committed.receipt,
            ]));
        let schema_mismatch_filter = notarium_core::query::FieldFilterAstV1 {
            version: 1,
            predicate: notarium_core::query::Predicate::Eq {
                key: "priority".into(),
                value: notarium_core::value::ScalarValue::String("wrong-type".into()),
            },
        };
        let unauthorized_search = search
            .search(
                SpaceContext::new(
                    human.auth().restrict_to_project(&proj_a_ref).unwrap(),
                    personal_scope.scope().clone(),
                    budget(),
                )
                .unwrap(),
                notarium_core::ports::SearchQuery {
                    exclude_space_service: false,
                    text: String::new(),
                    filter: schema_mismatch_filter.clone(),
                    classes: [DocClass::UserDoc].into(),
                    folder: Some(proj_b_id.clone()),
                    causal: schema_causal.clone(),
                    include_chats: false,
                    top_k: PageLimit::new(10).unwrap(),
                    model: None,
                },
            )
            .await;
        assert!(
            matches!(
                unauthorized_search,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: empty-query search against inaccessible folder must return ResourceNotFound before Space schema checks, got {unauthorized_search:?}"
        );
        let accessible_schema_err = search
            .search(
                SpaceContext::new(
                    human.auth().restrict_to_project(&proj_a_ref).unwrap(),
                    personal_scope.scope().clone(),
                    budget(),
                )
                .unwrap(),
                notarium_core::ports::SearchQuery {
                    exclude_space_service: false,
                    text: String::new(),
                    filter: schema_mismatch_filter,
                    classes: [DocClass::UserDoc].into(),
                    folder: Some(proj_a_ref.folder_id.clone()),
                    causal: schema_causal,
                    include_chats: false,
                    top_k: PageLimit::new(10).unwrap(),
                    model: None,
                },
            )
            .await;
        assert!(
            matches!(
                accessible_schema_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidQuery
            ),
            "pg={pg}: empty-query search against accessible folder must still run Space schema check and fail InvalidQuery, got {accessible_schema_err:?}"
        );
    })
    .await;

    // 12. `whoami.has_completion_provider` must reflect live credential state (false after disabling credential).
    let cred_id = CredentialId::from_bytes([0xFD, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let cred_saved = local
        .provider
        .create_credential(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xE8).await,
                input: NewProviderCredential {
                    id: cred_id.clone(),
                    name: "Whoami Cred".into(),
                    injection: CredentialInjection {
                        header: "Authorization".into(),
                        prefix: "Bearer ".into(),
                    },
                    secret: notarium_core::auth::SecretString::new("secret-token-value".into()),
                    limits: ProviderLimits::default(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let cred_res_id =
        ProviderResourceId::from_bytes([0xFD, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    let cred_model_id =
        ModelProfileId::from_bytes([0xFD, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
    let cred_res = local
        .provider
        .create_resource(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xE9).await,
                input: ProviderResourceSpec {
                    id: cred_res_id.clone(),
                    name: "Credentialed Whoami Resource".into(),
                    wire: ProviderWireKind::OpenaiCompatible,
                    base_url: "https://provider.example/v1".into(),
                    credential: Some(cred_id.clone()),
                    headers: vec![],
                    limits: ProviderLimits::default(),
                    timeout_ms: 10_000,
                },
            },
        )
        .await
        .unwrap()
        .value;
    local
        .provider
        .put_model(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xEA).await,
                input: PutProviderModel {
                    resource: cred_res_id.clone(),
                    expected: cred_res.revision,
                    default: false,
                    model: ProviderModelSpec {
                        id: cred_model_id,
                        wire_name: "gpt-test".into(),
                        kind: ProviderModelKind::Completion,
                        accounting: TokenAccountingProfile::ConservativeModelCapV1,
                        max_input_tokens: 8192,
                        max_output_tokens: 1024,
                        tools: false,
                    },
                },
            },
        )
        .await
        .unwrap();
    // Remove uncredentialed `local.resource` so `whoami.has_completion_provider` depends purely on `cred_res`.
    let resources_now = local
        .provider
        .list_resources(human.clone(), ControlPageRequest::new(200, None).unwrap())
        .await
        .unwrap()
        .items;
    let local_rev = resources_now
        .iter()
        .find(|r| r.id == local.resource.id)
        .unwrap()
        .revision;
    let cred_res_now = resources_now
        .iter()
        .find(|r| r.id == cred_res_id)
        .unwrap()
        .clone();
    local
        .provider
        .delete_resource(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xEB).await,
                input: DeleteProviderResource {
                    resource: local.resource.id.clone(),
                    expected: local_rev,
                },
            },
        )
        .await
        .unwrap();
    let consent = || {
        ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
            classes: [DocClass::UserDoc].into(),
        })
    };
    let cred_attachment = local
        .provider
        .request_attachment(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xEC).await,
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([0xEC; 16]),
                    expected: None,
                    resource: cred_res_id,
                    resource_consent_epoch: cred_res_now.consent_epoch,
                    credential_consent_epoch: Some(cred_saved.consent_epoch),
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: personal_scope.scope().space_id.clone(),
                    },
                    consent: consent(),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap()
        .value;
    if cred_attachment.state != ProviderAttachmentState::Approved {
        local
            .provider
            .approve_attachment(
                human.clone(),
                AccountMutation {
                    identity: identity(&fixture, &human, 0xED).await,
                    input: ApproveProviderAttachment {
                        id: cred_attachment.id,
                        expected: cred_attachment.revision,
                        resource_consent_epoch: cred_attachment.resource_consent_epoch,
                        credential_consent_epoch: cred_attachment.credential_consent_epoch,
                        consent: consent(),
                    },
                },
            )
            .await
            .unwrap();
    }
    let whoami_active = fixture.control.whoami(human.clone()).await.unwrap();
    assert!(
        whoami_active.has_completion_provider,
        "pg={pg}: whoami.has_completion_provider must be true while provider credential is active"
    );
    local
        .provider
        .update_credential(
            human.clone(),
            AccountMutation {
                identity: identity(&fixture, &human, 0xEE).await,
                input: UpdateProviderCredential {
                    id: cred_id,
                    expected: cred_saved.revision,
                    name: cred_saved.name,
                    injection: cred_saved.injection,
                    secret: None,
                    limits: cred_saved.limits,
                    disabled: true,
                },
            },
        )
        .await
        .unwrap();
    let whoami_disabled = fixture.control.whoami(human.clone()).await.unwrap();
    assert!(
        !whoami_disabled.has_completion_provider,
        "pg={pg}: whoami.has_completion_provider must become false after disabling provider credential"
    );

    // 13. MCP regressions:
    // (a) `rename_project` reuses a historical alias slug (`proj-a-isolated -> proj-a-gamma`,
    //     then `proj-b-noisy -> proj-a-isolated`);
    // (b) `create_note` infers title cleanly from bare-`\r` body lines;
    // (c) `link` rejects `.md`-suffixed self-links (`toTitle: "proj-a-lone-note.md"`);
    // (d) `list_abilities` paginates with `cursor`/`nextCursor`;
    // (e) `edit_ability(muted: false)` clears an existing mute on a trashed ability note;
    // (f) `get_note` fails closed when caller PAT is revoked during `finish_agent_call` telemetry.
    let space_slug = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap()
        .slug;
    let renamed_a = local
        .registry
        .call_tool(
            ext_call(94),
            "rename_project",
            json!({
                "project": format!("{space_slug}/proj-a-isolated"),
                "slug": "proj-a-gamma",
            }),
        )
        .await
        .expect("pg rename_project alpha -> gamma must succeed");
    assert_eq!(
        renamed_a.structured_content["handle"],
        json!(format!("{space_slug}/proj-a-gamma"))
    );
    let renamed_b = local
        .registry
        .call_tool(
            ext_call(95),
            "rename_project",
            json!({
                "project": format!("{space_slug}/proj-b-noisy"),
                "slug": "proj-a-isolated",
            }),
        )
        .await
        .expect("pg rename_project beta -> historical alias alpha must succeed");
    assert_eq!(
        renamed_b.structured_content["handle"],
        json!(format!("{space_slug}/proj-a-isolated"))
    );

    let cr_note = local
        .registry
        .call_tool(
            ext_call(96),
            "create_note",
            json!({
                "project": format!("{space_slug}/proj-a-gamma"),
                "body": "Bare CR Title\rSecond line\r",
            }),
        )
        .await
        .expect("create_note with bare-CR body must infer title without InvalidQuery");
    let cr_note_id = cr_note.structured_content["noteId"]
        .as_str()
        .expect("cr_note noteId")
        .to_owned();
    let cr_got = local
        .registry
        .call_tool(ext_call(104), "get_note", json!({ "ref": cr_note_id }))
        .await
        .expect("get_note on bare-CR note must succeed");
    let cr_note_path = cr_got.structured_content["path"]
        .as_str()
        .expect("cr_got path");
    assert!(
        cr_note_path.ends_with("bare-cr-title.md"),
        "pg={pg}: bare-CR title must derive slug bare-cr-title.md, got {cr_note_path}"
    );
    assert_eq!(cr_got.structured_content["title"], json!("Bare CR Title"));

    let self_link_md = local
        .registry
        .call_tool(
            ext_call(97),
            "link",
            json!({
                "from": note_a_id,
                "relation": "links-to",
                "toTitle": "proj-a-lone-note.md",
            }),
        )
        .await;
    assert!(
        matches!(
            self_link_md,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "pg={pg}: link with .md self-link must fail InvalidQuery, got {:?}",
        self_link_md.err()
    );

    let page1 = local
        .registry
        .call_tool(
            ext_call(98),
            "list_abilities",
            json!({ "view": "runtime", "limit": 1 }),
        )
        .await
        .unwrap()
        .structured_content;
    let next_cursor = page1["nextCursor"]
        .as_str()
        .expect("list_abilities(limit=1) with >1 visible ability must emit nextCursor")
        .to_owned();
    let page2 = local
        .registry
        .call_tool(
            ext_call(99),
            "list_abilities",
            json!({ "view": "runtime", "limit": 1, "cursor": next_cursor }),
        )
        .await
        .unwrap()
        .structured_content;
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert_ne!(
        page1["items"][0]["ref"], page2["items"][0]["ref"],
        "pg={pg}: list_abilities cursor page 2 must advance past page 1"
    );

    let trash_ab = local
        .registry
        .call_tool(
            ext_call(100),
            "create_ability",
            json!({
                "kind": "skill",
                "name": "trash-unmute-skill",
                "description": "Skill to mute then trash then unmute",
                "instructions": "Temporary skill instructions.",
                "scope": { "kind": "space" },
            }),
        )
        .await
        .unwrap()
        .structured_content;
    let trash_ab_ref = trash_ab["ref"].as_str().unwrap().to_owned();
    local
        .registry
        .call_tool(
            ext_call(101),
            "edit_ability",
            json!({ "ref": trash_ab_ref, "muted": true }),
        )
        .await
        .unwrap();
    local
        .registry
        .call_tool(
            ext_call(102),
            "delete_ability",
            json!({ "ref": trash_ab_ref }),
        )
        .await
        .unwrap();
    let unmuted_deleted = local
        .registry
        .call_tool(
            ext_call(103),
            "edit_ability",
            json!({ "ref": trash_ab_ref, "muted": false }),
        )
        .await
        .expect("edit_ability(muted: false) must clear mute on trashed ability by exact ref")
        .structured_content;
    assert_eq!(unmuted_deleted["muted"], json!(false));

    #[derive(Default)]
    struct FinishWait {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        polling: tokio::sync::Notify,
        audits: std::sync::atomic::AtomicUsize,
        call: std::sync::OnceLock<RequestId>,
        deadline: bool,
    }
    struct RevokeAtFinish {
        control: Arc<ControlService>,
        owner: AccountContext,
        pat_id: notarium_core::ids::CredentialTokenId,
        identity: notarium_core::receipt::AccountCommandIdentity,
        revoked: std::sync::atomic::AtomicBool,
    }
    enum FinishAction {
        Revoke(Box<RevokeAtFinish>),
        Wait(Arc<FinishWait>),
    }
    struct InterceptTelemetryFinish {
        inner: Arc<dyn AgentTelemetryPort>,
        action: FinishAction,
    }
    impl RevokeAtFinish {
        async fn revoke_once(&self) {
            if !self.revoked.swap(true, std::sync::atomic::Ordering::AcqRel) {
                self.control
                    .revoke_pat(
                        self.owner.clone(),
                        AccountMutation {
                            identity: self.identity.clone(),
                            input: RevokePat {
                                account: self.owner.auth().principal().clone(),
                                token: self.pat_id.clone(),
                            },
                        },
                    )
                    .await
                    .unwrap();
            }
        }
    }
    impl AgentTelemetryPort for InterceptTelemetryFinish {
        fn telemetry_settings(
            &self,
            ctx: AccountContext,
        ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::TelemetrySettings> {
            self.inner.telemetry_settings(ctx)
        }
        fn update_telemetry_settings(
            &self,
            ctx: AccountContext,
            request: AccountMutation<notarium_core::ports::TelemetrySettings>,
        ) -> notarium_core::ports::PortFuture<
            '_,
            ControlCommit<notarium_core::ports::TelemetrySettings>,
        > {
            self.inner.update_telemetry_settings(ctx, request)
        }
        fn begin_agent_call(
            &self,
            ctx: AccountContext,
            request: notarium_core::ports::BeginAgentCall,
        ) -> notarium_core::ports::PortFuture<'_, ()> {
            self.inner.begin_agent_call(ctx, request)
        }
        fn finish_agent_call(
            &self,
            ctx: MaintenanceContext,
            request: notarium_core::ports::FinishAgentCall,
        ) -> notarium_core::ports::PortFuture<'_, ()> {
            Box::pin(async move {
                match &self.action {
                    FinishAction::Revoke(action) => action.revoke_once().await,
                    FinishAction::Wait(wait) => {
                        wait.audits
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                self.inner.finish_agent_call(ctx, request).await
            })
        }
        fn finish_external_agent_call(
            &self,
            mut account: AccountContext,
            maintenance: MaintenanceContext,
            request: FinishExternalAgentCall,
        ) -> PortFuture<'_, Result<(), PortError>> {
            Box::pin(async move {
                match &self.action {
                    FinishAction::Revoke(action) => action.revoke_once().await,
                    FinishAction::Wait(wait) => {
                        assert_eq!(request.finish.outcome, AgentOutcome::Succeeded);
                        wait.call.set(request.finish.call.clone()).unwrap();
                        wait.entered.notify_one();
                        wait.release.notified().await;
                        if wait.deadline {
                            account.budget.remaining = Duration::from_millis(50);
                        }
                        wait.polling.notify_one();
                    }
                }
                self.inner
                    .finish_external_agent_call(account, maintenance, request)
                    .await
            })
        }
        fn record_agent_retrieval(
            &self,
            ctx: AccountContext,
            request: notarium_core::ports::AgentRetrieval,
        ) -> notarium_core::ports::PortFuture<'_, ()> {
            self.inner.record_agent_retrieval(ctx, request)
        }
        fn get_agent_call(
            &self,
            ctx: AccountContext,
            call: RequestId,
        ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::AgentCallInfo> {
            self.inner.get_agent_call(ctx, call)
        }
        fn list_agent_calls(
            &self,
            ctx: AccountContext,
            page: ControlPageRequest,
        ) -> notarium_core::ports::PortFuture<'_, ControlPage<notarium_core::ports::AgentCallInfo>>
        {
            self.inner.list_agent_calls(ctx, page)
        }
        fn cleanup_telemetry(
            &self,
            ctx: MaintenanceContext,
            limit: u16,
        ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::TelemetryCleanup> {
            self.inner.cleanup_telemetry(ctx, limit)
        }
    }
    let read_pat = fixture.pat(BearerScope::Read, false).await;
    let read_pat_id = match read_pat.auth().credential() {
        Some(notarium_core::auth::AuthenticatedCredential::Pat(id)) => id.clone(),
        other => panic!("expected PAT credential, got {other:?}"),
    };
    let revoke_identity = identity(&fixture, &human, 0xEF).await;
    let revoking_telemetry = Arc::new(InterceptTelemetryFinish {
        inner: fixture.control.clone(),
        action: FinishAction::Revoke(Box::new(RevokeAtFinish {
            control: fixture.control.clone(),
            owner: human.clone(),
            pat_id: read_pat_id,
            identity: revoke_identity,
            revoked: std::sync::atomic::AtomicBool::new(false),
        })),
    });
    let revoking_registry = notarium_agents::mcp::ToolRegistry::new(
        fixture.control_plane.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        revoking_telemetry,
    );
    let revoked_read = revoking_registry
        .call_tool(
            McpInvocationContext {
                account: read_pat,
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xE0; 16]),
            },
            "get_note",
            json!({ "ref": note_a_id }),
        )
        .await;
    let revoked_read_err = revoked_read.err();
    assert!(
        matches!(
            revoked_read_err,
            Some(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: get_note must fail closed with AuthenticationFailed when PAT is revoked during finish_agent_call telemetry, got {:?}",
        revoked_read_err
    );

    // 25. Post-telemetry ExternalMcp release gate must also run on
    //     state-disclosing DomainError (e.g. `RevisionConflict` on `edit_note`).
    let write_pat = fixture.pat(BearerScope::Write, false).await;
    let write_pat_id = match write_pat.auth().credential() {
        Some(notarium_core::auth::AuthenticatedCredential::Pat(id)) => id.clone(),
        other => panic!("expected PAT credential, got {other:?}"),
    };
    let revoke_write_identity = identity(&fixture, &human, 0xCB).await;
    let revoking_write_telemetry = Arc::new(InterceptTelemetryFinish {
        inner: fixture.control.clone(),
        action: FinishAction::Revoke(Box::new(RevokeAtFinish {
            control: fixture.control.clone(),
            owner: human.clone(),
            pat_id: write_pat_id,
            identity: revoke_write_identity,
            revoked: std::sync::atomic::AtomicBool::new(false),
        })),
    });
    let revoking_write_registry = notarium_agents::mcp::ToolRegistry::new(
        fixture.control_plane.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        revoking_write_telemetry,
    );
    let stale_rev = RevisionId::from_bytes([0x99; 16]);
    let revoked_conflict = revoking_write_registry
        .call_tool(
            McpInvocationContext {
                account: write_pat,
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xE1; 16]),
            },
            "edit_note",
            json!({
                "ref": note_a_id,
                "versionToken": stale_rev.as_str(),
                "operation": "append",
                "content": "\nconflicting append",
            }),
        )
        .await;
    assert!(
        matches!(
            revoked_conflict,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: revoked PAT must receive AuthenticationFailed instead of state-disclosing RevisionConflict, got {:?}",
        revoked_conflict.err()
    );
    // 25b. Mid-execution ExternalMcp PAT revocation (before `finish_agent_call`)
    //      must fail closed with `AuthenticationFailed` AND record telemetry as
    //      `AgentOutcome::Failed` with `output_bytes == 0`.
    Box::pin(async {
        struct RevokeDuringTelemetryBegin {
            inner: Arc<dyn notarium_core::ports::AgentTelemetryPort>,
            control: Arc<ControlService>,
            owner: AccountContext,
            pat_id: notarium_core::ids::CredentialTokenId,
            identity: notarium_core::receipt::AccountCommandIdentity,
            revoked: std::sync::atomic::AtomicBool,
        }
        impl notarium_core::ports::AgentTelemetryPort for RevokeDuringTelemetryBegin {
            fn telemetry_settings(
                &self,
                ctx: AccountContext,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::TelemetrySettings>
            {
                self.inner.telemetry_settings(ctx)
            }
            fn update_telemetry_settings(
                &self,
                ctx: AccountContext,
                request: AccountMutation<notarium_core::ports::TelemetrySettings>,
            ) -> notarium_core::ports::PortFuture<
                '_,
                ControlCommit<notarium_core::ports::TelemetrySettings>,
            > {
                self.inner.update_telemetry_settings(ctx, request)
            }
            fn begin_agent_call(
                &self,
                ctx: AccountContext,
                request: notarium_core::ports::BeginAgentCall,
            ) -> notarium_core::ports::PortFuture<'_, ()> {
                let inner = Arc::clone(&self.inner);
                let control = Arc::clone(&self.control);
                let owner = self.owner.clone();
                let pat_id = self.pat_id.clone();
                let identity = self.identity.clone();
                let should_revoke = !self.revoked.swap(true, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move {
                    inner.begin_agent_call(ctx, request).await?;
                    if should_revoke {
                        control
                            .revoke_pat(
                                owner.clone(),
                                AccountMutation {
                                    identity,
                                    input: notarium_core::ports::RevokePat {
                                        account: owner.auth().principal().clone(),
                                        token: pat_id,
                                    },
                                },
                            )
                            .await
                            .unwrap();
                    }
                    Ok(())
                })
            }
            fn finish_agent_call(
                &self,
                ctx: MaintenanceContext,
                request: notarium_core::ports::FinishAgentCall,
            ) -> notarium_core::ports::PortFuture<'_, ()> {
                self.inner.finish_agent_call(ctx, request)
            }
            fn finish_external_agent_call(
                &self,
                account: AccountContext,
                maintenance: MaintenanceContext,
                request: notarium_core::ports::FinishExternalAgentCall,
            ) -> notarium_core::ports::PortFuture<'_, Result<(), PortError>> {
                self.inner
                    .finish_external_agent_call(account, maintenance, request)
            }
            fn record_agent_retrieval(
                &self,
                ctx: AccountContext,
                request: notarium_core::ports::AgentRetrieval,
            ) -> notarium_core::ports::PortFuture<'_, ()> {
                self.inner.record_agent_retrieval(ctx, request)
            }
            fn get_agent_call(
                &self,
                ctx: AccountContext,
                call: RequestId,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::AgentCallInfo>
            {
                self.inner.get_agent_call(ctx, call)
            }
            fn list_agent_calls(
                &self,
                ctx: AccountContext,
                page: ControlPageRequest,
            ) -> notarium_core::ports::PortFuture<
                '_,
                ControlPage<notarium_core::ports::AgentCallInfo>,
            > {
                self.inner.list_agent_calls(ctx, page)
            }
            fn cleanup_telemetry(
                &self,
                ctx: MaintenanceContext,
                limit: u16,
            ) -> notarium_core::ports::PortFuture<'_, notarium_core::ports::TelemetryCleanup>
            {
                self.inner.cleanup_telemetry(ctx, limit)
            }
        }
        let mid_pat = fixture.pat(BearerScope::Read, false).await;
        let mid_pat_id = match mid_pat.auth().credential() {
            Some(notarium_core::auth::AuthenticatedCredential::Pat(id)) => id.clone(),
            other => panic!("expected PAT credential, got {other:?}"),
        };
        let mid_req_id = RequestId::from_bytes([0xE2; 16]);
        let mut mid_pat_with_req = mid_pat.clone();
        mid_pat_with_req.budget.request = mid_req_id.clone();
        let revoke_mid_identity = identity(&fixture, &human, 0xCE).await;
        let revoking_mid_registry = notarium_agents::mcp::ToolRegistry::new(
            fixture.control_plane.clone(),
            Arc::new(SystemAbilityCatalog::new(Arc::new(
                fixture.canonical.clone(),
            ))),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            Arc::new(RevokeDuringTelemetryBegin {
                inner: fixture.control.clone(),
                control: fixture.control.clone(),
                owner: human.clone(),
                pat_id: mid_pat_id,
                identity: revoke_mid_identity,
                revoked: std::sync::atomic::AtomicBool::new(false),
            }),
        );
        let mid_revoked_res = revoking_mid_registry
            .call_tool(
                McpInvocationContext {
                    account: mid_pat_with_req,
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xE2; 16]),
                },
                "get_note",
                json!({ "ref": note_a_id }),
            )
            .await;
        assert!(
            matches!(
                mid_revoked_res,
                Err(PortError::Domain(DomainError::AuthenticationFailed))
            ),
            "pg={pg}: mid-call revoked PAT must fail AuthenticationFailed, got {:?}",
            mid_revoked_res.err()
        );
        let calls_page = fixture
            .control
            .list_agent_calls(human.clone(), ControlPageRequest::new(50, None).unwrap())
            .await
            .expect("list_agent_calls after mid-call PAT revocation");
        let mid_call_rec = calls_page
            .items
            .iter()
            .find(|item| item.start.request == mid_req_id)
            .expect("mid-call revoked ExternalMcp call must be recorded in list_agent_calls");
        assert_eq!(
            mid_call_rec.outcome,
            Some(notarium_core::ports::AgentOutcome::Failed),
            "pg={pg}: mid-call revoked ExternalMcp call must record AgentOutcome::Failed"
        );
        assert_eq!(
            mid_call_rec.output_bytes,
            Some(0),
            "pg={pg}: mid-call revoked ExternalMcp call must record output_bytes == 0"
        );
    })
    .await;

    // 25c. ExternalMcp `search` PAT revocation at `finish_external_agent_call`
    //      must fail closed with `AuthenticationFailed`, record `Failed` + `0`
    //      `output_bytes`, AND commit ZERO rows in `agent_retrievals` (atomic
    //      single-TX release gate).
    box_step(|| async {
        let retrievals_before = fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM agent_retrievals")
            .await;
        let search_pat = fixture.pat(BearerScope::Read, false).await;
        let search_pat_id = match search_pat.auth().credential() {
            Some(notarium_core::auth::AuthenticatedCredential::Pat(id)) => id.clone(),
            other => panic!("expected PAT credential, got {other:?}"),
        };
        let search_req_id = RequestId::from_bytes([0xE3; 16]);
        let mut search_pat_req = search_pat.clone();
        search_pat_req.budget.request = search_req_id.clone();
        let revoke_search_identity = identity(&fixture, &human, 0xCF).await;
        let revoking_search_registry = notarium_agents::mcp::ToolRegistry::new(
            fixture.control_plane.clone(),
            Arc::new(SystemAbilityCatalog::new(Arc::new(
                fixture.canonical.clone(),
            ))),
            Arc::new(TestEngine(
                fixture.canonical.clone(),
                fixture.projections.clone(),
            )),
            Arc::new(InterceptTelemetryFinish {
                inner: fixture.control.clone(),
                action: FinishAction::Revoke(Box::new(RevokeAtFinish {
                    control: fixture.control.clone(),
                    owner: human.clone(),
                    pat_id: search_pat_id,
                    identity: revoke_search_identity,
                    revoked: std::sync::atomic::AtomicBool::new(false),
                })),
            }),
        );
        let revoked_search = revoking_search_registry
            .call_tool(
                McpInvocationContext {
                    account: search_pat_req,
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xE3; 16]),
                },
                "search",
                json!({ "query": "alpha", "project": proj_handle }),
            )
            .await;
        assert!(
            matches!(
                revoked_search,
                Err(PortError::Domain(DomainError::AuthenticationFailed))
            ),
            "pg={pg}: search revoked during finish_external_agent_call must fail AuthenticationFailed, got {:?}",
            revoked_search.err()
        );
        let retrievals_after = fixture
            .storage
            .observer
            .count("SELECT COUNT(*) FROM agent_retrievals")
            .await;
        assert_eq!(
            retrievals_after, retrievals_before,
            "pg={pg}: revoked search must leave 0 new rows in agent_retrievals"
        );
        let calls_page = fixture
            .control
            .list_agent_calls(human.clone(), ControlPageRequest::new(50, None).unwrap())
            .await
            .expect("list_agent_calls after revoked search");
        let search_call_rec = calls_page
            .items
            .iter()
            .find(|item| item.start.request == search_req_id)
            .expect("revoked search call must be recorded in list_agent_calls");
        assert_eq!(
            search_call_rec.outcome,
            Some(notarium_core::ports::AgentOutcome::Failed),
            "pg={pg}: revoked search must record AgentOutcome::Failed"
        );
        assert_eq!(
            search_call_rec.output_bytes,
            Some(0),
            "pg={pg}: revoked search must record output_bytes == 0"
        );
    })
    .await;

    // 25d. Interrupt release while the Control writer is blocked. A completed
    // mutation still requires a same-key retry, even if its reply was withheld.
    box_step(|| async {
        use notarium_core::error::{CommitEffect, RetryAdvice};

        for (tag, deadline, write) in [
            (0xDA, false, false),
            (0xDB, true, false),
            (0xDC, false, true),
        ] {
            let wait = Arc::new(FinishWait {
                deadline,
                ..Default::default()
            });
            let registry = ToolRegistry::new(
                fixture.control_plane.clone(),
                Arc::new(SystemAbilityCatalog::new(Arc::new(
                    fixture.canonical.clone(),
                ))),
                Arc::new(TestEngine(
                    fixture.canonical.clone(),
                    fixture.projections.clone(),
                )),
                Arc::new(InterceptTelemetryFinish {
                    inner: fixture.control.clone(),
                    action: FinishAction::Wait(wait.clone()),
                }),
            );
            let mut account = human.clone();
            account.budget = budget();
            account.budget.request = RequestId::from_bytes([tag; 16]);
            let cancellation = account.budget.cancellation.clone();
            let ctx = McpInvocationContext {
                account,
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([tag; 16]),
            };
            let (tool, args) = if write {
                (
                    "create_note",
                    json!({"project": proj_handle, "title": "Interrupted", "body": "Committed"}),
                )
            } else {
                ("search", json!({"query": "alpha", "project": proj_handle}))
            };
            let observer = &mut fixture.storage.observer;
            let before = observer
                .count("SELECT COUNT(*) FROM agent_retrievals")
                .await;
            let interrupt = async {
                wait.entered.notified().await;
                if pg {
                    observer.execute("BEGIN").await;
                    observer
                        .execute("LOCK TABLE agent_calls IN SHARE MODE")
                        .await;
                } else {
                    observer.execute("BEGIN IMMEDIATE").await;
                }
                wait.release.notify_one();
                wait.polling.notified().await;
                if !deadline {
                    cancellation.cancel();
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                observer.execute("ROLLBACK").await;
            };
            let (result, ()) = timeout(Duration::from_secs(8), async {
                tokio::join!(registry.call_tool(ctx, tool, args), interrupt)
            })
            .await
            .expect("external release stalled");
            let failure = match result {
                Err(PortError::Cancelled(failure)) if !deadline => failure,
                Err(PortError::DeadlineExceeded(failure)) if deadline => failure,
                other => panic!("pg={pg} tag={tag}: unexpected release: {:?}", other.err()),
            };
            assert_eq!(
                observer
                    .count("SELECT COUNT(*) FROM agent_retrievals")
                    .await,
                before
            );
            assert_eq!(wait.audits.load(std::sync::atomic::Ordering::SeqCst), 1);
            let audit = fixture
                .control
                .get_agent_call(human.clone(), wait.call.get().unwrap().clone())
                .await
                .unwrap();
            assert_eq!(audit.output_bytes, Some(0));
            if write {
                assert_eq!(failure.effect(), CommitEffect::Unknown);
                assert_eq!(failure.retry(), RetryAdvice::RetrySameCommand);
                assert_eq!(audit.outcome, Some(AgentOutcome::Unknown));
                assert_eq!(audit.failure, Some(AgentFailure::Unknown));
            } else {
                assert_eq!(failure.effect(), CommitEffect::NotCommitted);
                assert_eq!(audit.outcome, Some(AgentOutcome::Failed));
                assert_eq!(
                    audit.failure,
                    Some(if deadline {
                        AgentFailure::DeadlineExceeded
                    } else {
                        AgentFailure::Cancelled
                    })
                );
            }
        }
    })
    .await;

    (fixture, human, proj_id, search, proj_harness)
}

async fn check_ability_pagination(
    pg: bool,
    fixture: &RuntimeFixture,
    human: AccountContext,
    proj_id: FolderId,
    search: &SearchEngine,
) {
    use notarium_core::model::FolderRef;
    use std::collections::{BTreeMap, BTreeSet};

    let owner_id = fixture.human.auth().principal().clone();
    let personal_scope = fixture.personal_scope().await;
    let personal_rec = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .unwrap();
    let proj_handle = format!("{}/main-proj", personal_rec.slug);

    // 26. `start_session` with >50 abilities returns `abilitiesTruncated: true`
    //     and an opaque `ab_` `abilitiesNextCursor` that continues cleanly via
    //     `list_abilities`, rejects non-canonical hex tokens with `CursorStale`,
    //     and rejects altered filter parameters with `CursorScopeMismatch`.
    let ability_owner = human.clone();
    for i in 0u16..52 {
        let mut key_bytes = [0xD4u8; 16];
        key_bytes[14..16].copy_from_slice(&i.to_be_bytes());
        let created = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: ability_owner.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes(key_bytes),
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "name": format!("paged-skill-{i:02}"),
                    "description": format!("Paged skill {i}"),
                    "instructions": format!("Instructions {i}"),
                    "scope": { "kind": "space" },
                }),
            )
            .await
            .expect("create_ability for >50 paging test");
        assert!(created.structured_content["ref"].as_str().is_some());
    }
    let boot = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xD5; 16]),
            },
            "start_session",
            json!({ "task": "check ability bootstrap paging" }),
        )
        .await
        .expect("start_session with >50 abilities")
        .structured_content;
    assert_eq!(
        boot["abilities"].as_array().map(Vec::len),
        Some(50),
        "pg={pg}: start_session must cap bootstrap abilities at 50"
    );
    assert_eq!(
        boot["abilitiesTruncated"].as_bool(),
        Some(true),
        "pg={pg}: start_session must flag abilitiesTruncated=true when >50 abilities exist"
    );
    let next_cursor = boot["abilitiesNextCursor"]
        .as_str()
        .expect("start_session must emit abilitiesNextCursor when truncated");
    assert!(
        next_cursor.starts_with("ab_"),
        "pg={pg}: abilitiesNextCursor must use opaque server-side ab_ token, got {next_cursor}"
    );
    let uppercase_cursor = format!("ab_{}", next_cursor["ab_".len()..].to_ascii_uppercase());
    if uppercase_cursor != next_cursor {
        let upper_err = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: ability_owner.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xD5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "list_abilities",
                json!({ "cursor": uppercase_cursor }),
            )
            .await;
        assert!(
            matches!(
                upper_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::CursorStale
            ),
            "pg={pg}: non-canonical uppercase ab_ cursor must fail CursorStale, got {:?}",
            upper_err.err()
        );
    }
    let filter_mismatch = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xD5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                ]),
            },
            "list_abilities",
            json!({ "cursor": next_cursor, "kind": "role" }),
        )
        .await;
    assert!(
        matches!(
            filter_mismatch,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: altered filter on ab_ cursor must fail CursorScopeMismatch, got {:?}",
        filter_mismatch.err()
    );
    let page2 = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xD6; 16]),
            },
            "list_abilities",
            json!({ "cursor": next_cursor }),
        )
        .await
        .expect("list_abilities must accept start_session abilitiesNextCursor")
        .structured_content;
    assert!(
        page2["items"]
            .as_array()
            .is_some_and(|items| items.len() >= 2),
        "pg={pg}: page 2 via abilitiesNextCursor must return remaining abilities, got {page2}"
    );

    // 26b. Dual-dialect `list_abilities` Stage 1/2/3 continuation invariants +
    //      `space` overriding cross-Space `session` pagination + `start_session`
    //      with >50 abilities on a `ProjectUnavailable` episode.
    Box::pin(async {
        let s2_space = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(fixture, &human, 0xCC).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xC2; 16]),
                    kind: SpaceKind::Shared,
                    name: "Ability Cursor Target S2".into(),
                },
            },
        )
        .await
        .expect("create secondary Shared Space s2")
        .value;
    let s2_rec = fixture
        .canonical
        .read_space(&s2_space.history.space_id)
        .await
        .expect("read s2 space");
    let s2_p1_id = FolderId::from_bytes([0xC2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let s2_p2_id = FolderId::from_bytes([0xC2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    for (fid, slug, name) in [
        (&s2_p1_id, "s2-proj-a", "S2 Proj A"),
        (&s2_p2_id, "s2-proj-b", "S2 Proj B"),
    ] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: s2_rec.scope.clone(),
                active_epoch: s2_rec.active_epoch,
                folder_id: fid.clone(),
                parent: None,
                slug: slug.into(),
                display_name: name.into(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .expect("create s2 project");
    }
    let s2_p1_handle = format!("{}/s2-proj-a", s2_rec.slug);
    let s2_p2_handle = format!("{}/s2-proj-b", s2_rec.slug);
    let human_with_s2 = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .expect("refresh human auth with s2 grant"),
        budget(),
    );
    let listener_26b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_26b = super::runtime_ability_cases::loopback_provider_with_output(
        fixture,
        &human_with_s2,
        &listener_26b,
        0xB2,
        true,
        1024,
    )
    .await;
    let listener_26b_alt = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_26b_alt = super::runtime_ability_cases::loopback_provider_with_output(
        fixture,
        &human_with_s2,
        &listener_26b_alt,
        0xB4,
        true,
        1024,
    )
    .await;
    let s1_primary_project = FolderRef {
        space_id: personal_scope.scope().space_id.clone(),
        folder_id: proj_id.clone(),
    };
    for (prov, seed_base) in [(&local_26b, 0xB6u8), (&local_26b_alt, 0x70u8)] {
        approve_disclosure(
            fixture,
            &human_with_s2,
            prov,
            seed_base,
            ProviderAttachmentTarget::Personal {
                owner: owner_id.clone(),
                space: personal_scope.scope().space_id.clone(),
            },
            BTreeSet::from([
                DocClass::UserDoc,
                DocClass::AgentMemory,
                DocClass::Skill,
                DocClass::Profile,
            ]),
        )
        .await;
        approve_disclosure(
            fixture,
            &human_with_s2,
            prov,
            seed_base.wrapping_add(4),
            ProviderAttachmentTarget::Project(s1_primary_project.clone()),
            BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]),
        )
        .await;
        approve_disclosure(
            fixture,
            &human_with_s2,
            prov,
            seed_base.wrapping_add(8),
            ProviderAttachmentTarget::Personal {
                owner: owner_id.clone(),
                space: s2_rec.scope.space_id.clone(),
            },
            BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]),
        )
        .await;
        approve_disclosure(
            fixture,
            &human_with_s2,
            prov,
            seed_base.wrapping_add(12),
            ProviderAttachmentTarget::Space(s2_rec.scope.space_id.clone()),
            BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]),
        )
        .await;
    }
    // Create 2 Space-level abilities in s2 and 2 project-level abilities in each of s2_p1 & s2_p2.
    for (idx, (name, scope_val)) in [
        (
            "s2-space-skill-a",
            json!({ "kind": "space", "space": s2_rec.slug }),
        ),
        (
            "s2-space-skill-b",
            json!({ "kind": "space", "space": s2_rec.slug }),
        ),
        (
            "s2-p1-skill-a",
            json!({ "kind": "project", "project": s2_p1_handle }),
        ),
        (
            "s2-p1-skill-b",
            json!({ "kind": "project", "project": s2_p1_handle }),
        ),
        (
            "s2-p2-skill-a",
            json!({ "kind": "project", "project": s2_p2_handle }),
        ),
        (
            "s2-p2-skill-b",
            json!({ "kind": "project", "project": s2_p2_handle }),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let created = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human_with_s2.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xC3, idx as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "name": name,
                    "description": format!("Cursor test {name}"),
                    "instructions": "Instructions",
                    "scope": scope_val,
                }),
            )
            .await
            .expect("create s2 ability");
        assert!(created.structured_content["ref"].as_str().is_some());
    }

    let make_in_app_run = |tag: u8, grants: BTreeMap<SpaceId, notarium_core::auth::SpaceGrant>| {
        let run_auth = human_with_s2
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([0xC4, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, tag]),
                personal_scope.scope().space_id.clone(),
                ChatAudience::Personal,
                grants,
            )
            .expect("create Personal AgentRun");
        let run_acc = AccountContext::new(run_auth.clone(), budget());
        (run_auth, run_acc)
    };
    let in_app_ctx = |acc: &AccountContext, seed: u8| McpInvocationContext {
        account: acc.clone(),
        target: EgressTarget::InAppProvider {
            provider: local_26b.resource.id.clone(),
            model: local_26b.model.clone(),
            primary_project: Some(s1_primary_project.clone()),
        },
        request_key: CommandKey::from_bytes([
            0xC5, seed, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, seed,
        ]),
    };

    // Start an episode bound to `personal_space / main-proj` (`s1`).
    let ep_s1_boot = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: human_with_s2.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC5, 0xAA, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "start_session",
            json!({ "project": proj_handle, "task": "s1 project session" }),
        )
        .await
        .expect("start_session on s1 project")
        .structured_content;
    let ep_s1_id = ep_s1_boot["session"]["id"]
        .as_str()
        .expect("ep_s1 id")
        .to_owned();

    let ep_s1_parsed = EpisodeId::parse(&ep_s1_id).expect("parse ep_s1_id");
    // (a) Valid `space: s2` overrides cross-Space `session: ep_s1` across Page 1 -> Page 2!
    let (auth_override, _) = make_in_app_run(1, human_with_s2.auth().spaces().clone());
    let acc_override =
        AccountContext::new(auth_override.with_chat_episode(ep_s1_parsed.clone()), budget());
    let s2_space_page1 = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_override, 1),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "space": s2_rec.slug,
                "session": ep_s1_id,
                "limit": 1,
            }),
        )
        .await
        .expect("page 1 with explicit space overriding cross-Space session")
        .structured_content;
    let s2_space_cursor = s2_space_page1["nextCursor"]
        .as_str()
        .expect("s2 space page 1 nextCursor")
        .to_owned();
    let s2_space_page2 = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_override, 2),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "space": s2_rec.slug,
                "session": ep_s1_id,
                "cursor": s2_space_cursor,
                "limit": 1,
            }),
        )
        .await
        .expect("page 2 with explicit space overriding cross-Space session must succeed")
        .structured_content;
    assert_eq!(
        s2_space_page2["items"].as_array().map(Vec::len),
        Some(1),
        "pg={pg}: page 2 with space overriding cross-Space session must return second item"
    );

    // (b) Stage 2 cross-Space target (omitting `space` and targeting `project: s1/main-proj`
    //     against an `s2` cursor) fails `ResourceNotFound` BEFORE same-Space `CursorScopeMismatch`,
    //     with ZERO taint!
    let (auth_stage2_base, _) = make_in_app_run(1, human_with_s2.auth().spaces().clone());
    let auth_stage2 = auth_stage2_base.with_chat_episode(ep_s1_parsed.clone());
    let acc_stage2 = AccountContext::new(auth_stage2.clone(), budget());
    let stage2_cross_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_stage2, 3),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "project": proj_handle,
                "cursor": s2_space_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            stage2_cross_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: Stage 2 cross-Space target on explicit-space cursor must fail ResourceNotFound, got {:?}",
        stage2_cross_err.err()
    );
    assert!(
        !auth_stage2.taint().is_tainted(),
        "pg={pg}: Stage 2 cross-Space cursor rejection must leave BranchTaint untainted"
    );

    // (c) Issue a project-scoped cursor on `s2_p1`:
    let (_auth_p1, acc_p1) = make_in_app_run(2, human_with_s2.auth().spaces().clone());
    let s2_p1_page1 = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_p1, 4),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "project",
                "project": s2_p1_handle,
                "limit": 1,
            }),
        )
        .await
        .expect("s2_p1 page 1")
        .structured_content;
    let s2_p1_cursor = s2_p1_page1["nextCursor"]
        .as_str()
        .expect("s2_p1 nextCursor")
        .to_owned();

    // Stage 1 (zero taint): different grant / narrowed write_classes or different egress target
    // rejects at Stage 1 with `CursorScopeMismatch` and ZERO taint!
    let mut narrowed_grants = human_with_s2.auth().spaces().clone();
    if let Some(g) = narrowed_grants.get_mut(&s2_rec.scope.space_id) {
        g.write_classes.clear();
    }
    let (auth_stage1_grant, acc_stage1_grant) = make_in_app_run(2, narrowed_grants);
    let stage1_grant_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_stage1_grant, 5),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "project",
                "project": s2_p2_handle,
                "cursor": s2_p1_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            stage1_grant_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: Stage 1 grant mismatch must fail CursorScopeMismatch, got {:?}",
        stage1_grant_err.err()
    );
    assert!(
        !auth_stage1_grant.taint().is_tainted(),
        "pg={pg}: Stage 1 grant mismatch must leave BranchTaint untainted"
    );
    // Stage 1 receiver isolation: keep the EXACT same AgentRunId and grants,
    // changing ONLY the admitted egress receiver (`local_26b_alt`), and verify
    // Stage 1 rejects with `CursorScopeMismatch` and ZERO taint.
    let (auth_stage1_receiver, acc_stage1_receiver) =
        make_in_app_run(2, human_with_s2.auth().spaces().clone());
    let stage1_egress_err = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: acc_stage1_receiver,
                target: EgressTarget::InAppProvider {
                    provider: local_26b_alt.resource.id.clone(),
                    model: local_26b_alt.model.clone(),
                    primary_project: Some(s1_primary_project.clone()),
                },
                request_key: CommandKey::from_bytes([
                    0xC5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6,
                ]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "project",
                "project": s2_p1_handle,
                "cursor": s2_p1_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            stage1_egress_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: Stage 1 receiver-only mismatch must fail CursorScopeMismatch, got {:?}",
        stage1_egress_err.err()
    );
    assert!(
        !auth_stage1_receiver.taint().is_tainted(),
        "pg={pg}: Stage 1 receiver-only mismatch must leave BranchTaint untainted"
    );

    // Stage 3a (same-Space foreign-project mismatch): same actor & grants targeting `s2_p2`
    // passes Stage 1 & Stage 2, witnesses foreign Space `s2`, and fails `CursorScopeMismatch` WITH taint!
    let (auth_stage3, acc_stage3) = make_in_app_run(2, human_with_s2.auth().spaces().clone());
    let stage3_proj_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_stage3, 7),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "project",
                "project": s2_p2_handle,
                "cursor": s2_p1_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            stage3_proj_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: Stage 3 same-Space foreign-project mismatch must fail CursorScopeMismatch, got {:?}",
        stage3_proj_err.err()
    );
    assert!(
        auth_stage3.taint().is_tainted(),
        "pg={pg}: Stage 3 same-Space foreign-project mismatch must commit BranchTaint"
    );

    // (c1) Stage 2 edge-case matrix (all zero-taint):
    Box::pin(async {
    // 1. `view: "authoring", scope: "system"` cursor replayed with foreign `space: s2` -> `ResourceNotFound`.
    let (_auth_sys1, acc_sys1) = make_in_app_run(2, human_with_s2.auth().spaces().clone());
    let sys_page1 = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_sys1, 14),
            "list_abilities",
            json!({
                "view": "authoring",
                "scope": "system",
                "limit": 1,
            }),
        )
        .await
        .expect("authoring system page 1")
        .structured_content;
    let sys_cursor = sys_page1["nextCursor"]
        .as_str()
        .expect("authoring system page 1 must emit nextCursor");
    {
        let (auth_sys2, acc_sys2) = make_in_app_run(2, human_with_s2.auth().spaces().clone());
        let sys_cross_err = fixture
            .registry
            .call_tool(
                in_app_ctx(&acc_sys2, 15),
                "list_abilities",
                json!({
                    "view": "authoring",
                    "scope": "system",
                    "space": s2_rec.slug,
                    "cursor": sys_cursor,
                    "limit": 1,
                }),
            )
            .await;
        assert!(
            matches!(
                sys_cross_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: system_only cursor replayed with foreign space must fail ResourceNotFound, got {:?}",
            sys_cross_err.err()
        );
        assert!(
            !auth_sys2.taint().is_tainted(),
            "pg={pg}: system_only cross-Space cursor rejection must leave taint clear"
        );
    }
    // 2. External caller with NO personal Space grant (default_space == None) replaying
    //    unscoped cursor with explicit `space: s2` -> `ResourceNotFound`.
    let mut s2_only_grants = BTreeMap::new();
    s2_only_grants.insert(
        s2_rec.scope.space_id.clone(),
        human_with_s2
            .auth()
            .spaces()
            .get(&s2_rec.scope.space_id)
            .unwrap()
            .clone(),
    );
    let ext_no_default_auth = human_with_s2
        .auth()
        .for_pat(s2_only_grants)
        .expect("narrow PAT to s2 only");
    let ext_no_default_acc = AccountContext::new(ext_no_default_auth, budget());
    let ext_sys_page1 = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ext_no_default_acc.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC5, 16, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 16,
                ]),
            },
            "list_abilities",
            json!({
                "view": "authoring",
                "scope": "system",
                "limit": 1,
            }),
        )
        .await
        .expect("external no-default page 1")
        .structured_content;
    let ext_cursor = ext_sys_page1["nextCursor"]
        .as_str()
        .expect("external no-default authoring system page 1 must emit nextCursor");
    {
        let ext_cross_err = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: ext_no_default_acc.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xC5, 17, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 17,
                    ]),
                },
                "list_abilities",
                json!({
                    "view": "authoring",
                    "scope": "system",
                    "space": s2_rec.slug,
                    "cursor": ext_cursor,
                    "limit": 1,
                }),
            )
            .await;
        assert!(
            matches!(
                ext_cross_err,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: external caller without default Space replaying with foreign space must fail ResourceNotFound, got {:?}",
            ext_cross_err.err()
        );
    }
    })
    .await;
    Box::pin(async {
    // 3. Space-level cursor (`s2_space_cursor`) + same-Space `project: s2_p1_handle` ->
    //    Stage 2 `CursorScopeMismatch` with ZERO taint.
    let (auth_sp_to_proj, _) = make_in_app_run(1, human_with_s2.auth().spaces().clone());
    let acc_sp_to_proj = AccountContext::new(
        auth_sp_to_proj.clone().with_chat_episode(ep_s1_parsed.clone()),
        budget(),
    );
    let sp_to_proj_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_sp_to_proj, 18),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "space": s2_rec.slug,
                "project": s2_p1_handle,
                "cursor": s2_space_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            sp_to_proj_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: Space-level cursor with same-Space project must fail Stage 2 CursorScopeMismatch, got {:?}",
        sp_to_proj_err.err()
    );
    assert!(
        !auth_sp_to_proj.taint().is_tainted(),
        "pg={pg}: Stage 2 Space-to-project CursorScopeMismatch must leave taint clear"
    );
    // 4. Space-level cursor (`s2_space_cursor`) + same-Space `space: s2` + same-Space
    //    `session: ep_s2_p1` (`View::Runtime`) -> Stage 2 `CursorScopeMismatch` with ZERO taint.
    let ep_s2_boot = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: human_with_s2.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC5, 0xAB, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "start_session",
            json!({ "project": s2_p1_handle, "task": "s2 project session" }),
        )
        .await
        .expect("start_session on s2 project")
        .structured_content;
    let ep_s2_id = ep_s2_boot["session"]["id"].as_str().unwrap().to_owned();
    let ep_s2_parsed = EpisodeId::parse(&ep_s2_id).expect("parse ep_s2_id");
    let (auth_sp_ep_base, _) = make_in_app_run(1, human_with_s2.auth().spaces().clone());
    let auth_sp_ep = auth_sp_ep_base.with_chat_episode(ep_s2_parsed);
    let acc_sp_ep = AccountContext::new(auth_sp_ep.clone(), budget());
    let sp_ep_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_sp_ep, 19),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "space": s2_rec.slug,
                "session": ep_s2_id,
                "cursor": s2_space_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            sp_ep_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: Space-level cursor with same-Space runtime session must fail Stage 2 CursorScopeMismatch, got {:?}",
        sp_ep_err.err()
    );
    assert!(
        !auth_sp_ep.taint().is_tainted(),
        "pg={pg}: Stage 2 same-Space session CursorScopeMismatch must leave taint clear"
    );
    // 5. Project-level cursor (`s2_p1_cursor`) + `space: s2` dropping `project` ->
    //    Stage 2 `CursorScopeMismatch` with ZERO taint.
    let (auth_drop_proj, acc_drop_proj) =
        make_in_app_run(2, human_with_s2.auth().spaces().clone());
    let drop_proj_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_drop_proj, 20),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "project",
                "space": s2_rec.slug,
                "cursor": s2_p1_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            drop_proj_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: project cursor replayed with space-only must fail Stage 2 CursorScopeMismatch, got {:?}",
        drop_proj_err.err()
    );
    assert!(
        !auth_drop_proj.taint().is_tainted(),
        "pg={pg}: Stage 2 dropped-project CursorScopeMismatch must leave taint clear"
    );
    })
    .await;
    Box::pin(async {
    // 6. Foreign Space cursor replayed with omitted `space`/`project`/`session` and
    //    `primary_project: None` -> Stage 2 `ResourceNotFound` with ZERO taint.
    let (auth_no_pp1, acc_no_pp1) = make_in_app_run(3, human_with_s2.auth().spaces().clone());
    let _ = auth_no_pp1;
    let no_pp_p1 = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: acc_no_pp1,
                target: EgressTarget::InAppProvider {
                    provider: local_26b.resource.id.clone(),
                    model: local_26b.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xC5, 21, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 21,
                ]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "space": s2_rec.slug,
                "limit": 1,
            }),
        )
        .await
        .expect("no-primary-project foreign space page 1")
        .structured_content;
    let no_pp_cursor = no_pp_p1["nextCursor"].as_str().unwrap().to_owned();
    let (auth_no_pp2, acc_no_pp2) = make_in_app_run(3, human_with_s2.auth().spaces().clone());
    let no_pp_omit_err = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: acc_no_pp2,
                target: EgressTarget::InAppProvider {
                    provider: local_26b.resource.id.clone(),
                    model: local_26b.model.clone(),
                    primary_project: None,
                },
                request_key: CommandKey::from_bytes([
                    0xC5, 22, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 22,
                ]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "cursor": no_pp_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            no_pp_omit_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: foreign Space cursor replayed with omitted space/project/session must fail ResourceNotFound, got {:?}",
        no_pp_omit_err.err()
    );
    assert!(
        !auth_no_pp2.taint().is_tainted(),
        "pg={pg}: omitted-target foreign cursor rejection must leave taint clear"
    );
    })
    .await;
    Box::pin(async {
    // 7. Episode with `ProjectUnavailable` in an un-admitted Space (`unavailable_project_space == None`)
    //    replaying `no_pp_cursor` (same grants!) must fail Stage 2 `ResourceNotFound` with ZERO taint.
    let s3_space = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: identity(fixture, &human, 0xCD).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xC3; 16]),
                    kind: SpaceKind::Shared,
                    name: "Unadmitted Episode Space S3".into(),
                },
            },
        )
        .await
        .expect("create s3 space")
        .value;
    let s3_rec = fixture
        .canonical
        .read_space(&s3_space.history.space_id)
        .await
        .expect("read s3 space");
    let s3_p1_id = FolderId::from_bytes([0xC3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: s3_rec.scope.clone(),
            active_epoch: s3_rec.active_epoch,
            folder_id: s3_p1_id.clone(),
            parent: None,
            slug: "s3-proj".into(),
            display_name: "S3 Proj".into(),
            is_project: true,
            project_slug: Some("s3-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .expect("create s3 project");
    let human_with_s3 = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .expect("refresh human auth with s3 grant"),
        budget(),
    );
    let ep_s3_boot = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: human_with_s3.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC5, 0xAC, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "start_session",
            json!({ "project": format!("{}/s3-proj", s3_rec.slug), "task": "s3 unadmitted ep" }),
        )
        .await
        .expect("start_session on s3 project")
        .structured_content;
    let ep_s3_id = ep_s3_boot["session"]["id"].as_str().unwrap().to_owned();
    let ep_s3_parsed = EpisodeId::parse(&ep_s3_id).expect("parse ep_s3_id");
    // Archive `s3`, then mint a fresh unnarrowed human context: `s3` is no longer
    // in `auth.spaces()`, so `get_episode(ep_s3)` succeeds with
    // `ProjectUnavailable` and `unavailable_project_space == None`.
    let s3_space_ctx = SpaceContext::new(
        human_with_s3.auth().clone(),
        s3_rec.scope.clone(),
        budget(),
    )
    .expect("s3 space ctx");
    let s3_rev = fixture
        .control
        .context_scope(
            human_with_s3.clone(),
            notarium_core::ports::ContextScope::Space(s3_rec.scope.space_id.clone()),
        )
        .await
        .expect("read s3 context scope")
        .revision;
    fixture
        .control
        .change_space_lifecycle(
            s3_space_ctx,
            notarium_core::ports::SpaceLifecycleChange {
                command: CommandKey::from_bytes([
                    0xC5, 0xAD, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
                lifecycle: notarium_core::auth::SpaceLifecycle::Archived,
                expected: s3_rev,
            },
        )
        .await
        .expect("archive s3 space");
    let human_after_s3_archive = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .expect("refresh human auth after s3 archive"),
        budget(),
    );
    let loaded_unadm = fixture
        .control
        .get_episode(human_after_s3_archive.clone(), ep_s3_parsed)
        .await
        .expect("get_episode must succeed with ProjectUnavailable on archived s3");
    assert!(
        loaded_unadm
            .diagnostics
            .contains(&notarium_core::ports::EpisodeDiagnostic::ProjectUnavailable)
            && loaded_unadm.unavailable_project_space.is_none(),
        "pg={pg}: setup must produce ProjectUnavailable with unavailable_project_space == None, got {loaded_unadm:?}"
    );
    let ext_s2_p1 = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: human_after_s3_archive.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC5, 24, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 24,
                ]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "space": s2_rec.slug,
                "limit": 1,
            }),
        )
        .await
        .expect("external human_after_s3_archive s2 space page 1")
        .structured_content;
    let ext_s2_cursor = ext_s2_p1["nextCursor"].as_str().unwrap().to_owned();
    let unadm_err = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: human_after_s3_archive.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC5, 23, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 23,
                ]),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "space",
                "session": ep_s3_id,
                "cursor": ext_s2_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            unadm_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: ProjectUnavailable episode in un-admitted Space must fail Stage 2 ResourceNotFound, got {:?}",
        unadm_err.err()
    );
    })
    .await;

    // Stage 3b (Space incarnation rotation): rotate `s2`'s incarnation via `restore_cursors`,
    // then replay `s2_p1_cursor` -> must fail `HistoryIncarnationMismatch`!
    // (c2) `list_notes` Stage-1 cursor invariants on FOREIGN Space `s2_p1_handle`:
    //      seed 2 UserDoc notes so `nextCursor` is guaranteed present, then verify
    //      that limit mismatch and `s2` Editor->Viewer `write_classes` downgrade
    //      fail Stage 1 `CursorScopeMismatch` with ZERO taint (falling through to
    //      Stage 3 on foreign Space `s2` would taint), while editing an unrelated
    //      Space's grant preserves valid pagination.
    for (idx, title) in [(1u8, "S2 Stage1 Note A"), (2u8, "S2 Stage1 Note B")] {
        fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human_with_s2.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([
                        0xC5, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, idx,
                    ]),
                },
                "create_note",
                json!({
                    "project": s2_p1_handle,
                    "title": title,
                    "body": format!("# {title}\n\nForeign Space pagination seed."),
                }),
            )
            .await
            .expect("create note in foreign s2_p1_handle for list_notes Stage-1 checks");
    }
    let (_ln_auth, ln_acc) = make_in_app_run(9, human_with_s2.auth().spaces().clone());
    let ln_page1 = fixture
        .registry
        .call_tool(
            in_app_ctx(&ln_acc, 40),
            "list_notes",
            json!({ "project": s2_p1_handle, "limit": 1 }),
        )
        .await
        .expect("list_notes page 1 on foreign s2_p1_handle")
        .structured_content;
    let ln_cursor = ln_page1["nextCursor"]
        .as_str()
        .expect("2-note foreign project must emit list_notes nextCursor");

    let (auth_lim, acc_lim) = make_in_app_run(9, human_with_s2.auth().spaces().clone());
    let lim_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_lim, 41),
            "list_notes",
            json!({ "project": s2_p1_handle, "limit": 2, "cursor": ln_cursor }),
        )
        .await;
    assert!(
        matches!(
            lim_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: foreign list_notes limit mismatch must fail Stage 1 CursorScopeMismatch, got {:?}",
        lim_err.err()
    );
    assert!(
        !auth_lim.taint().is_tainted(),
        "pg={pg}: Stage-1 limit mismatch on foreign Space must not taint"
    );

    let mut downgraded = human_with_s2.auth().spaces().clone();
    if let Some(g) = downgraded.get_mut(&s2_rec.scope.space_id) {
        g.write_classes.clear();
    }
    let (auth_ro, acc_ro) = make_in_app_run(9, downgraded);
    let ro_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_ro, 42),
            "list_notes",
            json!({ "project": s2_p1_handle, "limit": 1, "cursor": ln_cursor }),
        )
        .await;
    assert!(
        matches!(
            ro_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::CursorScopeMismatch
        ),
        "pg={pg}: foreign list_notes write_classes downgrade must fail Stage 1 CursorScopeMismatch, got {:?}",
        ro_err.err()
    );
    assert!(
        !auth_ro.taint().is_tainted(),
        "pg={pg}: Stage-1 write_classes downgrade on foreign Space must not taint"
    );

    let mut unrelated_changed = human_with_s2.auth().spaces().clone();
    if let Some(g) = unrelated_changed.get_mut(&personal_scope.scope().space_id) {
        g.write_classes.clear();
    }
    let (_auth_unrel, acc_unrel) = make_in_app_run(9, unrelated_changed);
    let ok_page2 = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_unrel, 43),
            "list_notes",
            json!({ "project": s2_p1_handle, "limit": 1, "cursor": ln_cursor }),
        )
        .await;
    assert!(
        ok_page2.is_ok(),
        "pg={pg}: changing an unrelated Space grant must not break foreign list_notes pagination, got {:?}",
        ok_page2.err()
    );

    // (c2b) `list_notes` invalid filter syntax (missing `note.` prefix on
    //       schema-valid `field`/`fieldAny` keys) on a foreign project must fail
    //       `InvalidQuery` with ZERO taint inside `Filters::validate_syntax()`
    //       BEFORE target project resolution.
    for bad_args in [
        json!({
            "project": s2_p1_handle,
            "field": ["status:draft"],
        }),
        json!({
            "project": s2_p1_handle,
            "fieldAny": ["status"],
        }),
    ] {
        let (auth_bad_filt, acc_bad_filt) =
            make_in_app_run(10, human_with_s2.auth().spaces().clone());
        let bad_filt_err = fixture
            .registry
            .call_tool(in_app_ctx(&acc_bad_filt, 44), "list_notes", bad_args)
            .await;
        assert!(
            matches!(
                bad_filt_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidQuery
            ),
            "pg={pg}: list_notes filter without note. prefix must fail InvalidQuery, got {:?}",
            bad_filt_err.err()
        );
        assert!(
            !auth_bad_filt.taint().is_tainted(),
            "pg={pg}: list_notes syntax error on foreign project must not taint BranchTaint"
        );
    }

    // (c2c) `use_role(..., space, session)` on the SAME Space must preserve
    //       `episode.project_hint` (and bind project-scoped roles cleanly), while
    //       a concurrent `ExpectedEpisodeProject` mismatch fails `ScopeMismatch`,
    //       and `start_session` reconciles `session.diagnostics["role_unavailable"]`
    //       with the actual rendered `activeRole`.
    box_step(|| async {
        let role_proj_res = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                },
                "create_ability",
                json!({
                    "kind": "role",
                    "name": "same-space-proj-role",
                    "description": "Project role preserved across space+session",
                    "instructions": "Keep project hint.",
                    "scope": { "kind": "project", "project": proj_handle },
                }),
            )
            .await
            .expect("create project-scoped role");
        let space_role_res = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD5, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                },
                "create_ability",
                json!({
                    "kind": "role",
                    "name": "fallback-preview-role",
                    "description": "Space role for read-only preview",
                    "instructions": "Preview instructions.",
                    "scope": { "kind": "space" },
                }),
            )
            .await
            .expect("create space-scoped role");
        let _ = space_role_res;
        let started_ss = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD5, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]),
                },
                "start_session",
                json!({ "project": proj_handle }),
            )
            .await
            .expect("start_session on proj_handle")
            .structured_content;
        let ss_ep_str = started_ss["session"]["id"].as_str().unwrap().to_owned();
        let ss_ep_id = EpisodeId::parse(&ss_ep_str).unwrap();

        // Calling `use_role` with explicit SAME `space` + `session` (no `project`)
        // must preserve `episode.project_hint` and activate the project-scoped role!
        let bound_same_space = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD5, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4]),
                },
                "use_role",
                json!({
                    "name": "same-space-proj-role",
                    "space": personal_rec.slug,
                    "session": ss_ep_str,
                }),
            )
            .await
            .expect("use_role(space, session) on same Space must preserve project_hint");
        assert_eq!(bound_same_space.structured_content["name"], json!("same-space-proj-role"));
        let ep_after = fixture
            .control
            .get_episode(human.clone(), ss_ep_id.clone())
            .await
            .unwrap();
        assert_eq!(
            ep_after.project_hint.as_ref().map(|p| &p.folder_id),
            Some(&proj_id),
            "pg={pg}: use_role(space, session) on same Space must preserve episode.project_hint"
        );
        // Direct Control `BindRole` optimistic precondition check (`ExpectedEpisodeProject`):
        // expecting `Unscoped` while episode holds `proj_id` must fail `ScopeMismatch`.
        let stale_bind = fixture
            .control
            .update_episode(
                human.clone(),
                AccountMutation {
                    identity: identity(fixture, &human, 0xD6).await,
                    input: EpisodeMutation::BindRole(BindEpisodeRole {
                        episode: ss_ep_id.clone(),
                        active_role: ep_after.active_role.clone().unwrap(),
                        project_hint: None,
                        clear_project_hint: false,
                        expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Unscoped,
                    }),
                },
            )
            .await;
        assert!(
            matches!(
                stale_bind,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::ScopeMismatch
            ),
            "pg={pg}: BindRole with mismatched expected_project_hint must fail ScopeMismatch, got {:?}",
            stale_bind.err()
        );

        // Delete the bound role note so the stored `active_role` becomes broken.
        let proj_role_ref_str = role_proj_res.structured_content["ref"].as_str().unwrap().to_owned();
        fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD5, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5]),
                },
                "delete_ability",
                json!({ "ref": proj_role_ref_str }),
            )
            .await
            .expect("delete bound role to make stored active_role unavailable");

        // Resuming without a preview role must emit `session.diagnostics == ["role_unavailable"]`.
        let resumed_broken = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6]),
                },
                "start_session",
                json!({ "session": { "id": ss_ep_str } }),
            )
            .await
            .expect("resume session with deleted role")
            .structured_content;
        assert!(resumed_broken.get("activeRole").is_none());
        assert_eq!(
            resumed_broken["session"]["diagnostics"],
            json!(["role_unavailable"]),
            "pg={pg}: start_session with unavailable stored role must emit role_unavailable diagnostic"
        );

        // Read-only PAT previewing a healthy role on that same broken-role episode
        // must render `activeRole` AND omit `"role_unavailable"` from diagnostics.
        let ro_pat = fixture.pat(BearerScope::Read, false).await;
        let resumed_preview = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: ro_pat,
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD5, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7]),
                },
                "start_session",
                json!({
                    "session": { "id": ss_ep_str },
                    "role": "fallback-preview-role",
                }),
            )
            .await
            .expect("read-only preview start_session with healthy role")
            .structured_content;
        assert_eq!(
            resumed_preview["activeRole"]["name"],
            json!("fallback-preview-role")
        );
        assert!(
            resumed_preview["session"].get("diagnostics").is_none(),
            "pg={pg}: read-only preview rendering healthy activeRole must not emit stale role_unavailable diagnostic, got {:?}",
            resumed_preview["session"].get("diagnostics")
        );
    })
    .await;

    // (c2d) Regression checks for:
    //   1. Direct `SearchPort::search` with `folder: Some(..)` on a foreign Space returning
    //      zero hits commits `BranchTaint` (no zero-taint folder existence oracle).
    //   2. `resolve_note_alias_tx` Step 1 ignores unreadable/encrypted `slug_fold` matches
    //      instead of short-circuiting, preserving self-link rejection via `note_aliases`.
    //   3. `ProviderEgressRequest.approved_abilities` + `approved_abilities_auth`:
    //      succeeds under a project-narrowed Keeper auth (`readonly_abilities_in_project_only = true`)
    //      when un-narrowed schedule auth is supplied, rejects stale revision / wrong `AbilityScope`,
    //      and rejects `.abilities/` folder rename (even though `note_heads.head_rev_id` is unchanged).
    box_step(|| async {
        use notarium_core::{
            auth::{AuthenticatedCredential, EngineAuthContext, VerifiedHuman},
            query::{FieldFilterAstV1, Predicate},
            receipt::AwaitWatermarks,
        };
        // 1. Direct `SearchPort::search` on foreign `s2` with both punctuation-only
        //    ("!!!") and real alphanumeric non-matching ("zzznonexistenttoken999")
        //    queries, both folder-scoped and Space-wide, commits `BranchTaint` even
        //    on zero hits; paired primary-Space control remains untainted.
        for (idx, (query_text, folder_filter)) in [
            ("!!!", Some(s2_p1_id.clone())),
            ("zzznonexistenttoken999", Some(s2_p1_id.clone())),
            ("zzznonexistenttoken999", None),
        ]
        .into_iter()
        .enumerate()
        {
            let (auth_dir_search, _) =
                make_in_app_run(11 + idx as u8, human_with_s2.auth().spaces().clone());
            assert!(!auth_dir_search.taint().is_tainted());
            let search_s2_empty = search
                .search(
                    SpaceContext::new(auth_dir_search.clone(), s2_rec.scope.clone(), budget())
                        .unwrap(),
                    SearchQuery {
                        exclude_space_service: false,
                        text: query_text.to_owned(),
                        filter: FieldFilterAstV1 {
                            version: 1,
                            predicate: Predicate::All(Vec::new()),
                        },
                        classes: BTreeSet::from([DocClass::UserDoc]),
                        top_k: PageLimit::new(5).unwrap(),
                        model: None,
                        causal: CausalBasis::Await(AwaitWatermarks::default()),
                        include_chats: false,
                        folder: folder_filter,
                    },
                )
                .await
                .expect("direct search on foreign s2 must succeed");
            assert!(search_s2_empty.hits.is_empty());
            assert!(
                auth_dir_search.taint().is_tainted(),
                "pg={pg}: direct SearchPort::search ({query_text}) on foreign Space must commit BranchTaint even on zero hits"
            );
        }
        let (primary_search_ctrl, _) = make_in_app_run(15, human_with_s2.auth().spaces().clone());
        let primary_empty = search
            .search(
                SpaceContext::new(
                    primary_search_ctrl.clone(),
                    personal_scope.scope().clone(),
                    budget(),
                )
                .unwrap(),
                SearchQuery {
                    exclude_space_service: false,
                    text: "zzznonexistenttoken999".to_owned(),
                    filter: FieldFilterAstV1 {
                        version: 1,
                        predicate: Predicate::All(Vec::new()),
                    },
                    classes: BTreeSet::from([DocClass::UserDoc]),
                    top_k: PageLimit::new(5).unwrap(),
                    model: None,
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                    include_chats: false,
                    folder: Some(proj_id.clone()),
                },
            )
            .await
            .expect("primary-Space search control must succeed");
        assert!(primary_empty.hits.is_empty());
        assert!(
            !primary_search_ctrl.taint().is_tainted(),
            "pg={pg}: paired primary-Space direct search control must remain untainted"
        );

        // 2. `resolve_note_alias_tx` Step 1 must not short-circuit on `EncryptedNote` `slug_fold`:
        let enc_note_id = NoteId::from_bytes([0xD6, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        fixture
            .canonical
            .create_note(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([0xD6, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                        hash: ContentDigest::from_bytes([0xD6; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: enc_note_id,
                        parent: Some(proj_id.clone()),
                        slug: "enc-collision".to_owned(),
                        class: DocClass::EncryptedNote,
                        carrier: AGE_ARMOR.into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .expect("create EncryptedNote with slug enc-collision");
        let src_created = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                },
                "create_note",
                json!({
                    "project": proj_handle,
                    "fileName": "probe-src",
                    "body": "# enc-collision\n\nBody.",
                }),
            )
            .await
            .expect("create probe-src note with title enc-collision")
            .structured_content;
        let src_ref_str = src_created["noteId"].as_str().unwrap().to_owned();
        fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                },
                "edit_note",
                json!({
                    "ref": src_ref_str,
                    "operation": "replace",
                    "content": "# Probe Src Renamed\n\nBody.",
                }),
            )
            .await
            .expect("rename probe-src title to record note_aliases entry for enc-collision");
        let self_link_err = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]),
                },
                "link",
                json!({
                    "from": src_ref_str,
                    "relation": "references",
                    "toTitle": "enc-collision",
                }),
            )
            .await;
        assert!(
            matches!(
                self_link_err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidQuery
            ),
            "pg={pg}: EncryptedNote slug_fold must not short-circuit resolve_note_alias_tx and allow self-link via note_aliases, got {:?}",
            self_link_err.err()
        );

        // 3. `acquire_egress` `approved_abilities` + `approved_abilities_auth` + `.abilities/` rename fencing:
        let pin_role_res = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes([0xD6, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                },
                "create_ability",
                json!({
                    "kind": "role",
                    "name": "egress-pin-role",
                    "description": "Space role for acquire_egress tip & scope checks",
                    "instructions": "Egress pin check.",
                    "scope": { "kind": "space" },
                }),
            )
            .await
            .expect("create egress-pin-role")
            .structured_content;
        let AbilityIdentity::Note { note: pin_note_ref } =
            AbilityIdentity::parse_mute_key(pin_role_res["ref"].as_str().unwrap()).unwrap()
        else {
            panic!("expected note-backed ability ref");
        };
        let pin_role_note = pin_note_ref.note_id;
        let pin_role_meta = fixture
            .canonical
            .get_note_metadata(
                personal_scope.clone(),
                GetNote {
                    note: pin_role_note.clone(),
                    revision: None,
                    causal: CausalBasis::Await(AwaitWatermarks::default()),
                },
            )
            .await
            .expect("read egress-pin-role metadata");
        let pin_role_ref = AbilityRef {
            identity: AbilityIdentity::Note {
                note: NoteRef {
                    space_id: personal_scope.scope().space_id.clone(),
                    note_id: pin_role_note.clone(),
                },
            },
            scope: AbilityScope::Space(personal_scope.scope().space_id.clone()),
            revision: pin_role_meta.metadata.revision().clone(),
        };
        let keeper_run = AgentRunId::from_bytes([0xD6, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let keeper_sched = ScheduleId::from_bytes([0xD6, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        let keeper_base = EngineAuthContext::for_human(
            VerifiedHuman::attest(
                owner_id.clone(),
                GrantId::from_bytes([0xD6, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]),
                human.auth().spaces().clone(),
                false,
            )
            .with_credential(AuthenticatedCredential::ScheduledRun {
                schedule: keeper_sched,
                run: keeper_run.clone(),
                lease: LeaseEpoch::new(1).unwrap(),
            }),
        );
        let unnarrowed_keeper = keeper_base
            .for_keeper(
                keeper_run,
                personal_scope.scope().space_id.clone(),
                None,
                BTreeSet::from([NoteRef {
                    space_id: personal_scope.scope().space_id.clone(),
                    note_id: pin_role_note.clone(),
                }]),
            )
            .expect("mint un-narrowed keeper auth");
        // Narrow to project `proj_id` (sets `readonly_abilities_in_project_only = true`, matching search/recall).
        let narrowed_keeper = unnarrowed_keeper
            .restrict_to_project(&s1_primary_project)
            .expect("narrow keeper auth to primary project");
        let make_egress_req = |approved: Vec<AbilityRef>, auth: Option<EngineAuthContext>| {
            ProviderEgressRequest {
                origins: Vec::new(),
                primary: personal_scope.scope().clone(),
                project: Some(s1_primary_project.clone()),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: (!approved.is_empty()).then_some(
                    notarium_core::ports::ApprovedAbilitiesPin {
                        abilities: approved,
                        auth,
                        shadow_check_mutes: None,
                    },
                ),
            }
        };
        // With `approved_abilities_auth = Some(unnarrowed_keeper)`, query-narrowed Keeper succeeds!
        let mut ok_lease = fixture
            .canonical
            .acquire_egress(
                AccountContext::new(narrowed_keeper.clone(), budget()),
                make_egress_req(vec![pin_role_ref.clone()], Some(unnarrowed_keeper.clone())),
                Cancellation::default(),
            )
            .await
            .expect("pg/sqlite: acquire_egress with un-narrowed approved_abilities_auth must succeed for project-narrowed Keeper");
        ok_lease.close().await.unwrap();

        // Stale revision must fail closed (`ResourceNotFound`).
        let mut stale_ref = pin_role_ref.clone();
        stale_ref.revision = RevisionId::from_bytes([0xEE; 16]);
        let stale_err = fixture
            .canonical
            .acquire_egress(
                AccountContext::new(narrowed_keeper.clone(), budget()),
                make_egress_req(vec![stale_ref], Some(unnarrowed_keeper.clone())),
                Cancellation::default(),
            )
            .await;
        assert!(
            matches!(stale_err, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "pg={pg}: acquire_egress must reject stale approved ability revision, got {:?}",
            stale_err.err()
        );

        // Wrong `AbilityScope` (`Project` instead of `Space`) must fail closed (`ResourceNotFound`).
        let mut wrong_scope_ref = pin_role_ref.clone();
        wrong_scope_ref.scope = AbilityScope::Project(s1_primary_project.clone());
        let wrong_scope_err = fixture
            .canonical
            .acquire_egress(
                AccountContext::new(narrowed_keeper.clone(), budget()),
                make_egress_req(vec![wrong_scope_ref], Some(unnarrowed_keeper.clone())),
                Cancellation::default(),
            )
            .await;
        assert!(
            matches!(wrong_scope_err, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "pg={pg}: acquire_egress must reject mismatched approved AbilityScope, got {:?}",
            wrong_scope_err.err()
        );

        // A public write cannot change the scope of the Space catalog.
        let abilities_folder_id = pin_role_meta.parent.clone().expect(".abilities parent folder");
        let renamed_ab = fixture
            .canonical
            .rename_folder(
                personal_scope.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_scope.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([0xD6, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                        hash: ContentDigest::from_bytes([0xD7; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: RenameFolder {
                        folder: abilities_folder_id.clone(),
                        name: "disabled-abilities".to_owned(),
                    },
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            renamed_ab,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ));

        // Simulate out-of-band corruption without advancing the note revision.
        // Egress must still verify the live catalog identity independently.
        let set_ability_dir = |slug: &str| format!(
            "UPDATE folder_heads SET slug='{slug}', slug_fold='{slug}' WHERE space_id='{}' AND folder_id='{}'",
            personal_scope.scope().space_id.as_str(),
            abilities_folder_id.as_str(),
        );
        assert_eq!(fixture.canonical.execute_diagnostic_write_sql_for_test(
            &set_ability_dir("disabled-abilities")
        ).await.unwrap(), 1);
        let renamed_err = fixture
            .canonical
            .acquire_egress(
                AccountContext::new(narrowed_keeper, budget()),
                make_egress_req(vec![pin_role_ref], Some(unnarrowed_keeper)),
                Cancellation::default(),
            )
            .await;
        assert!(
            matches!(renamed_err, Err(PortError::Domain(DomainError::ResourceNotFound))),
            "pg={pg}: acquire_egress must reject approved ability after .abilities folder rename, got {:?}",
            renamed_err.err()
        );
        assert_eq!(fixture.canonical.execute_diagnostic_write_sql_for_test(
            &set_ability_dir(".abilities")
        ).await.unwrap(), 1);
    })
    .await;

    // (c3) Rotate s2's incarnation and assert cursor replay fails `HistoryIncarnationMismatch`.
    let s2_latest = fixture
        .canonical
        .read_space(&s2_rec.scope.space_id)
        .await
        .expect("read s2 before incarnation rotation");
    fixture
        .canonical
        .restore_cursors(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: budget(),
            },
            vec![notarium_core::receipt::ChangeCursor {
                scope: notarium_core::model::HistoryScope {
                    space_id: s2_latest.scope.space_id.clone(),
                    incarnation: HistoryIncarnation::from_bytes([0xC9; 16]),
                },
                after: s2_latest.last_seq,
            }],
        )
        .await
        .expect("rotate s2 incarnation");
    let (_auth_rot, acc_rot) = make_in_app_run(2, human_with_s2.auth().spaces().clone());
    let rot_err = fixture
        .registry
        .call_tool(
            in_app_ctx(&acc_rot, 8),
            "list_abilities",
            json!({
                "view": "runtime",
                "scope": "project",
                "project": s2_p1_handle,
                "cursor": s2_p1_cursor,
                "limit": 1,
            }),
        )
        .await;
    assert!(
        matches!(
            rot_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
        ),
        "pg={pg}: replaying list_abilities cursor after Space incarnation rotation must fail HistoryIncarnationMismatch, got {:?}",
        rot_err.err()
    );

    // (d) `start_session` with >50 abilities on a `ProjectUnavailable` episode must return
    //     `abilitiesTruncated == true` with `abilitiesNextCursor` omitted (and must not insert
    //     or evict active cursors).
    let gone_proj_id = FolderId::from_bytes([0xC6, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let personal_latest = fixture
        .canonical
        .read_space(&personal_scope.scope().space_id)
        .await
        .expect("read personal space for gone_proj");
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal_latest.scope.clone(),
            active_epoch: personal_latest.active_epoch,
            folder_id: gone_proj_id.clone(),
            parent: None,
            slug: "temp-gone-ab-proj".into(),
            display_name: "Temp Gone Ability Proj".into(),
            is_project: true,
            project_slug: Some("temp-gone-ab-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .expect("create temporary project for ProjectUnavailable bootstrap test");
    let gone_proj_handle = format!("{}/temp-gone-ab-proj", personal_latest.slug);
    let gone_start = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: human_with_s2.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC6, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                ]),
            },
            "start_session",
            json!({
                "project": gone_proj_handle,
                "task": "session bound to soon-trashed project",
                "session": { "name": "proj-unavail-paging-ep" },
            }),
        )
        .await
        .expect("start_session on temporary project")
        .structured_content;
    let gone_ep_id = gone_start["session"]["id"]
        .as_str()
        .expect("gone episode id")
        .to_owned();
    let trashed_rows = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE folder_heads SET lifecycle_state='trashed' WHERE space_id='{}' AND folder_id='{}'",
            personal_latest.scope.space_id.as_str(),
            gone_proj_id.as_str(),
        ))
        .await
        .expect("trash temp-gone-ab-proj");
    assert_eq!(trashed_rows, 1);

    // Fill the per-principal `ContinuationStore` quota (64 active cursors) for
    // `ability_owner` BEFORE `ProjectUnavailable` `start_session`, then verify
    // the oldest active cursor still opens (proving zero cursor insertion/eviction).
    let mut oldest_active_cursor: Option<String> = None;
    for q in 0u16..64 {
        let mut key_bytes = [0xC6u8; 16];
        key_bytes[13] = 0xAA;
        key_bytes[14..16].copy_from_slice(&q.to_be_bytes());
        let page = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: ability_owner.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: CommandKey::from_bytes(key_bytes),
                },
                "list_abilities",
                json!({ "limit": 1 }),
            )
            .await
            .expect("fill ability cursor quota")
            .structured_content;
        let cur = page["nextCursor"]
            .as_str()
            .expect("quota fill nextCursor")
            .to_owned();
        if oldest_active_cursor.is_none() {
            oldest_active_cursor = Some(cur);
        }
    }
    let oldest_active_cursor = oldest_active_cursor.expect("captured oldest active cursor");

    let unavail_boot = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC6, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                ]),
            },
            "start_session",
            json!({
                "task": "resume ProjectUnavailable session with >50 abilities",
                "session": { "id": gone_ep_id },
            }),
        )
        .await
        .expect("start_session on ProjectUnavailable episode must succeed")
        .structured_content;
    assert_eq!(
        unavail_boot["abilitiesTruncated"].as_bool(),
        Some(true),
        "pg={pg}: ProjectUnavailable start_session with >50 abilities must report abilitiesTruncated=true"
    );
    assert!(
        unavail_boot.get("abilitiesNextCursor").is_none(),
        "pg={pg}: ProjectUnavailable start_session must omit abilitiesNextCursor, got {:?}",
        unavail_boot.get("abilitiesNextCursor")
    );
    let survived_page = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xC6, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4,
                ]),
            },
            "list_abilities",
            json!({ "cursor": oldest_active_cursor, "limit": 1 }),
        )
        .await
        .expect("oldest active ability cursor must survive ProjectUnavailable start_session without eviction")
        .structured_content;
        assert_eq!(
            survived_page["items"].as_array().map(Vec::len),
            Some(1),
            "pg={pg}: oldest active cursor must still return its next page"
        );
    })
    .await;

    // 27. `edit_ability(muted: false)` (`MutePlanMode::MissingUnmute`) verifies
    //     `NoteSpaceAnchor`: (a) replaying a MissingUnmute plan after rotating
    //     the Space's `HistoryIncarnation` fails `HistoryIncarnationMismatch`,
    //     and (b) unmuting a purged muted ability on an archived Space (while
    //     retaining Control grant + mute row) fails closed `ResourceNotFound`.
    Box::pin(async {
        let created_ab1 = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xD7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "missing-unmute-replay-skill",
                "description": "Missing unmute incarnation test",
                "instructions": "Instructions",
                "scope": { "kind": "space" },
            }),
        )
        .await
        .expect("create ability 1")
        .structured_content;
    let ab1_ref = created_ab1["ref"].as_str().expect("ab1 ref").to_owned();
    let ab1_note_id = NoteId::parse(ab1_ref.rsplit(':').next().expect("ab1 note id suffix"))
        .expect("parse ab1 note id");
    fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xD7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                ]),
            },
            "edit_ability",
            json!({ "ref": ab1_ref, "muted": true }),
        )
        .await
        .expect("mute ab1");
    let created_ab2 = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xD7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "create_ability",
            json!({
                "kind": "skill",
                "name": "missing-unmute-archived-skill",
                "description": "Missing unmute archived Space test",
                "instructions": "Instructions",
                "scope": { "kind": "space" },
            }),
        )
        .await
        .expect("create ability 2")
        .structured_content;
    let ab2_ref = created_ab2["ref"].as_str().expect("ab2 ref").to_owned();
    let ab2_note_id = NoteId::parse(ab2_ref.rsplit(':').next().expect("ab2 note id suffix"))
        .expect("parse ab2 note id");
    fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([
                    0xD7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                ]),
            },
            "edit_ability",
            json!({ "ref": ab2_ref, "muted": true }),
        )
        .await
        .expect("mute ab2");
    let personal_space_id = fixture.personal_scope().await.scope().space_id.clone();
    let personal_space = fixture
        .canonical
        .read_space(&personal_space_id)
        .await
        .expect("read personal space");
    let purge_ctx = SpaceContext::new(
        ability_owner.auth().clone(),
        personal_space.scope.clone(),
        budget(),
    )
    .expect("purge SpaceContext");
    for (idx, nid) in [(3u8, ab1_note_id), (4u8, ab2_note_id)] {
        fixture
            .canonical
            .delete_note(
                purge_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal_space.scope.clone(),
                        actor: ability_owner.auth().principal().clone(),
                        key: CommandKey::from_bytes([
                            0xD7, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, idx,
                        ]),
                        hash: ContentDigest::from_bytes([0xD7 ^ idx; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: DeleteNote {
                        note: nid,
                        disposition: DeleteDisposition::Purge,
                    },
                },
            )
            .await
            .expect("purge muted ability note");
    }
    let missing_unmute_key = CommandKey::from_bytes([0xD8; 16]);
    let unmuted_ab1 = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: missing_unmute_key.clone(),
            },
            "edit_ability",
            json!({ "ref": ab1_ref, "muted": false }),
        )
        .await
        .expect(
            "MissingUnmute on active Space must unmute purged ability and journal NoteSpaceAnchor",
        );
    assert_eq!(unmuted_ab1.structured_content["muted"], json!(false));

    // Rotate the Space's HistoryIncarnation and replay the journaled MissingUnmute plan.
    let rotated_inc = HistoryIncarnation::from_bytes([0xDA; 16]);
    let latest_space = fixture
        .canonical
        .read_space(&personal_space_id)
        .await
        .expect("read space before restore_cursors");
    fixture
        .canonical
        .restore_cursors(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: budget(),
            },
            vec![notarium_core::receipt::ChangeCursor {
                scope: notarium_core::model::HistoryScope {
                    space_id: latest_space.scope.space_id.clone(),
                    incarnation: rotated_inc,
                },
                after: latest_space.last_seq,
            }],
        )
        .await
        .expect("rotate Space incarnation via restore_cursors");
    let replay_after_rotation = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: missing_unmute_key,
            },
            "edit_ability",
            json!({ "ref": ab1_ref, "muted": false }),
        )
        .await;
    assert!(
        matches!(
            replay_after_rotation,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
        ),
        "pg={pg}: replaying MissingUnmute after incarnation rotation must fail HistoryIncarnationMismatch via NoteSpaceAnchor, got {:?}",
        replay_after_rotation.err()
    );

    // Archive the Space in Canonical while keeping `ability_owner`'s pre-archive grant
    // and Control's mute row for `ab2_ref` intact, then verify `MissingUnmute` fails closed.
    let archived_rows = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE spaces SET lifecycle_state='archived' WHERE space_id='{}'",
            personal_space_id.as_str(),
        ))
        .await
        .expect("archive personal space in canonical");
    assert_eq!(archived_rows, 1);
    let archived_unmute = fixture
        .registry
        .call_tool(
            McpInvocationContext {
                account: ability_owner,
                target: EgressTarget::ExternalMcp,
                request_key: CommandKey::from_bytes([0xD9; 16]),
            },
            "edit_ability",
            json!({ "ref": ab2_ref, "muted": false }),
        )
        .await;
        assert!(
            matches!(
                archived_unmute,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "pg={pg}: MissingUnmute on archived Space must fail closed ResourceNotFound at NoteSpaceAnchor, got {:?}",
            archived_unmute.err()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_in_app_provider_live_revalidation_and_error_witness_hardening() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_in_app_provider_live_revalidation_and_error_witness_hardening(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_in_app_provider_live_revalidation_and_error_witness_hardening() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_in_app_provider_live_revalidation_and_error_witness_hardening(true)).await;
}

async fn exercise_in_app_provider_live_revalidation_and_error_witness_hardening(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "iap_reval_and_witness").await;
    let human = AccountContext::new(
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
    );
    let owner_id = human.auth().principal().clone();
    let personal = fixture.personal_scope().await;
    let personal_space_id = personal.scope().space_id.clone();

    // Seed a UserDoc note, a Skill note, and a user AgentMemory slot.
    let src_note = NoteId::from_bytes([0xE1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xE1; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: src_note.clone(),
                    parent: None,
                    slug: "alpha-title".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Alpha Unique Title\n\nBody.\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let skill_note = NoteId::from_bytes([0xE1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note_at(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xE2; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    folder_page: false,
                    note: skill_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".to_owned(),
                    },
                    class: DocClass::Skill,
                    slug: "primary-skill".into(),
                    carrier: "---\nkind: skill\nname: primary-skill\ndescription: Primary skill\n---\n# Body\n"
                        .into(),
                },
            },
        )
        .await
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 71, true, 1024,
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        74,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_space_id.clone(),
        },
        BTreeSet::from([
            DocClass::UserDoc,
            DocClass::AgentMemory,
            DocClass::Skill,
            DocClass::Profile,
        ]),
    )
    .await;

    let make_ctx = |auth: notarium_core::auth::EngineAuthContext, tag: u8| McpInvocationContext {
        account: AccountContext::new(auth, budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project: None,
        },
        request_key: CommandKey::from_bytes([0xE1, 9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    };

    let run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE1, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();

    // Create the user memory slot via remember_about_user.
    let mem_created = local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 1),
            "remember_about_user",
            json!({ "category": "preferences", "observation": "Prefers concise summaries." }),
        )
        .await
        .expect("initial remember_about_user must succeed");
    let mem_note_id = NoteId::parse(
        mem_created.structured_content["noteId"]
            .as_str()
            .expect("remember_about_user must return noteId"),
    )
    .unwrap();

    // 1. Direct link_many self-claimed authored wikilink (`toTitle` matches source title)
    //    returns Ok with item error `invalid_query` AND preserves NoteEgressWitness(source).
    let lm_self = local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 2),
            "link_many",
            json!({
                "links": [{
                    "from": src_note,
                    "relation": "references",
                    "toTitle": "Alpha Unique Title",
                }]
            }),
        )
        .await
        .expect("direct link_many self-claim must return structured per-item error");
    assert_eq!(lm_self.structured_content["results"][0]["ok"], json!(false));
    assert_eq!(
        lm_self.structured_content["results"][0]["error"],
        json!("validation_failed")
    );
    assert!(
        lm_self
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == src_note),
        "pg={pg}: self-claimed link_many must retain NoteEgressWitness(source), got {:?}",
        lm_self.egress
    );

    // 2. Direct remember_about_user with stale versionToken fails RevisionConflict
    //    AND records exact NoteEgressWitness(AgentMemory).
    let (mem_conflict_err, mem_conflict_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 3),
            "remember_about_user",
            json!({
                "category": "preferences",
                "observation": "Stale token probe",
                "versionToken": RevisionId::from_bytes([0xEE; 16]),
            }),
        )
        .await
        .err()
        .expect("stale versionToken on remember_about_user must fail RevisionConflict");
    assert!(matches!(
        mem_conflict_err,
        PortError::Domain(DomainError::RevisionConflict { .. })
    ));
    assert!(
        mem_conflict_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == mem_note_id && w.class == DocClass::AgentMemory),
        "pg={pg}: remember_about_user RevisionConflict must record AgentMemory NoteEgressWitness, got {mem_conflict_egress:?}"
    );

    // 3. Direct move_note on fixed_memory fails InvalidState AND records AgentMemory witness.
    let (move_mem_err, move_mem_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 4),
            "move_note",
            json!({ "ref": mem_note_id, "toFolder": "other" }),
        )
        .await
        .err()
        .expect("move_note on fixed memory slot must fail InvalidState");
    assert!(matches!(
        move_mem_err,
        PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::InvalidState
    ));
    assert!(
        move_mem_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == mem_note_id && w.class == DocClass::AgentMemory),
        "pg={pg}: move_note on fixed memory must record AgentMemory NoteEgressWitness, got {move_mem_egress:?}"
    );

    // 4. Direct edit_note on primary Skill fails AbilityWriteForbidden AND records Skill witness.
    let (skill_edit_err, skill_edit_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 5),
            "edit_note",
            json!({
                "ref": skill_note,
                "operation": "replace",
                "content": "# Blocked\n",
            }),
        )
        .await
        .err()
        .expect("direct edit_note on primary Skill must fail AbilityWriteForbidden");
    assert!(matches!(
        skill_edit_err,
        PortError::Domain(DomainError::AbilityWriteForbidden)
    ));
    assert!(
        skill_edit_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == skill_note && w.class == DocClass::Skill),
        "pg={pg}: direct edit_note on primary Skill must record Skill NoteEgressWitness, got {skill_edit_egress:?}"
    );

    // 4b. Direct rename_note with title "index" on a non-folder-page note fails
    //     InvalidPathComponent AND records exact NoteEgressWitness for src_note.
    let (rename_idx_err, rename_idx_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 6),
            "rename_note",
            json!({ "ref": src_note, "title": "index" }),
        )
        .await
        .err()
        .expect("direct rename_note to 'index' must fail InvalidPathComponent");
    assert!(matches!(
        rename_idx_err,
        PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::InvalidPathComponent
    ));
    assert!(
        rename_idx_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == src_note),
        "pg={pg}: rename_note(title='index') must record NoteEgressWitness(src_note), got {rename_idx_egress:?}"
    );

    // 4c. Direct rename_folder (case-only rename) on `.abilities` containing a Skill note
    //     fails AbilityWriteForbidden AND records Space-level skill_spaces witness.
    let (folder_ab_err, folder_ab_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 7),
            "rename_folder",
            json!({ "folder": ".abilities", "name": ".Abilities" }),
        )
        .await
        .err()
        .expect("rename_folder on .abilities containing Skill must fail AbilityWriteForbidden");
    assert!(
        matches!(
            folder_ab_err,
            PortError::Domain(DomainError::AbilityWriteForbidden)
        ),
        "pg={pg}: expected AbilityWriteForbidden on .abilities rename_folder, got {folder_ab_err:?}"
    );
    assert!(
        folder_ab_egress.skill_spaces.contains(&personal_space_id),
        "pg={pg}: rename_folder AbilityWriteForbidden must record skill_spaces witness, got {folder_ab_egress:?}"
    );

    // 4d. Per-note SpaceReadOnly (note inside a write-locked folder in a writable Space)
    //     records exact NoteEgressWitness for the rejected note.
    let locked_note = NoteId::from_bytes([0xE1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note_at(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xE4; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    folder_page: false,
                    note: locked_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: "locked-branch".to_owned(),
                    },
                    class: DocClass::UserDoc,
                    slug: "locked-note".into(),
                    carrier: "# Locked Note\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let locked_folder = fixture
        .canonical
        .resolve_folder_path(personal.clone(), None, "locked-branch".into())
        .await
        .unwrap()
        .expect("locked-branch folder");
    fixture
        .canonical
        .set_folder_write_lock(
            personal.clone(),
            locked_folder.reference.folder_id.clone(),
            true,
        )
        .await
        .unwrap();
    let (locked_ro_err, locked_ro_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 8),
            "edit_note",
            json!({
                "ref": locked_note,
                "operation": "replace",
                "content": "# Cannot edit\n",
            }),
        )
        .await
        .err()
        .expect("edit_note on note in write-locked folder must fail SpaceReadOnly");
    assert!(matches!(
        locked_ro_err,
        PortError::Domain(DomainError::SpaceReadOnly)
    ));
    assert!(
        locked_ro_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == locked_note),
        "pg={pg}: per-note SpaceReadOnly in writable Space must record NoteEgressWitness, got {locked_ro_egress:?}"
    );

    // 4d-folder: direct rename_folder on a write-locked folder in a writable Space
    //            fails SpaceReadOnly AND records exact FolderEgressWitness.
    let (folder_ro_err, folder_ro_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 10),
            "rename_folder",
            json!({ "folder": "locked-branch", "name": "locked-branch-2" }),
        )
        .await
        .err()
        .expect("rename_folder on write-locked folder must fail SpaceReadOnly");
    assert!(matches!(
        folder_ro_err,
        PortError::Domain(DomainError::SpaceReadOnly)
    ));
    assert!(
        folder_ro_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == locked_folder.reference.folder_id),
        "pg={pg}: folder write-lock SpaceReadOnly must record FolderEgressWitness, got {folder_ro_egress:?}"
    );

    // 4d-prod-write-classes: production AgentRun grants strip Skill and Profile
    // from `write_classes` (`{UserDoc, AgentMemory}`) while keeping them in
    // `read_classes`.
    //  (a) Folder containing `Skill` MUST still fail `AbilityWriteForbidden`
    //      with `skill_spaces` witness (never bare `SpaceReadOnly`).
    //  (b) Unlocked folder containing readable-but-unwritable `Profile` MUST
    //      collapse to `ResourceNotFound` with empty egress under InAppProvider.
    let mut prod_spaces = human.auth().spaces().clone();
    for grant in prod_spaces.values_mut() {
        grant
            .write_classes
            .retain(|c| matches!(c, DocClass::UserDoc | DocClass::AgentMemory));
    }
    let prod_run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            prod_spaces,
        )
        .unwrap();
    let (prod_skill_err, prod_skill_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(prod_run_auth.clone(), 20),
            "rename_folder",
            json!({ "folder": ".abilities", "name": ".Abilities" }),
        )
        .await
        .err()
        .expect("production AgentRun rename_folder on .abilities must fail AbilityWriteForbidden");
    assert!(
        matches!(
            prod_skill_err,
            PortError::Domain(DomainError::AbilityWriteForbidden)
        ),
        "pg={pg}: production AgentRun Skill subtree must fail AbilityWriteForbidden, got {prod_skill_err:?}"
    );
    assert!(
        prod_skill_egress.skill_spaces.contains(&personal_space_id),
        "pg={pg}: production AgentRun Skill subtree must emit skill_spaces witness, got {prod_skill_egress:?}"
    );
    let profile_note = NoteId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_note_at(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xEC; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    folder_page: false,
                    note: profile_note,
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: "profile-branch".to_owned(),
                    },
                    class: DocClass::Profile,
                    slug: "user-profile".into(),
                    carrier: "# User Profile\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let (prod_profile_err, prod_profile_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(prod_run_auth, 21),
            "rename_folder",
            json!({ "folder": "profile-branch", "name": "profile-branch-2" }),
        )
        .await
        .err()
        .expect("production AgentRun rename_folder on Profile subtree must collapse to ResourceNotFound");
    assert!(
        matches!(
            prod_profile_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: production AgentRun readable-but-unwritable Profile subtree must collapse to ResourceNotFound, got {prod_profile_err:?}"
    );
    assert!(
        prod_profile_egress.is_empty(),
        "pg={pg}: collapsed Profile subtree rejection must emit empty egress, got {prod_profile_egress:?}"
    );

    // 4d-proj-skill: project-pinned rename_folder hitting an active project Skill
    //                records exact NoteEgressWitness(Skill) with empty skill_spaces,
    //                while a trashed-only project Skill collapses to ResourceNotFound
    //                with empty egress.
    let personal_rec = fixture
        .canonical
        .read_space(&personal_space_id)
        .await
        .unwrap();
    let skill_proj_id = FolderId::from_bytes([0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: skill_proj_id.clone(),
            parent: None,
            slug: "skill-proj".into(),
            display_name: "Skill Proj".into(),
            is_project: true,
            project_slug: Some("skill-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let proj_skill_note = NoteId::from_bytes([0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_note_at(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xE8; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    folder_page: false,
                    note: proj_skill_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: Some(skill_proj_id.clone()),
                        suffix: ".abilities".to_owned(),
                    },
                    class: DocClass::Skill,
                    slug: "proj-skill".into(),
                    carrier: "---\nkind: skill\nname: proj-skill\ndescription: Project skill\n---\n# Body\n"
                        .into(),
                },
            },
        )
        .await
        .unwrap();
    let mut proj_pinned_spaces = human.auth().spaces().clone();
    proj_pinned_spaces
        .get_mut(&personal_space_id)
        .unwrap()
        .project_root = Some(skill_proj_id.clone());
    let proj_pinned_run = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            proj_pinned_spaces,
        )
        .unwrap();
    let (proj_skill_err, proj_skill_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(proj_pinned_run.clone(), 11),
            "rename_folder",
            json!({ "folder": ".abilities", "name": ".Abilities" }),
        )
        .await
        .err()
        .expect("project-pinned rename_folder on .abilities with active Skill must fail AbilityWriteForbidden");
    assert!(
        matches!(
            proj_skill_err,
            PortError::Domain(DomainError::AbilityWriteForbidden)
        ),
        "pg={pg}: expected AbilityWriteForbidden on active project Skill, got {proj_skill_err:?}"
    );
    assert!(
        proj_skill_egress.skill_spaces.is_empty()
            && proj_skill_egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == proj_skill_note && w.class == DocClass::Skill),
        "pg={pg}: project-pinned AbilityWriteForbidden must emit NoteEgressWitness(Skill) without skill_spaces, got {proj_skill_egress:?}"
    );
    // Sibling folder in the same project holding only a trashed Skill must NOT
    // borrow the unrelated active Skill from `.abilities` as a witness.
    let sibling_skill_note =
        NoteId::from_bytes([0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x16]);
    fixture
        .canonical
        .create_note_at(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x17,
                    ]),
                    hash: ContentDigest::from_bytes([0xE6; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    folder_page: false,
                    note: sibling_skill_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: Some(skill_proj_id.clone()),
                        suffix: "old-abilities".to_owned(),
                    },
                    class: DocClass::Skill,
                    slug: "old-skill".into(),
                    carrier:
                        "---\nkind: skill\nname: old-skill\ndescription: Old skill\n---\n# Old\n"
                            .into(),
                },
            },
        )
        .await
        .unwrap();
    fixture
        .canonical
        .delete_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x18,
                    ]),
                    hash: ContentDigest::from_bytes([0xE5; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::DeleteNote {
                    note: sibling_skill_note,
                    disposition: notarium_core::ports::DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let (sibling_trashed_err, sibling_trashed_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(proj_pinned_run.clone(), 90),
            "rename_folder",
            json!({ "folder": "old-abilities", "name": "Old Abilities" }),
        )
        .await
        .err()
        .expect("project-pinned rename_folder on sibling folder with only trashed Skill must collapse to ResourceNotFound");
    assert!(
        matches!(
            sibling_trashed_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: expected ResourceNotFound on sibling folder with trashed-only Skill even when another folder has active Skill, got {sibling_trashed_err:?}"
    );
    assert!(
        sibling_trashed_egress.is_empty(),
        "pg={pg}: sibling trashed-only Skill collapse must emit empty egress, got {sibling_trashed_egress:?}"
    );
    fixture
        .canonical
        .delete_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5,
                    ]),
                    hash: ContentDigest::from_bytes([0xE9; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::DeleteNote {
                    note: proj_skill_note.clone(),
                    disposition: notarium_core::ports::DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let (trashed_proj_skill_err, trashed_proj_skill_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(proj_pinned_run, 12),
            "rename_folder",
            json!({ "folder": ".abilities", "name": ".Abilities" }),
        )
        .await
        .err()
        .expect("project-pinned rename_folder with only trashed Skill must collapse to ResourceNotFound");
    assert!(
        matches!(
            trashed_proj_skill_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: expected ResourceNotFound on trashed-only project Skill, got {trashed_proj_skill_err:?}"
    );
    assert!(
        trashed_proj_skill_egress.is_empty(),
        "pg={pg}: trashed-only project Skill collapse must emit empty egress, got {trashed_proj_skill_egress:?}"
    );

    // 4d-create-replay: create_note replay with `links` after created note is
    //                   moved into a write-locked folder fails SpaceReadOnly,
    //                   records exact NoteEgressWitness(created_note), AND rolls
    //                   back the link-target NoteEgressWitness(src_note).
    let personal_space_slug = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.history.space_id == personal_space_id)
        .unwrap()
        .slug;
    let proj_handle = format!("{personal_space_slug}/skill-proj");
    let create_replay_args = json!({
        "project": proj_handle,
        "title": "Replay Locked Note",
        "body": "Initial body",
        "links": [{ "relation": "references", "to": src_note }],
    });
    let created_for_replay = local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 13),
            "create_note",
            create_replay_args.clone(),
        )
        .await
        .expect("initial create_note must succeed");
    let created_replay_note_id = NoteId::parse(
        created_for_replay.structured_content["noteId"]
            .as_str()
            .expect("create_note noteId"),
    )
    .unwrap();
    let proj_locked_sub = FolderId::from_bytes([0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: proj_locked_sub.clone(),
            parent: Some(skill_proj_id.clone()),
            slug: "locked-sub".into(),
            display_name: "Locked Sub".into(),
            is_project: false,
            project_slug: None,
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .move_note_to(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 7,
                    ]),
                    hash: ContentDigest::from_bytes([0xEA; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::MoveNoteTo {
                    note: created_replay_note_id.clone(),
                    destination: notarium_core::ports::NoteDestination::Existing(Some(
                        proj_locked_sub.clone(),
                    )),
                    slug: "replay-locked-note".into(),
                },
            },
        )
        .await
        .unwrap();
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), proj_locked_sub.clone(), true)
        .await
        .unwrap();
    let (create_replay_err, create_replay_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 13),
            "create_note",
            create_replay_args,
        )
        .await
        .err()
        .expect(
            "replayed create_note on note moved into write-locked folder must fail SpaceReadOnly",
        );
    assert!(
        matches!(
            create_replay_err,
            PortError::Domain(DomainError::SpaceReadOnly)
        ),
        "pg={pg}: expected SpaceReadOnly on locked create_note replay, got {create_replay_err:?}"
    );
    assert!(
        create_replay_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == created_replay_note_id)
            && !create_replay_egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == src_note),
        "pg={pg}: create_note replay SpaceReadOnly must record created note witness and roll back link target witness, got {create_replay_egress:?}"
    );

    // 4d-memory-lock: remember_about_project on write-locked project and
    //                 remember_about_user on write-locked Space root both fail
    //                 SpaceReadOnly AND emit exact FolderEgressWitness.
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), proj_locked_sub.clone(), false)
        .await
        .unwrap();
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), skill_proj_id.clone(), true)
        .await
        .unwrap();
    let (mem_proj_ro_err, mem_proj_ro_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 22),
            "remember_about_project",
            json!({
                "project": proj_handle,
                "category": "decisions",
                "observation": "Locked project memory probe",
            }),
        )
        .await
        .err()
        .expect("remember_about_project on write-locked project must fail SpaceReadOnly");
    assert!(matches!(
        mem_proj_ro_err,
        PortError::Domain(DomainError::SpaceReadOnly)
    ));
    assert!(
        mem_proj_ro_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == skill_proj_id),
        "pg={pg}: remember_about_project on locked project must emit FolderEgressWitness, got {mem_proj_ro_egress:?}"
    );
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), skill_proj_id.clone(), false)
        .await
        .unwrap();

    fixture
        .canonical
        .set_folder_write_lock(
            personal.clone(),
            locked_folder.reference.folder_id.clone(),
            false,
        )
        .await
        .unwrap();
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), personal_rec.root_folder_id.clone(), true)
        .await
        .unwrap();
    let (mem_user_ro_err, mem_user_ro_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 23),
            "remember_about_user",
            json!({
                "category": "preferences",
                "observation": "Locked root memory probe",
            }),
        )
        .await
        .err()
        .expect("remember_about_user on write-locked Space root must fail SpaceReadOnly");
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), personal_rec.root_folder_id.clone(), false)
        .await
        .unwrap();
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), proj_locked_sub.clone(), true)
        .await
        .unwrap();
    assert!(matches!(
        mem_user_ro_err,
        PortError::Domain(DomainError::SpaceReadOnly)
    ));
    assert!(
        mem_user_ro_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == personal_rec.root_folder_id),
        "pg={pg}: remember_about_user on locked root must emit FolderEgressWitness, got {mem_user_ro_egress:?}"
    );

    // 4d-blind-memory-conditional: blind InAppProvider (AgentMemory in
    //                              write_classes but NOT read_classes) issuing
    //                              a conditional append_memory MUST fail
    //                              ResourceNotFound (no RevisionConflict oracle).
    let blind_mem_iap = run_auth
        .for_in_app_provider(
            notarium_core::auth::InAppProviderScope {
                provider: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: personal_space_id.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc]),
            },
            std::collections::BTreeMap::from([(
                personal_space_id.clone(),
                notarium_core::auth::ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let mem_resolved = fixture
        .control
        .inspect_memory_target(
            human.clone(),
            MemoryTarget::User {
                owner: owner_id.clone(),
            },
            "preferences".into(),
        )
        .await
        .unwrap()
        .resolved;
    let blind_cond_err = fixture
        .canonical
        .append_memory(
            SpaceContext::new(blind_mem_iap, personal.scope().clone(), budget()).unwrap(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9,
                    ]),
                    hash: ContentDigest::from_bytes([0xED; 32]),
                },
                preconditions: Preconditions {
                    revision: Some(RevisionId::from_bytes([0xFE; 16])),
                    ..Preconditions::default()
                },
                input: notarium_core::ports::AppendMemory {
                    target: mem_resolved,
                    text: "conditional probe".into(),
                    summary: None,
                    mode: notarium_core::ports::MemoryWriteMode::CreateIfMissing,
                },
            },
        )
        .await
        .expect_err("blind InAppProvider conditional append_memory must fail ResourceNotFound");
    assert!(
        matches!(
            blind_cond_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: blind InAppProvider conditional append_memory must not leak RevisionConflict, got {blind_cond_err:?}"
    );

    // 4d-proposal-all-rejected-create-notes: tainted primary-Space create_notes
    //                                        proposal whose only draft targets a
    //                                        write-locked subfolder returns
    //                                        InvalidQuery AND preserves
    //                                        FolderEgressWitness(proj_locked_sub).
    let cn_thread = ChatThreadId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 10]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 11,
                    ]),
                    hash: ContentDigest::from_bytes([0xEE; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateChat {
                    thread: cn_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "All-rejected create_notes lock witness".into(),
                },
            },
        )
        .await
        .unwrap();
    let cn_run_id = AgentRunId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 12]);
    let cn_run = human
        .auth()
        .for_agent_run(
            cn_run_id.clone(),
            personal_space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    fixture
        .canonical
        .claim_active_run(
            SpaceContext::new(cn_run.clone(), personal.scope().clone(), budget()).unwrap(),
            notarium_core::ports::ClaimChatRun {
                thread: cn_thread.clone(),
                run: cn_run_id,
                expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    cn_run
        .taint()
        .mark_bits(notarium_core::auth::TAINT_EXTERNAL_SPACE);
    let cn_binding = notarium_agents::mcp::PersonalToolInvocation {
        source: personal.scope().clone(),
        thread: cn_thread,
        leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
        owner: human.clone(),
    };
    let (cn_err, cn_egress) = *local
        .registry
        .call_personal_tool_with_egress_for_test(
            make_ctx(cn_run.clone(), 24),
            cn_binding.clone(),
            "create_notes",
            json!({
                "project": proj_handle,
                "notes": [{
                    "title": "Blocked Proposal Draft",
                    "body": "Body",
                    "path": "locked-sub",
                }],
            }),
        )
        .await
        .err()
        .expect("all-rejected tainted create_notes proposal must fail InvalidQuery");
    assert!(
        matches!(
            cn_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "pg={pg}: expected InvalidQuery on all-rejected create_notes proposal, got {cn_err:?}"
    );
    assert!(
        cn_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == proj_locked_sub),
        "pg={pg}: all-rejected create_notes proposal on locked folder must preserve FolderEgressWitness, got {cn_egress:?}"
    );

    // 4d-path-conflict-and-cursor-and-pinned-memory:
    // (a) inspect_memory_target(User) under a read-only project-pinned grant returns ResourceNotFound;
    // (b) ControlService::list_projects rejects tampered ProjectCursor.inner with CursorStale;
    // (c) direct InAppProvider rename_project & create_note(folderPage) PathConflict emit witnesses;
    // (d) tainted move_note proposal cover PathConflict preserves source NoteEgressWitness + dest FolderEgressWitness.
    let mut viewer_pinned_spaces = human.auth().spaces().clone();
    if let Some(grant) = viewer_pinned_spaces.get_mut(&personal_space_id) {
        grant.role = notarium_core::auth::SpaceRole::Viewer;
        grant.write_classes.clear();
        grant.project_root = Some(skill_proj_id.clone());
    }
    let viewer_pinned_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x31]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            viewer_pinned_spaces,
        )
        .unwrap();
    let pinned_user_mem_err = fixture
        .control
        .inspect_memory_target(
            AccountContext::new(viewer_pinned_auth.clone(), budget()),
            MemoryTarget::User {
                owner: owner_id.clone(),
            },
            "preferences".into(),
        )
        .await
        .expect_err("project-pinned Viewer inspect_memory_target(User) must fail ResourceNotFound");
    assert!(
        matches!(
            pinned_user_mem_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: expected ResourceNotFound (not SpaceReadOnly) for project-pinned Viewer user memory, got {pinned_user_mem_err:?}"
    );
    // Parity check directly on CanonicalStore::inspect_memory_target (both User and
    // foreign Project targets must collapse to ResourceNotFound before SpaceReadOnly).
    let canonical_pinned_user_err = notarium_core::ports::ControlCatalogPort::inspect_memory_target(
        &fixture.canonical,
        AccountContext::new(viewer_pinned_auth.clone(), budget()),
        MemoryTarget::User {
            owner: owner_id.clone(),
        },
        "preferences".into(),
    )
    .await
    .expect_err("canonical project-pinned Viewer inspect_memory_target(User) must fail ResourceNotFound");
    assert!(
        matches!(
            canonical_pinned_user_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "pg={pg}: expected ResourceNotFound from CanonicalStore for project-pinned Viewer user memory, got {canonical_pinned_user_err:?}"
    );

    let second_proj_id =
        FolderId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x32]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: second_proj_id.clone(),
            parent: None,
            slug: "conflict-proj".into(),
            display_name: "Conflict Proj".into(),
            is_project: true,
            project_slug: Some("conflict-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let second_proj_handle = format!("{}/conflict-proj", personal_rec.slug);
    let foreign_proj_target = MemoryTarget::Project {
        folder: notarium_core::model::FolderRef {
            space_id: personal_space_id.clone(),
            folder_id: second_proj_id.clone(),
        },
    };
    // Viewer on a project-pinned Space targeting another project fails SpaceReadOnly
    // identically across ControlService and CanonicalStore (matching authorize_space_write).
    for (layer, err) in [
        (
            "control",
            fixture
                .control
                .inspect_memory_target(
                    AccountContext::new(viewer_pinned_auth.clone(), budget()),
                    foreign_proj_target.clone(),
                    "decisions".into(),
                )
                .await
                .expect_err("control project-pinned Viewer foreign project must fail"),
        ),
        (
            "canonical",
            notarium_core::ports::ControlCatalogPort::inspect_memory_target(
                &fixture.canonical,
                AccountContext::new(viewer_pinned_auth, budget()),
                foreign_proj_target.clone(),
                "decisions".into(),
            )
            .await
            .expect_err("canonical project-pinned Viewer foreign project must fail"),
        ),
    ] {
        assert!(
            matches!(err, PortError::Domain(DomainError::SpaceReadOnly)),
            "pg={pg} ({layer}): expected SpaceReadOnly for project-pinned Viewer foreign project memory, got {err:?}"
        );
    }
    // Writable project-pinned Owner targeting another project fails ResourceNotFound
    // identically across ControlService and CanonicalStore.
    let owner_pinned_auth = human
        .auth()
        .restrict_to_project(&notarium_core::model::FolderRef {
            space_id: personal_space_id.clone(),
            folder_id: skill_proj_id.clone(),
        })
        .unwrap();
    for (layer, err) in [
        (
            "control",
            fixture
                .control
                .inspect_memory_target(
                    AccountContext::new(owner_pinned_auth.clone(), budget()),
                    foreign_proj_target.clone(),
                    "decisions".into(),
                )
                .await
                .expect_err("control project-pinned Owner foreign project must fail"),
        ),
        (
            "canonical",
            notarium_core::ports::ControlCatalogPort::inspect_memory_target(
                &fixture.canonical,
                AccountContext::new(owner_pinned_auth, budget()),
                foreign_proj_target,
                "decisions".into(),
            )
            .await
            .expect_err("canonical project-pinned Owner foreign project must fail"),
        ),
    ] {
        assert!(
            matches!(err, PortError::Domain(DomainError::ResourceNotFound)),
            "pg={pg} ({layer}): expected ResourceNotFound for project-pinned Owner foreign project memory, got {err:?}"
        );
    }

    // ControlService::list_projects cursor binds `inner` into `scope`.
    let ctrl_page1 = fixture
        .control
        .list_projects(
            human.clone(),
            ProjectVisibility::ActiveOnly,
            ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    let raw_ctrl_cursor = ctrl_page1
        .continuation
        .clone()
        .expect("two projects must produce a ControlService::list_projects continuation cursor");
    let mut ctrl_cursor_json: serde_json::Value = serde_json::from_str(&raw_ctrl_cursor).unwrap();
    ctrl_cursor_json["inner"] = json!("dGFtcGVyZWQ");
    let tampered_ctrl_cursor = serde_json::to_string(&ctrl_cursor_json).unwrap();
    let tampered_ctrl_err = fixture
        .control
        .list_projects(
            human.clone(),
            ProjectVisibility::ActiveOnly,
            ControlPageRequest::new(1, Some(tampered_ctrl_cursor)).unwrap(),
        )
        .await
        .expect_err("tampered ControlService::list_projects cursor inner must fail CursorStale");
    assert!(
        matches!(
            tampered_ctrl_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::CursorStale
        ),
        "pg={pg}: expected CursorStale on tampered ProjectCursor inner, got {tampered_ctrl_err:?}"
    );

    // Direct InAppProvider rename_project PathConflict emits space_projects + folder witness.
    let (rp_err, rp_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x33),
            "rename_project",
            json!({
                "project": second_proj_handle,
                "slug": "skill-proj",
            }),
        )
        .await
        .err()
        .expect("rename_project slug collision must fail PathConflict");
    assert!(
        matches!(rp_err, PortError::Domain(DomainError::PathConflict { .. })),
        "pg={pg}: expected PathConflict on rename_project collision, got {rp_err:?}"
    );
    assert!(
        rp_egress.space_projects.contains(&personal_space_id)
            && rp_egress
                .folders
                .iter()
                .any(|f| f.reference.folder_id == second_proj_id),
        "pg={pg}: rename_project PathConflict must emit space_projects and folder witness, got {rp_egress:?}"
    );

    // Direct InAppProvider create_note(folderPage: true) cover PathConflict emits folder witness.
    let cover_created = local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x34),
            "create_note",
            json!({
                "project": second_proj_handle,
                "title": "Cover One",
                "body": "Initial cover",
                "folderPage": true,
            }),
        )
        .await
        .expect("first folderPage create_note must succeed");
    let cover_note_id = NoteId::parse(
        cover_created.structured_content["noteId"]
            .as_str()
            .expect("cover noteId"),
    )
    .unwrap();
    let (dup_cover_err, dup_cover_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x35),
            "create_note",
            json!({
                "project": second_proj_handle,
                "title": "Cover Two",
                "body": "Duplicate cover",
                "folderPage": true,
            }),
        )
        .await
        .err()
        .expect("duplicate folderPage create_note must fail PathConflict");
    assert!(
        matches!(
            dup_cover_err,
            PortError::Domain(DomainError::PathConflict { .. })
        ),
        "pg={pg}: expected PathConflict on duplicate cover create_note, got {dup_cover_err:?}"
    );
    assert!(
        dup_cover_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == second_proj_id),
        "pg={pg}: create_note cover PathConflict must emit FolderEgressWitness, got {dup_cover_egress:?}"
    );

    // Tainted InAppProvider move_note proposal cover PathConflict preserves BOTH source note and dest folder witness.
    fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x36,
                    ]),
                    hash: ContentDigest::from_bytes([0xEF; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: true,
                    note: NoteId::from_bytes([
                        0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x37,
                    ]),
                    parent: Some(skill_proj_id.clone()),
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Existing Skill Project Cover\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let (mv_err, mv_egress) = *local
        .registry
        .call_personal_tool_with_egress_for_test(
            make_ctx(cn_run.clone(), 0x38),
            cn_binding.clone(),
            "move_note",
            json!({
                "ref": cover_note_id,
                "toFolder": "skill-proj",
            }),
        )
        .await
        .err()
        .expect(
            "tainted move_note proposal onto folder with existing cover must fail PathConflict",
        );
    assert!(
        matches!(mv_err, PortError::Domain(DomainError::PathConflict { .. })),
        "pg={pg}: expected PathConflict on move_note proposal cover collision, got {mv_err:?}"
    );
    assert!(
        mv_egress
            .notes
            .iter()
            .any(|n| n.reference.note_id == cover_note_id)
            && mv_egress
                .folders
                .iter()
                .any(|f| f.reference.folder_id == skill_proj_id),
        "pg={pg}: move_note proposal PathConflict must preserve source NoteEgressWitness and dest FolderEgressWitness, got {mv_egress:?}"
    );

    // 4d-error-egress:
    // (a) move_folder(folder="x", toFolder="x") InvalidState emits FolderEgressWitness(x);
    // (b) rename_folder PathConflict emits BOTH parent and renamed folder FolderEgressWitness;
    // (c) rename_note PathConflict emits BOTH source NoteEgressWitness and parent FolderEgressWitness;
    // (d) direct remember_about_project PathConflict on pre-existing `memory-<cat>` emits FolderEgressWitness.
    let sub_a_id = FolderId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x39]);
    let sub_b_id = FolderId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3A]);
    for (fid, slug) in [(&sub_a_id, "sub-a"), (&sub_b_id, "sub-b")] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: personal.scope().clone(),
                active_epoch: personal_rec.active_epoch,
                folder_id: fid.clone(),
                parent: Some(second_proj_id.clone()),
                slug: slug.into(),
                display_name: slug.into(),
                is_project: false,
                project_slug: None,
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let (self_move_err, self_move_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x3B),
            "move_folder",
            json!({
                "project": second_proj_handle,
                "folder": "sub-a",
                "toFolder": "sub-a",
            }),
        )
        .await
        .err()
        .expect("move_folder into itself must fail InvalidState");
    assert!(
        matches!(
            self_move_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "pg={pg}: expected InvalidState on self-move, got {self_move_err:?}"
    );
    assert!(
        self_move_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == sub_a_id),
        "pg={pg}: move_folder InvalidState must emit FolderEgressWitness(sub-a), got {self_move_egress:?}"
    );
    let (rf_err, rf_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x3C),
            "rename_folder",
            json!({
                "project": second_proj_handle,
                "folder": "sub-a",
                "name": "sub-b",
            }),
        )
        .await
        .err()
        .expect("rename_folder onto existing sibling must fail PathConflict");
    assert!(
        matches!(rf_err, PortError::Domain(DomainError::PathConflict { .. })),
        "pg={pg}: expected PathConflict on rename_folder collision, got {rf_err:?}"
    );
    assert!(
        rf_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == sub_a_id)
            && rf_egress
                .folders
                .iter()
                .any(|f| f.reference.folder_id == second_proj_id),
        "pg={pg}: rename_folder PathConflict must witness both renamed folder and parent folder, got {rf_egress:?}"
    );
    let rn_a = NoteId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3D]);
    let rn_b = NoteId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3E]);
    let mem_collide = NoteId::from_bytes([0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3F]);
    for (nid, parent, slug, title, key_byte) in [
        (&rn_a, &sub_a_id, "note-a", "Note A", 0x41u8),
        (&rn_b, &sub_a_id, "note-b", "Note B", 0x42u8),
        (
            &mem_collide,
            &second_proj_id,
            "memory-blockedcat",
            "Blocking Memory Slug",
            0x43u8,
        ),
    ] {
        fixture
            .canonical
            .create_note(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, key_byte,
                        ]),
                        hash: ContentDigest::from_bytes([key_byte; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: nid.clone(),
                        parent: Some(parent.clone()),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: format!("# {title}\n"),
                    },
                },
            )
            .await
            .unwrap();
    }
    let (rn_err, rn_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x44),
            "rename_note",
            json!({
                "ref": rn_a,
                "title": "Note B",
            }),
        )
        .await
        .err()
        .expect("rename_note colliding with sibling must fail PathConflict");
    assert!(
        matches!(rn_err, PortError::Domain(DomainError::PathConflict { .. })),
        "pg={pg}: expected PathConflict on rename_note collision, got {rn_err:?}"
    );
    assert!(
        rn_egress.notes.iter().any(|n| n.reference.note_id == rn_a)
            && rn_egress
                .folders
                .iter()
                .any(|f| f.reference.folder_id == sub_a_id),
        "pg={pg}: rename_note PathConflict must witness both source note and parent folder, got {rn_egress:?}"
    );
    let (mem_pc_err, mem_pc_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x45),
            "remember_about_project",
            json!({
                "project": second_proj_handle,
                "category": "blockedcat",
                "observation": "collides with existing note slug",
            }),
        )
        .await
        .err()
        .expect("remember_about_project colliding with existing memory-<cat> note must fail PathConflict");
    assert!(
        matches!(
            mem_pc_err,
            PortError::Domain(DomainError::PathConflict { .. })
        ),
        "pg={pg}: expected PathConflict on remember_about_project slug collision, got {mem_pc_err:?}"
    );
    assert!(
        mem_pc_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == second_proj_id),
        "pg={pg}: remember_about_project PathConflict must emit FolderEgressWitness(project), got {mem_pc_egress:?}"
    );

    // 4e. Secret-content-only run calling proposal `link_many` into a consented foreign
    //     Shared Space must stage and commit `TAINT_EXTERNAL_SPACE` (`has_external_read()`).
    let shared_space_card = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 75).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xE1, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                    kind: SpaceKind::Shared,
                    name: "Foreign Reval Shared".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let shared_space_id = shared_space_card.history.space_id.clone();
    let human = AccountContext::new(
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
    );
    let shared_scope = SpaceContext::new(
        human.auth().clone(),
        shared_space_card.history.clone(),
        budget(),
    )
    .unwrap();
    let foreign_note = NoteId::from_bytes([0xE1, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_note(
            shared_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared_scope.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                    ]),
                    hash: ContentDigest::from_bytes([0xE5; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    folder_page: false,
                    note: foreign_note.clone(),
                    parent: None,
                    slug: "foreign-note".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Foreign Note\n".into(),
                },
            },
        )
        .await
        .unwrap();
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        76,
        ProviderAttachmentTarget::Space(shared_space_id.clone()),
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        77,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: shared_space_id.clone(),
        },
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    )
    .await;
    let secret_thread =
        ChatThreadId::from_bytes([0xE1, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                    ]),
                    hash: ContentDigest::from_bytes([0xE6; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateChat {
                    thread: secret_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner_id.clone(),
                    project_folder: None,
                    title: "Secret link_many foreign taint".into(),
                },
            },
        )
        .await
        .unwrap();
    let secret_run_id = AgentRunId::from_bytes([0xE1, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
    let secret_run = human
        .auth()
        .for_agent_run(
            secret_run_id.clone(),
            personal_space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();
    fixture
        .canonical
        .claim_active_run(
            SpaceContext::new(secret_run.clone(), personal.scope().clone(), budget()).unwrap(),
            notarium_core::ports::ClaimChatRun {
                thread: secret_thread.clone(),
                run: secret_run_id,
                expected_leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
                previous_run: None,
            },
        )
        .await
        .unwrap();
    secret_run
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    assert!(
        !secret_run.taint().has_external_read(),
        "pg={pg}: secret-only run must start without TAINT_EXTERNAL_SPACE"
    );
    let secret_binding = notarium_agents::mcp::PersonalToolInvocation {
        source: personal.scope().clone(),
        thread: secret_thread,
        leaf: notarium_core::ids::ThreadEntrySeq::ZERO,
        owner: human.clone(),
    };
    let lm_foreign = local
        .registry
        .call_personal_tool_with_egress_for_test(
            make_ctx(secret_run.clone(), 9),
            secret_binding,
            "link_many",
            json!({
                "links": [{
                    "from": foreign_note,
                    "relation": "references",
                    "toTitle": "External Target",
                }]
            }),
        )
        .await
        .expect(
            "secret-only run link_many into consented foreign Space must return proposal draft",
        );
    assert_eq!(
        lm_foreign.structured_content["outcome"],
        json!("approvalRequired")
    );
    assert!(
        secret_run.taint().has_external_read(),
        "pg={pg}: secret-only link_many proposal targeting foreign Space must set TAINT_EXTERNAL_SPACE"
    );

    // 5. Live InAppProvider consent revocation in ControlService::revalidate_inner:
    //    build a stale InAppProvider EngineAuthContext carrying AgentMemory consent,
    //    verify inspect_memory_target exposes revision while consent is active, then
    //    revoke AgentMemory consent and confirm the same stale auth sees revision: None
    //    and revalidate_auth strips AgentMemory from read_classes.
    let stale_iap_auth = run_auth
        .for_in_app_provider(
            notarium_core::auth::InAppProviderScope {
                provider: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: personal_space_id.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([
                    DocClass::UserDoc,
                    DocClass::AgentMemory,
                    DocClass::Skill,
                ]),
            },
            std::collections::BTreeMap::from([(
                personal_space_id.clone(),
                notarium_core::auth::ProviderSpaceGrant {
                    read_classes: BTreeSet::from([
                        DocClass::UserDoc,
                        DocClass::AgentMemory,
                        DocClass::Skill,
                    ]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let before_snap = fixture
        .control
        .inspect_memory_target(
            AccountContext::new(stale_iap_auth.clone(), budget()),
            MemoryTarget::User {
                owner: owner_id.clone(),
            },
            "preferences".into(),
        )
        .await
        .expect("inspect_memory_target must succeed before revocation");
    assert!(
        before_snap.revision.is_some(),
        "pg={pg}: inspect_memory_target must expose live revision while AgentMemory consent is active"
    );

    // Narrow Personal attachment in-place to UserDoc-only consent (revoking AgentMemory).
    let personal_att = local
        .provider
        .list_attachments(
            human.clone(),
            local.resource.id.clone(),
            ControlPageRequest::new(100, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|att| {
            att.target
                == ProviderAttachmentTarget::Personal {
                    owner: owner_id.clone(),
                    space: personal_space_id.clone(),
                }
        })
        .expect("personal attachment");
    local
        .provider
        .request_attachment(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 88).await,
                input: RequestProviderAttachment {
                    id: personal_att.id,
                    expected: Some(personal_att.revision),
                    resource: local.resource.id.clone(),
                    resource_consent_epoch: local.resource.consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: personal_space_id.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();

    let after_snap = fixture
        .control
        .inspect_memory_target(
            AccountContext::new(stale_iap_auth.clone(), budget()),
            MemoryTarget::User {
                owner: owner_id.clone(),
            },
            "preferences".into(),
        )
        .await
        .expect(
            "inspect_memory_target must succeed in blind mode after AgentMemory consent revocation",
        );
    assert!(
        after_snap.revision.is_none(),
        "pg={pg}: stale InAppProvider auth must see revision=None after AgentMemory consent revocation, got {:?}",
        after_snap.revision
    );

    let plane = notarium_control::service::ControlPlane::new(local.provider.clone());
    let revalidated = notarium_core::ports::ControlPort::revalidate_auth(
        &plane,
        AccountContext::new(stale_iap_auth.clone(), budget()),
    )
    .await
    .expect("revalidate_auth must succeed with narrowed live provider consent");
    let reval_grant = revalidated
        .spaces()
        .get(&personal_space_id)
        .expect("personal space grant after revalidation");
    assert!(
        !reval_grant.read_classes.contains(&DocClass::AgentMemory)
            && reval_grant.read_classes.contains(&DocClass::UserDoc),
        "pg={pg}: revalidate_auth must strip revoked AgentMemory consent from read_classes, got {:?}",
        reval_grant.read_classes
    );

    // 5b. Secondary-only narrowed auth (`!has_primary_in_auth` via `restrict_to_space`)
    //     must intersect `iap.primary_classes` against live primary consent and fail
    //     closed with Provider(Unavailable) when live primary consent becomes disjoint.
    let stale_multi_iap = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE1, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            notarium_core::auth::InAppProviderScope {
                provider: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: personal_space_id.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
            },
            std::collections::BTreeMap::from([
                (
                    personal_space_id.clone(),
                    notarium_core::auth::ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
                        project_root: None,
                    },
                ),
                (
                    shared_space_id.clone(),
                    notarium_core::auth::ProviderSpaceGrant {
                        read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                        project_root: None,
                    },
                ),
            ]),
        )
        .unwrap();
    let sec_only_iap = stale_multi_iap
        .restrict_to_space(&shared_space_id)
        .expect("restrict_to_space on consented secondary Shared Space");
    let sec_reval = notarium_core::ports::ControlPort::revalidate_auth(
        &plane,
        AccountContext::new(sec_only_iap.clone(), budget()),
    )
    .await
    .expect("secondary-only revalidate_auth must succeed when UserDoc overlaps live primary");
    let sec_iap = sec_reval
        .in_app_provider()
        .expect("revalidated secondary-only auth retains InAppProviderScope");
    assert_eq!(
        sec_iap.primary_classes,
        BTreeSet::from([DocClass::UserDoc]),
        "pg={pg}: secondary-only revalidate_auth must narrow primary_classes to live intersection"
    );
    let sec_dedup = notarium_core::ports::ControlPort::lookup_mcp_dedup(
        &plane,
        AccountContext::new(sec_only_iap.clone(), budget()),
        notarium_core::ports::McpDedupKey {
            actor: AgentRunId::from_bytes([0xE1, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
                .to_string(),
            request_key: CommandKey::from_bytes([
                0xE1, 7, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
            ]),
            request_hash: ContentDigest::from_bytes([0xE7; 32]),
            operation: "probe".into(),
            caller: None,
        },
    )
    .await
    .expect("pg/sqlite: PrimaryOnly lookup_mcp_dedup must succeed for secondary-only InAppProvider auth");
    assert!(sec_dedup.is_none());
    fixture
        .control
        .begin_agent_call(
            AccountContext::new(sec_only_iap.clone(), budget()),
            notarium_core::ports::BeginAgentCall {
                call: RequestId::from_bytes([0xE1, 7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
                request: RequestId::from_bytes([0xE1, 7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
                episode: None,
                operation: notarium_core::ports::AgentOperation::Search,
                transport: notarium_core::ports::AgentTransport::Internal,
                effect: notarium_core::ports::AgentEffect::Read,
                input_bytes: 0,
            },
        )
        .await
        .expect("pg/sqlite: PrimaryOnly begin_agent_call(episode=None) must succeed for secondary-only InAppProvider auth");

    // Swap live Personal attachment to Skill-only (disjoint from sec_only_iap.primary_classes).
    let personal_att2 = local
        .provider
        .list_attachments(
            human.clone(),
            local.resource.id.clone(),
            ControlPageRequest::new(100, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|att| {
            att.target
                == ProviderAttachmentTarget::Personal {
                    owner: owner_id.clone(),
                    space: personal_space_id.clone(),
                }
        })
        .expect("personal attachment");
    local
        .provider
        .request_attachment(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 91).await,
                input: RequestProviderAttachment {
                    id: personal_att2.id,
                    expected: Some(personal_att2.revision),
                    resource: local.resource.id.clone(),
                    resource_consent_epoch: local.resource.consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: personal_space_id.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::Skill]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let sec_disjoint_err = notarium_core::ports::ControlPort::revalidate_auth(
        &plane,
        AccountContext::new(sec_only_iap, budget()),
    )
    .await
    .expect_err("secondary-only revalidate_auth must fail closed on disjoint primary classes");
    assert!(
        matches!(
            sec_disjoint_err,
            PortError::Domain(DomainError::Provider {
                error: notarium_core::ports::ProviderErrorCode::Unavailable
            })
        ),
        "pg={pg}: disjoint live primary classes on secondary-only auth must fail Provider(Unavailable), got {sec_disjoint_err:?}"
    );

    // Root-project Personal Space with write-locked root: `remember_about_user`
    // SpaceReadOnly must record a Space-wide `space_metadata` witness (not only a
    // project-scoped `FolderEgressWitness(root)`), so narrowing consent to
    // `project_only = Some(root)` cannot bypass `admit_provider_egress`.
    let personal_att_reset = local
        .provider
        .list_attachments(
            human.clone(),
            local.resource.id.clone(),
            ControlPageRequest::new(100, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|att| {
            att.target
                == ProviderAttachmentTarget::Personal {
                    owner: owner_id.clone(),
                    space: personal_space_id.clone(),
                }
        })
        .expect("personal attachment");
    local
        .provider
        .request_attachment(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 92).await,
                input: RequestProviderAttachment {
                    id: personal_att_reset.id,
                    expected: Some(personal_att_reset.revision),
                    resource: local.resource.id.clone(),
                    resource_consent_epoch: local.resource.consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: personal_space_id.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([
                            DocClass::UserDoc,
                            DocClass::AgentMemory,
                            DocClass::Skill,
                        ]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    // Unlock `proj_locked_sub` from the earlier move_note test so marking the
    // Space root as a root project can pass subtree write-lock authorization.
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), proj_locked_sub.clone(), false)
        .await
        .unwrap();
    let root_folder_id = personal_rec.root_folder_id.clone();
    let root_snap = fixture
        .canonical
        .resolve_folder_path(personal.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    let root_marked = fixture
        .canonical
        .mark_project(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE1, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x46,
                    ]),
                    hash: ContentDigest::from_bytes([0x46; 32]),
                },
                preconditions: Preconditions {
                    revision: Some(root_snap.revision),
                    ..Preconditions::default()
                },
                input: notarium_core::ports::MarkProject {
                    folder: root_folder_id.clone(),
                    project_slug: "root-home".into(),
                    display_name: Some("Root Home".into()),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let _ = root_marked;
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), root_folder_id.clone(), true)
        .await
        .unwrap();
    let (user_mem_ro_err, user_mem_ro_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x48),
            "remember_about_user",
            json!({
                "category": "rootlock",
                "observation": "blocked by locked root project",
            }),
        )
        .await
        .err()
        .expect("remember_about_user on write-locked root project must fail SpaceReadOnly");
    assert!(
        matches!(
            user_mem_ro_err,
            PortError::Domain(DomainError::SpaceReadOnly)
        ),
        "pg={pg}: expected SpaceReadOnly on locked root remember_about_user, got {user_mem_ro_err:?}"
    );
    assert!(
        user_mem_ro_egress
            .space_metadata
            .contains(&personal_space_id),
        "pg={pg}: root-project remember_about_user SpaceReadOnly must record Space-wide space_metadata witness, got {user_mem_ro_egress:?}"
    );

    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_root_and_nested_witness_and_parity_regressions() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_root_and_nested_witness_and_parity_regressions(
        false,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_root_and_nested_witness_and_parity_regressions() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(exercise_root_and_nested_witness_and_parity_regressions(
        true,
    ))
    .await;
}

async fn exercise_root_and_nested_witness_and_parity_regressions(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "root_nested_witness_parity").await;
    let human = AccountContext::new(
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
    );
    let owner_id = human.auth().principal().clone();
    let personal = fixture.personal_scope().await;
    let personal_space_id = personal.scope().space_id.clone();
    let personal_rec = fixture
        .canonical
        .read_space(&personal_space_id)
        .await
        .unwrap();
    let root_folder_id = personal_rec.root_folder_id.clone();

    let second_proj_id =
        FolderId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x32]);
    let sub_a_id = FolderId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x39]);
    let sub_b_id = FolderId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3A]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: second_proj_id.clone(),
            parent: Some(root_folder_id.clone()),
            slug: "conflict-proj".into(),
            display_name: "Conflict Proj".into(),
            is_project: true,
            project_slug: Some("conflict-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    for (fid, slug) in [(&sub_a_id, "sub-a"), (&sub_b_id, "sub-b")] {
        fixture
            .canonical
            .create_folder(CreateFolderSpec {
                scope: personal.scope().clone(),
                active_epoch: personal_rec.active_epoch,
                folder_id: fid.clone(),
                parent: Some(second_proj_id.clone()),
                slug: slug.into(),
                display_name: slug.into(),
                is_project: false,
                project_slug: None,
                actor: owner_id.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let rn_a = NoteId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3D]);
    let rn_b = NoteId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x3E]);
    for (nid, slug, title, key_b) in [
        (&rn_a, "note-a", "Note A", 0x41u8),
        (&rn_b, "note-b", "Note B", 0x42u8),
    ] {
        fixture
            .canonical
            .create_note(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: owner_id.clone(),
                        key: CommandKey::from_bytes([
                            0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, key_b,
                        ]),
                        hash: ContentDigest::from_bytes([key_b; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        folder_page: false,
                        note: nid.clone(),
                        parent: Some(sub_a_id.clone()),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: format!("# {title}\n\nBody.\n"),
                    },
                },
            )
            .await
            .unwrap();
    }
    let root_snap = fixture
        .canonical
        .resolve_folder_path(personal.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    fixture
        .canonical
        .mark_project(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: owner_id.clone(),
                    key: CommandKey::from_bytes([
                        0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x46,
                    ]),
                    hash: ContentDigest::from_bytes([0x46; 32]),
                },
                preconditions: Preconditions {
                    revision: Some(root_snap.revision),
                    ..Preconditions::default()
                },
                input: notarium_core::ports::MarkProject {
                    folder: root_folder_id.clone(),
                    project_slug: "root-home".into(),
                    display_name: Some("Root Home".into()),
                },
            },
        )
        .await
        .unwrap();

    let personal_space_slug = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.history.space_id == personal_space_id)
        .unwrap()
        .slug;
    let second_proj_handle = format!("{personal_space_slug}/conflict-proj");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = super::runtime_ability_cases::loopback_provider_with_output(
        &fixture, &human, &listener, 71, true, 1024,
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &human,
        &local,
        74,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: personal_space_id.clone(),
        },
        BTreeSet::from([
            DocClass::UserDoc,
            DocClass::AgentMemory,
            DocClass::Skill,
            DocClass::Profile,
        ]),
    )
    .await;

    let make_ctx = |auth: notarium_core::auth::EngineAuthContext, tag: u8| McpInvocationContext {
        account: AccountContext::new(auth, budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project: None,
        },
        request_key: CommandKey::from_bytes([0xE2, 9, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    };

    let run_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE2, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            human.auth().spaces().clone(),
        )
        .unwrap();

    // (a) `delete_note` on Space-level AgentMemory in a root-project Space emits `space_metadata` witness.
    let root_mem_res = local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x49),
            "remember_about_user",
            json!({
                "category": "root-del",
                "observation": "Space-level memory in root-project Space",
            }),
        )
        .await
        .expect("remember_about_user must succeed");
    let root_mem_note_id = root_mem_res.structured_content["noteId"]
        .as_str()
        .expect("memory noteId")
        .to_owned();
    let del_root_mem = local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x4A),
            "delete_note",
            json!({ "ref": root_mem_note_id }),
        )
        .await
        .expect("delete_note on Space-level AgentMemory must succeed");
    assert!(
        del_root_mem
            .egress
            .space_metadata
            .contains(&personal_space_id),
        "pg={pg}: delete_note on Space-level AgentMemory in root-project Space must record space_metadata witness, got {:?}",
        del_root_mem.egress
    );

    // (b) `UserDoc`-only Editor grant (lacking `AgentMemory` in read & write classes):
    //     both ControlService and CanonicalStore `inspect_memory_target` return ResourceNotFound.
    let mut userdoc_only_spaces = human.auth().spaces().clone();
    if let Some(grant) = userdoc_only_spaces.get_mut(&personal_space_id) {
        grant.role = notarium_core::auth::SpaceRole::Editor;
        grant.read_classes = BTreeSet::from([DocClass::UserDoc]);
        grant.write_classes = BTreeSet::from([DocClass::UserDoc]);
        grant.project_root = None;
    }
    let userdoc_only_auth = human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x4B]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            userdoc_only_spaces,
        )
        .unwrap();
    for target in [
        MemoryTarget::User {
            owner: owner_id.clone(),
        },
        MemoryTarget::Project {
            folder: notarium_core::model::FolderRef {
                space_id: personal_space_id.clone(),
                folder_id: second_proj_id.clone(),
            },
        },
    ] {
        let ctrl_err = fixture
            .control
            .inspect_memory_target(
                AccountContext::new(userdoc_only_auth.clone(), budget()),
                target.clone(),
                "parity-cat".into(),
            )
            .await
            .expect_err("UserDoc-only grant must not access AgentMemory in Control");
        let can_err = notarium_core::ports::ControlCatalogPort::inspect_memory_target(
            &fixture.canonical,
            AccountContext::new(userdoc_only_auth.clone(), budget()),
            target,
            "parity-cat".into(),
        )
        .await
        .expect_err("UserDoc-only grant must not access AgentMemory in Canonical");
        assert_eq!(ctrl_err, PortError::Domain(DomainError::ResourceNotFound));
        assert_eq!(can_err, PortError::Domain(DomainError::ResourceNotFound));
    }

    // (c) `move_folder` SpaceReadOnly (locked destination) emits BOTH source AND destination
    //     `FolderEgressWitness`; `rename_project` `InvalidPathComponent` emits project witness;
    //     `rename_folder` `SpaceReadOnly` on a folder containing a locked nested project under
    //     Space-wide consent emits `space_projects` witness.
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), sub_b_id.clone(), true)
        .await
        .unwrap();
    let (mf_ro_err, mf_ro_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x4C),
            "move_folder",
            json!({
                "project": second_proj_handle,
                "folder": "sub-a",
                "toFolder": "sub-b",
            }),
        )
        .await
        .err()
        .expect("move_folder into write-locked destination must fail SpaceReadOnly");
    assert_eq!(mf_ro_err, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(
        mf_ro_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == sub_a_id)
            && mf_ro_egress
                .folders
                .iter()
                .any(|f| f.reference.folder_id == sub_b_id),
        "pg={pg}: move_folder SpaceReadOnly must witness both source and destination folders, got {mf_ro_egress:?}"
    );
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), sub_b_id.clone(), false)
        .await
        .unwrap();

    let (rp_inv_err, rp_inv_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x4D),
            "rename_project",
            json!({
                "project": second_proj_handle,
                "slug": "con",
            }),
        )
        .await
        .err()
        .expect("rename_project with Windows-reserved slug on coupled project must fail InvalidPathComponent");
    assert!(matches!(
        rp_inv_err,
        PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
            if matches!(
                diagnostic.reason,
                ValidationReason::InvalidPathComponent | ValidationReason::InvalidRange
            )
    ));
    assert!(
        rp_inv_egress
            .folders
            .iter()
            .any(|f| f.reference.folder_id == second_proj_id),
        "pg={pg}: rename_project invalid slug must witness project folder, got {rp_inv_egress:?}"
    );

    let outer_holder_id =
        FolderId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x4E]);
    let nested_locked_proj_id =
        FolderId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x4F]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: outer_holder_id.clone(),
            parent: Some(root_folder_id.clone()),
            slug: "outer-holder".into(),
            display_name: "Outer Holder".into(),
            is_project: false,
            project_slug: None,
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: nested_locked_proj_id.clone(),
            parent: Some(outer_holder_id.clone()),
            slug: "inner-proj".into(),
            display_name: "Inner Proj".into(),
            is_project: true,
            project_slug: Some("inner-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), nested_locked_proj_id.clone(), true)
        .await
        .unwrap();
    let (nested_ro_err, nested_ro_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x50),
            "rename_folder",
            json!({
                "folder": "outer-holder",
                "name": "outer-holder-2",
            }),
        )
        .await
        .err()
        .expect("rename_folder over locked nested project must fail SpaceReadOnly");
    assert_eq!(nested_ro_err, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(
        nested_ro_egress.space_projects.contains(&personal_space_id),
        "pg={pg}: rename_folder SpaceReadOnly over nested project under Space-wide consent must witness space_projects, got {nested_ro_egress:?}"
    );
    fixture
        .canonical
        .set_folder_write_lock(personal.clone(), nested_locked_proj_id, false)
        .await
        .unwrap();

    // (d) `move_note` InvalidPathComponent (reserved `.notarium` at root) records BOTH source
    //     `NoteEgressWitness` and anchor `FolderEgressWitness`; `create_note` InvalidPathComponent
    //     records anchor `FolderEgressWitness`.
    let (mn_inv_err, mn_inv_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x51),
            "move_note",
            json!({
                "ref": rn_a,
                "toFolder": ".notarium/blocked",
            }),
        )
        .await
        .err()
        .expect("move_note to .notarium/blocked must fail InvalidPathComponent");
    assert!(matches!(
        mn_inv_err,
        PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::InvalidPathComponent
    ));
    assert!(
        mn_inv_egress
            .notes
            .iter()
            .any(|n| n.reference.note_id == rn_a)
            && mn_inv_egress
                .folders
                .iter()
                .any(|f| f.reference.folder_id == root_folder_id),
        "pg={pg}: move_note InvalidPathComponent must emit both source NoteEgressWitness and anchor FolderEgressWitness, got {mn_inv_egress:?}"
    );

    let deep_path = (0..notarium_core::model::MAX_FOLDER_DEPTH)
        .map(|i| format!("d{i}"))
        .collect::<Vec<_>>()
        .join("/");
    let (cn_inv_err, cn_inv_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x52),
            "create_note",
            json!({
                "project": second_proj_handle,
                "title": "Bad Depth",
                "body": "Body",
                "path": deep_path,
            }),
        )
        .await
        .err()
        .expect("create_note exceeding MAX_FOLDER_DEPTH must fail InvalidPathComponent");
    assert!(matches!(
        cn_inv_err,
        PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
            if diagnostic.reason == ValidationReason::InvalidPathComponent
    ));
    assert!(
        !cn_inv_egress.folders.is_empty(),
        "pg={pg}: create_note depth InvalidPathComponent must emit anchor FolderEgressWitness, got {cn_inv_egress:?}"
    );

    // (e) `link_many` batch where item 0 succeeds on `rn_a` and item 1 fails self-link on the
    //     SAME `rn_a` preserves witnesses cleanly across both items without cross-item rollback wipe.
    let lm_res = local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(run_auth.clone(), 0x53),
            "link_many",
            json!({
                "links": [
                    { "from": rn_a, "relation": "references", "to": rn_b },
                    { "from": rn_a, "relation": "references", "to": rn_a },
                ],
            }),
        )
        .await
        .expect("link_many partial batch must succeed");
    assert_eq!(lm_res.structured_content["results"][0]["ok"], json!(true));
    assert_eq!(lm_res.structured_content["results"][1]["ok"], json!(false));
    assert!(
        lm_res
            .egress
            .notes
            .iter()
            .any(|n| n.reference.note_id == rn_a),
        "pg={pg}: link_many shared source note must be witnessed, got {:?}",
        lm_res.egress
    );

    // (f) Unscoped `rename_folder` under `InAppProvider` in a Shared Space narrowed to a
    //     non-root `project_only` attachment resolves relative to `project_only` instead of
    //     failing ResourceNotFound.
    let narrow_shared = fixture
        .control
        .create_space(
            human.clone(),
            AccountMutation {
                identity: super::runtime_ability_cases::identity(&fixture, &human, 93).await,
                input: notarium_core::ports::CreateSpace {
                    id: SpaceId::from_bytes([
                        0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x58,
                    ]),
                    kind: notarium_core::auth::SpaceKind::Shared,
                    name: "Narrow Shared".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let narrow_shared_rec = fixture
        .canonical
        .read_space(&narrow_shared.history.space_id)
        .await
        .unwrap();
    let narrow_proj_id =
        FolderId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x55]);
    let narrow_sub_id =
        FolderId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x56]);
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: narrow_shared.history.clone(),
            active_epoch: narrow_shared_rec.active_epoch,
            folder_id: narrow_proj_id.clone(),
            parent: Some(narrow_shared_rec.root_folder_id.clone()),
            slug: "narrow-proj".into(),
            display_name: "Narrow Proj".into(),
            is_project: true,
            project_slug: Some("narrow-proj".into()),
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: narrow_shared.history.clone(),
            active_epoch: narrow_shared_rec.active_epoch,
            folder_id: narrow_sub_id.clone(),
            parent: Some(narrow_proj_id.clone()),
            slug: "sub-a".into(),
            display_name: "Sub A".into(),
            is_project: false,
            project_slug: None,
            actor: owner_id.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let narrow_human = AccountContext::new(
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
    );
    let narrow_proj_ref = notarium_core::model::FolderRef {
        space_id: narrow_shared.history.space_id.clone(),
        folder_id: narrow_proj_id.clone(),
    };
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &narrow_human,
        &local,
        94,
        ProviderAttachmentTarget::Personal {
            owner: owner_id.clone(),
            space: narrow_shared.history.space_id.clone(),
        },
        BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]),
    )
    .await;
    super::runtime_ability_cases::approve_disclosure(
        &fixture,
        &narrow_human,
        &local,
        95,
        ProviderAttachmentTarget::Project(narrow_proj_ref.clone()),
        BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]),
    )
    .await;
    let narrow_run_auth = narrow_human
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xE2, 10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x57]),
            narrow_shared.history.space_id.clone(),
            ChatAudience::Shared,
            narrow_human.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            notarium_core::auth::InAppProviderScope {
                provider: local.resource.id.clone(),
                model: local.model.clone(),
                primary_space: narrow_shared.history.space_id.clone(),
                primary_project: Some(narrow_proj_ref.clone()),
                primary_classes: BTreeSet::from([
                    DocClass::UserDoc,
                    DocClass::AgentMemory,
                    DocClass::Skill,
                ]),
            },
            std::collections::BTreeMap::from([(
                narrow_shared.history.space_id.clone(),
                notarium_core::auth::ProviderSpaceGrant {
                    read_classes: BTreeSet::from([
                        DocClass::UserDoc,
                        DocClass::AgentMemory,
                        DocClass::Skill,
                    ]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let narrowed_rename = local
        .registry
        .call_tool_with_egress_for_test(
            make_ctx(narrow_run_auth, 0x54),
            "rename_folder",
            json!({
                "folder": "sub-a",
                "name": "sub-a-narrow",
            }),
        )
        .await
        .expect(
            "unscoped rename_folder under non-root project_only must resolve inside project_only",
        );
    assert_eq!(
        narrowed_rename.structured_content["outcome"],
        json!("applied")
    );

    fixture.close().await;
}
