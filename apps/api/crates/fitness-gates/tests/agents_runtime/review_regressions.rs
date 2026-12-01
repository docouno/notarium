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
        (11, "recent_activity", json!({"project": vault_ref}), true),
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
    shared_agent_auth.taint().mark_external_read();

    let rejected_append = fixture
        .canonical
        .append_chat(
            shared_agent_ctx,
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
                    parent: shared_model.seq,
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
        rejected_append.is_err(),
        "pg={pg}: canonical append_chat with proposed_diff in Shared Space must fail: {rejected_append:?}"
    );
    let rejected_read = fixture
        .canonical
        .read_chat_proposal(
            shared_ctx.clone(),
            ChatProposalRead {
                thread: shared_thread.clone(),
                entry: shared_model.seq,
            },
        )
        .await;
    assert!(
        matches!(
            rejected_read,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: read_chat_proposal on Shared Space must return ResourceNotFound, got {rejected_read:?}"
    );
    let shared_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let shared_provider = loopback_provider(&fixture, &human, &shared_listener, 180, true).await;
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

    let parked = tokio::spawn(async move { sub.next().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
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
    // Omit `space` so `explicit_resolved_space` is `None` and ONLY foreign-Space
    // shadowing in `best_prec` triggers taint.
    let shadowed_inst_list = taint_provider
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
        shadowed_inst_list.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "pg={pg}: space_b ability must shadow instance ability in runtime view"
    );
    assert!(
        taint_agent_ctx.auth().taint().is_tainted(),
        "pg={pg}: foreign-Space shadowing under scope=instance without explicit space must taint caller"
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

    fixture.close().await;
}
