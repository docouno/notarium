//! Consolidated behavioral egress, lifecycle, replay, folder-effects, and display
//! acceptance suite on both SQLite and PostgreSQL canonical backends.
use super::{
    boundary_invariants::{SettlementFault, settlement_catalog},
    project_tree::{change, owner, shared_history},
    runtime_ability_cases::{LoopbackProvider, approve_disclosure, identity, loopback_provider},
    *,
};
use notarium_agents::mcp::PersonalToolInvocation;
use notarium_core::{
    auth::{ChatAudience, EngineAuthContext, SpaceKind, SpaceLifecycle},
    classes::{DocClass, ProviderOrigin},
    error::ValidationReason,
    model::{FolderRef, Lifecycle, NoteRef},
    ports::{
        ApprovedAbilitiesPin, BranchEgressScope, CanonicalEffect, ChangeRead, ChangeReadResult,
        ClassEgressScope, CreateNote, CreateNoteAt, DeleteDisposition, DeleteNote,
        FolderChangeEffects, FolderEgressScope, MarkProject, MoveFolder, MoveNote, NoteDestination,
        ProviderEgressRequest, RenameFolder, RenameProject, SetProjectArchived,
        control::{AccountMutation, CreateSpace, SpaceLifecycleChange},
    },
    receipt::ChangeCursor,
};
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_egress_settlement() {
    Box::pin(exercise(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_egress_settlement() {
    Box::pin(exercise(true)).await;
}

// Match the public command derivation to seed a collision before planning.
pub(super) fn derive_created_note_id(
    actor: &AgentRunId,
    key: &CommandKey,
    project: &FolderRef,
) -> NoteId {
    fn derive(label: &str, parts: &[&[u8]]) -> [u8; 16] {
        let mut h = blake3::Hasher::new_derive_key(label);
        for part in parts {
            h.update(&(part.len() as u64).to_be_bytes());
            h.update(part);
        }
        h.finalize().as_bytes()[..16].try_into().unwrap()
    }
    let call = CommandKey::from_bytes(derive(
        "notarium.mcp.call.v1",
        &[
            b"create_note",
            actor.as_str().as_bytes(),
            key.as_str().as_bytes(),
        ],
    ));
    let item = CommandKey::from_bytes(derive(
        "notarium.mcp.subcommand.v1",
        &[
            call.as_str().as_bytes(),
            b"create_note",
            &0u16.to_be_bytes(),
        ],
    ));
    NoteId::from_bytes(derive(
        "notarium.mcp.created-note.v1",
        &[
            project.space_id.as_str().as_bytes(),
            project.folder_id.as_str().as_bytes(),
            item.as_str().as_bytes(),
        ],
    ))
}

fn key(group: u8, n: u8) -> CommandKey {
    CommandKey::from_bytes([0xE5, group, n, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn digest(group: u8, n: u8) -> ContentDigest {
    ContentDigest::from_bytes([group.wrapping_add(n); 32])
}

fn run_id(group: u8, n: u8) -> AgentRunId {
    AgentRunId::from_bytes([0xE6, group, n, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn in_app_ctx(
    local: &LoopbackProvider,
    auth: EngineAuthContext,
    group: u8,
    n: u8,
    primary_project: Option<FolderRef>,
) -> McpInvocationContext {
    McpInvocationContext {
        account: AccountContext::new(auth, budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project,
        },
        request_key: key(group, n),
    }
}

async fn append_egress_entry(
    fixture: &RuntimeFixture,
    space: &SpaceContext,
    thread: &ChatThreadId,
    parent: ThreadEntrySeq,
    run: &AgentRunId,
    (group, n): (u8, u8),
    scope: BranchEgressScope,
) -> (ThreadEntrySeq, ProviderOrigin) {
    let auth = space
        .auth()
        .for_agent_run(
            run.clone(),
            space.scope().space_id.clone(),
            ChatAudience::Personal,
            space.auth().spaces().clone(),
        )
        .unwrap();
    let run_ctx = SpaceContext::new(auth, space.scope().clone(), budget()).unwrap();
    if parent == ThreadEntrySeq::ZERO {
        let claimed = fixture
            .canonical
            .claim_active_run(
                run_ctx.clone(),
                ClaimChatRun {
                    thread: thread.clone(),
                    run: run.clone(),
                    expected_leaf: parent,
                    previous_run: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(claimed, ClaimChatRunOutcome::Claimed);
    }
    let body_text = format!("egress-entry-{group}-{n}");
    let entry = fixture
        .canonical
        .append_chat(
            run_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: space.scope().clone(),
                    actor: space.auth().principal().clone(),
                    key: key(group, n),
                    hash: digest(group, n),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread.clone(),
                    parent,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text(body_text.clone()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(scope),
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
    let origin = fixture
        .canonical
        .read_chat_contents(
            space.clone(),
            ChatContentRead {
                thread: thread.clone(),
                leaf: entry.seq,
                entries: vec![entry.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();
    (entry.seq, origin)
}

async fn exercise(pg: bool) {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    let mut fixture = RuntimeFixture::open_named(pg, "egress_settlement").await;
    let shared = owner(&fixture.control, shared_history(&fixture).await).await;
    fixture.human = AccountContext::new(shared.auth().clone(), budget());
    let personal = fixture.personal_scope().await;
    let personal_rec = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap();
    let shared_rec = fixture
        .canonical
        .read_space(&shared.scope().space_id)
        .await
        .unwrap();
    let actor = fixture.human.auth().principal().clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &fixture.human, &listener, 210, true).await;
    let all_classes = BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]);

    // Create projects in Personal (`work`, `peer`) and Shared (`work`).
    let p1 = FolderId::from_bytes([0xE5, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let p2 = FolderId::from_bytes([0xE5, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let shared_work = FolderId::from_bytes([0xE5, 1, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    for (ctx, fid, slug) in [
        (&personal, &p1, "work"),
        (&personal, &p2, "peer"),
        (&shared, &shared_work, "work"),
    ] {
        let rec = fixture
            .canonical
            .read_space(&ctx.scope().space_id)
            .await
            .unwrap();
        fixture
            .canonical
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: ctx.scope().clone(),
                active_epoch: rec.active_epoch,
                folder_id: fid.clone(),
                parent: Some(rec.root_folder_id),
                slug: slug.into(),
                display_name: slug.into(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let p1_ref = FolderRef {
        space_id: personal.scope().space_id.clone(),
        folder_id: p1.clone(),
    };

    for (tag, target) in [
        (
            215u8,
            ProviderAttachmentTarget::Personal {
                owner: actor.clone(),
                space: personal.scope().space_id.clone(),
            },
        ),
        (
            220u8,
            ProviderAttachmentTarget::Personal {
                owner: actor.clone(),
                space: shared.scope().space_id.clone(),
            },
        ),
        (
            225u8,
            ProviderAttachmentTarget::Space(shared.scope().space_id.clone()),
        ),
    ] {
        approve_disclosure(
            &fixture,
            &fixture.human,
            &local,
            tag,
            target,
            all_classes.clone(),
        )
        .await;
    }

    let make_run = |g: u8, n: u8| {
        fixture
            .human
            .auth()
            .for_agent_run(
                run_id(g, n),
                personal.scope().space_id.clone(),
                ChatAudience::Personal,
                fixture.human.auth().spaces().clone(),
            )
            .unwrap()
    };

    // =========================================================================
    // Scenario 1: Disclosed note moved P1 -> P2 blocked under project_only(P1),
    //             allowed under Space-wide with live post-move project P2.
    // =========================================================================
    let moved_note = NoteId::from_bytes([0xE5, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(1, 1),
                    hash: digest(1, 1),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: moved_note.clone(),
                    parent: Some(p1.clone()),
                    slug: "move-target".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Move Target\n\nSecret P1 body.\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let mut p1_grants = fixture.human.auth().spaces().clone();
    p1_grants
        .get_mut(&personal.scope().space_id)
        .unwrap()
        .project_root = Some(p1.clone());
    let p1_run_auth = fixture
        .human
        .auth()
        .for_agent_run(
            run_id(1, 2),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            p1_grants.clone(),
        )
        .unwrap();
    let got_p1 = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, p1_run_auth.clone(), 1, 2, Some(p1_ref.clone())),
            "get_note",
            json!({ "ref": moved_note }),
        )
        .await
        .expect("get_note in P1 must succeed");
    let moved_note_ref = NoteRef {
        space_id: personal.scope().space_id.clone(),
        note_id: moved_note.clone(),
    };
    assert!(
        got_p1.egress.disclosed_notes.contains(&moved_note_ref),
        "pg={pg}: get_note must record note in disclosed_notes: {:?}",
        got_p1.egress
    );
    assert!(
        got_p1.egress.class_scopes.contains(&ClassEgressScope {
            space_id: personal.scope().space_id.clone(),
            project: Some(p1.clone()),
            class: DocClass::UserDoc,
        }),
        "pg={pg}: get_note in P1 must record P1 UserDoc class_scopes: {:?}",
        got_p1.egress
    );

    // Tainted Personal `edit_note` proposal (`preview_proposal`) also records `disclosed_notes`.
    let prop_thread = ChatThreadId::from_bytes([0xE5, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(1, 3),
                    hash: digest(1, 3),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: prop_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: Some(p1.clone()),
                    title: "Proposal Egress Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let prop_run = run_id(1, 4);
    let prop_run_auth = fixture
        .human
        .auth()
        .for_agent_run(
            prop_run.clone(),
            personal.scope().space_id.clone(),
            ChatAudience::Personal,
            p1_grants.clone(),
        )
        .unwrap();
    let prop_run_scope =
        SpaceContext::new(prop_run_auth.clone(), personal.scope().clone(), budget()).unwrap();
    assert_eq!(
        fixture
            .canonical
            .claim_active_run(
                prop_run_scope.clone(),
                ClaimChatRun {
                    thread: prop_thread.clone(),
                    run: prop_run.clone(),
                    expected_leaf: ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed
    );
    let edit_args = json!({
        "ref": moved_note,
        "operation": "replace",
        "content": "# Move Target\n\nUpdated.\n",
    });
    let edit_call_key = key(1, 5);
    let leaf1 = fixture
        .canonical
        .append_chat(
            prop_run_scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(1, 4),
                    hash: digest(1, 4),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: prop_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Propose updating moved_note.".into()),
                    tool_calls: vec![notarium_core::ports::ProviderToolCall {
                        id: notarium_core::ports::ProviderToolCallId::new(
                            edit_call_key.as_str().into(),
                        )
                        .unwrap(),
                        name: "edit_note".into(),
                        arguments: edit_args.as_object().unwrap().clone().into_iter().collect(),
                    }],
                    compacts_through: None,
                    egress_delta: Some(got_p1.egress.clone()),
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
        .value
        .seq;
    let origin1 = fixture
        .canonical
        .read_chat_contents(
            personal.clone(),
            ChatContentRead {
                thread: prop_thread.clone(),
                leaf: leaf1,
                entries: vec![leaf1],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();

    let tainted_p1 = prop_run_auth.clone();
    notarium_core::auth::PendingTaint::external().commit(&tainted_p1);
    let edit_prop = local
        .registry
        .call_personal_tool_with_egress_for_test(
            in_app_ctx(&local, tainted_p1, 1, 5, Some(p1_ref.clone())),
            PersonalToolInvocation {
                source: personal.scope().clone(),
                thread: prop_thread.clone(),
                leaf: leaf1,
                owner: fixture.human.clone(),
            },
            "edit_note",
            edit_args,
        )
        .await
        .expect("tainted edit_note proposal must succeed");
    assert_eq!(
        edit_prop.structured_content["outcome"],
        json!("approvalRequired")
    );
    assert!(
        edit_prop.egress.disclosed_notes.contains(&moved_note_ref),
        "pg={pg}: edit_note proposal preview must record note in disclosed_notes: {:?}",
        edit_prop.egress
    );

    // Move `moved_note` from P1 -> P2.
    fixture
        .canonical
        .move_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(1, 6),
                    hash: digest(1, 6),
                },
                preconditions: Preconditions::default(),
                input: MoveNote {
                    note: moved_note.clone(),
                    parent: Some(p2.clone()),
                    slug: "move-target".into(),
                },
            },
        )
        .await
        .unwrap();

    // Under project-confined P1 auth, `acquire_egress` blocks the branch with ResourceNotFound.
    let blocked_p1 = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(p1_run_auth.clone(), budget()),
            ProviderEgressRequest {
                origins: vec![origin1.clone()],
                primary: personal.scope().clone(),
                project: Some(p1_ref.clone()),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await;
    assert_eq!(
        blocked_p1.err(),
        Some(PortError::Domain(DomainError::ResourceNotFound)),
        "pg={pg}: moved disclosed note P1 -> P2 must fail closed under project_only(P1)"
    );

    // Under Space-wide auth, `acquire_egress` succeeds and reports live project P2.
    let mut wide_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(make_run(1, 7), budget()),
            ProviderEgressRequest {
                origins: vec![origin1.clone()],
                primary: personal.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("pg: Space-wide auth must allow moved disclosed note");
    assert_eq!(
        wide_lease
            .verified_disclosed_notes()
            .get(&moved_note_ref)
            .and_then(|n| n.project.as_ref()),
        Some(&p2),
        "pg={pg}: verified_disclosed_notes must report live post-move project P2"
    );
    wide_lease.close().await.unwrap();

    // Unread `list_notes` cards must record coarse `class_scopes` only (never `disclosed_notes`):
    // trashing an unread listed note must NOT invalidate the branch's next egress check.
    let listed_only_note = NoteId::from_bytes([0xE5, 1, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let listed_only_rev = fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(1, 20),
                    hash: digest(1, 20),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: listed_only_note.clone(),
                    parent: Some(p1.clone()),
                    slug: "listed-only-trashable".into(),
                    class: DocClass::UserDoc,
                    carrier: "# Listed Only\n\nUnread body.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap()
        .value
        .revision;
    let title_only_note = NoteId::from_bytes([0xE5, 1, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(1, 24),
                    hash: digest(1, 24),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: title_only_note.clone(),
                    parent: Some(p1.clone()),
                    slug: "titleonlybeacon".into(),
                    class: DocClass::UserDoc,
                    carrier: "# TitleOnlyBeaconUnique\n".into(),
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
                space_id: personal.scope().space_id.clone(),
                note_id: listed_only_note.clone(),
            },
            notes: vec![listed_only_note.clone(), title_only_note.clone()],
        });
    fixture
        .projections
        .omit_search_chunks_for
        .lock()
        .unwrap()
        .insert(title_only_note.clone());
    let p1_work_handle = format!("{}/work", personal_rec.slug);
    let listed_res = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(1, 21), 1, 21, Some(p1_ref.clone())),
            "list_notes",
            json!({ "project": p1_work_handle, "limit": 50 }),
        )
        .await
        .expect("list_notes in p1");
    assert!(
        listed_res.egress.disclosed_notes.is_empty(),
        "pg={pg}: list_notes must never insert unread cards into disclosed_notes, got {:?}",
        listed_res.egress
    );
    let listed_thread =
        ChatThreadId::from_bytes([0xE5, 1, 9, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(1, 29),
                    hash: digest(1, 29),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: listed_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: Some(p1.clone()),
                    title: "Listed Unread Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let (_, listed_origin) = append_egress_entry(
        &fixture,
        &personal,
        &listed_thread,
        ThreadEntrySeq::ZERO,
        &run_id(1, 22),
        (1, 22),
        listed_res.egress,
    )
    .await;
    let mut trash_listed = Mutation {
        identity: CommandIdentity {
            scope: personal.scope().clone(),
            actor: actor.clone(),
            key: key(1, 23),
            hash: digest(1, 23),
        },
        preconditions: Preconditions::default(),
        input: DeleteNote {
            note: listed_only_note.clone(),
            disposition: DeleteDisposition::Trash,
        },
    };
    trash_listed.preconditions.revision = Some(listed_only_rev);
    fixture
        .canonical
        .delete_note(personal.clone(), trash_listed)
        .await
        .unwrap();
    let mut after_trash_listed = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(p1_run_auth.clone(), budget()),
            ProviderEgressRequest {
                origins: vec![listed_origin],
                primary: personal.scope().clone(),
                project: Some(p1_ref.clone()),
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("pg: trashing an unread listed note must NOT invalidate the branch");
    after_trash_listed.close().await.unwrap();

    // Title-only / chunkless note returned by `search` and `recall` MUST record
    // `disclosed_notes` so moving it P1 -> P2 blocks `project_only(P1)`.
    let search_title_only = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(1, 25), 1, 25, Some(p1_ref.clone())),
            "search",
            json!({ "query": "TitleOnlyBeaconUnique", "project": p1_work_handle }),
        )
        .await
        .expect("search title-only note");
    let title_only_ref = NoteRef {
        space_id: personal.scope().space_id.clone(),
        note_id: title_only_note.clone(),
    };
    assert!(
        search_title_only
            .egress
            .disclosed_notes
            .contains(&title_only_ref),
        "pg={pg}: title-only search hit must record disclosed_notes, got {:?}",
        search_title_only.egress
    );
    let recall_title_only = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(1, 26), 1, 26, Some(p1_ref.clone())),
            "recall",
            json!({ "query": "TitleOnlyBeaconUnique", "project": p1_work_handle }),
        )
        .await
        .expect("recall title-only note");
    assert!(
        recall_title_only
            .egress
            .disclosed_notes
            .contains(&title_only_ref),
        "pg={pg}: title-only recall hit must record disclosed_notes, got {:?}",
        recall_title_only.egress
    );

    // =========================================================================
    // Scenario 2: Lifecycle Matrix (project archived/trashed/restored +
    //             disclosed note trashed/restored/purged).
    // =========================================================================
    let life_note = NoteId::from_bytes([0xE5, 3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(2, 1),
                    hash: digest(2, 1),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: life_note.clone(),
                    parent: Some(p1.clone()),
                    slug: "lifecycle-note".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Lifecycle\n\nBody.\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let life_thread = ChatThreadId::from_bytes([0xE5, 3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(2, 2),
                    hash: digest(2, 2),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: life_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Lifecycle Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let mut life_scope = BranchEgressScope::default();
    life_scope.insert_folder_scope(FolderEgressScope {
        space_id: personal.scope().space_id.clone(),
        project: Some(p1.clone()),
    });
    life_scope.insert_class_scope(ClassEgressScope {
        space_id: personal.scope().space_id.clone(),
        project: Some(p1.clone()),
        class: DocClass::UserDoc,
    });
    life_scope.insert_disclosed_note(NoteRef {
        space_id: personal.scope().space_id.clone(),
        note_id: life_note.clone(),
    });
    let (_, life_origin) = append_egress_entry(
        &fixture,
        &personal,
        &life_thread,
        ThreadEntrySeq::ZERO,
        &run_id(2, 3),
        (2, 3),
        life_scope,
    )
    .await;

    // 2a. Archived project keeps project scope & disclosed note readable.
    fixture
        .canonical
        .set_project_archived(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &p1_ref,
                SetProjectArchived {
                    folder: p1.clone(),
                    archived: true,
                },
            )
            .await,
        )
        .await
        .unwrap();
    let mut archived_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(make_run(2, 4), budget()),
            ProviderEgressRequest {
                origins: vec![life_origin.clone()],
                primary: personal.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("pg: archived project must remain admissible in acquire_egress");
    archived_lease.close().await.unwrap();
    fixture
        .canonical
        .set_project_archived(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &p1_ref,
                SetProjectArchived {
                    folder: p1.clone(),
                    archived: false,
                },
            )
            .await,
        )
        .await
        .unwrap();

    // 2b. Trashed project blocks acquire_egress; Restored project re-allows it.
    let p1_snap = fixture
        .canonical
        .resolve_folder_path(personal.clone(), Some(p1.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let (trashed_p1_rev, _) = fixture
        .canonical
        .set_folder_lifecycle(
            personal.scope(),
            personal_rec.active_epoch,
            &p1,
            &p1_snap.revision,
            Lifecycle::Trashed,
            &actor,
            None,
        )
        .await
        .unwrap();
    let trashed_proj_res = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(make_run(2, 5), budget()),
            ProviderEgressRequest {
                origins: vec![life_origin.clone()],
                primary: personal.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await;
    assert_eq!(
        trashed_proj_res.err(),
        Some(PortError::Domain(DomainError::ResourceNotFound)),
        "pg={pg}: trashed project must block acquire_egress"
    );
    fixture
        .canonical
        .set_folder_lifecycle(
            personal.scope(),
            personal_rec.active_epoch,
            &p1,
            &trashed_p1_rev,
            Lifecycle::Active,
            &actor,
            None,
        )
        .await
        .unwrap();
    let mut restored_proj_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(make_run(2, 6), budget()),
            ProviderEgressRequest {
                origins: vec![life_origin.clone()],
                primary: personal.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("pg: restored project must re-allow acquire_egress");
    restored_proj_lease.close().await.unwrap();

    // 2c. Trashed disclosed note blocks; Restored re-allows; Purged permanently blocks.
    fixture
        .canonical
        .delete_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(2, 7),
                    hash: digest(2, 7),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: life_note.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            },
        )
        .await
        .unwrap();
    let trashed_note_res = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(make_run(2, 8), budget()),
            ProviderEgressRequest {
                origins: vec![life_origin.clone()],
                primary: personal.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await;
    assert_eq!(
        trashed_note_res.err(),
        Some(PortError::Domain(DomainError::ResourceNotFound)),
        "pg={pg}: trashed disclosed note must block acquire_egress"
    );
    fixture
        .canonical
        .delete_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(2, 9),
                    hash: digest(2, 9),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: life_note.clone(),
                    disposition: DeleteDisposition::Restore,
                },
            },
        )
        .await
        .unwrap();
    let mut restored_note_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(make_run(2, 10), budget()),
            ProviderEgressRequest {
                origins: vec![life_origin.clone()],
                primary: personal.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("pg: restored disclosed note must re-allow acquire_egress");
    restored_note_lease.close().await.unwrap();
    fixture
        .canonical
        .delete_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(2, 11),
                    hash: digest(2, 11),
                },
                preconditions: Preconditions::default(),
                input: DeleteNote {
                    note: life_note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            },
        )
        .await
        .unwrap();
    let purged_note_res = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(make_run(2, 12), budget()),
            ProviderEgressRequest {
                origins: vec![life_origin],
                primary: personal.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await;
    assert_eq!(
        purged_note_res.err(),
        Some(PortError::Domain(DomainError::ResourceNotFound)),
        "pg={pg}: purged disclosed note must permanently block acquire_egress"
    );

    // =========================================================================
    // Scenario 3: Keeper abilities & absolute ban on Keeper class_scopes(Skill).
    // =========================================================================
    let k_skill = NoteId::from_bytes([0xE5, 4, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let k_skill_commit = fixture
        .canonical
        .create_note_at(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(3, 1),
                    hash: digest(3, 1),
                },
                preconditions: Preconditions::default(),
                input: CreateNoteAt {
                    note: k_skill.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "keeper-pinned-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: keeper-pinned-skill\ndescription: Pinned\n---\nInstructions.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let keeper_run = run_id(3, 2);
    let keeper_thread =
        ChatThreadId::from_bytes([0xE5, 4, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let keeper_auth = EngineAuthContext::for_human(
        notarium_core::auth::VerifiedHuman::attest(
            actor.clone(),
            fixture.human.auth().grant().clone(),
            fixture.human.auth().spaces().clone(),
            false,
        )
        .with_credential(notarium_core::auth::AuthenticatedCredential::ScheduledRun {
            schedule: ScheduleId::from_bytes([0xE5, 4, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            run: keeper_run.clone(),
            lease: LeaseEpoch::new(1).unwrap(),
        }),
    )
    .for_keeper(
        keeper_run.clone(),
        personal.scope().space_id.clone(),
        None,
        BTreeSet::from([NoteRef {
            space_id: personal.scope().space_id.clone(),
            note_id: k_skill.clone(),
        }]),
    )
    .unwrap()
    .with_verified_keeper_log(keeper_thread.clone())
    .unwrap();
    let keeper_log_ctx =
        SpaceContext::new(keeper_auth.clone(), personal.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .create_chat(
            keeper_log_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(3, 2),
                    hash: digest(3, 2),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: keeper_thread.clone(),
                    kind: ChatThreadKind::KeeperLog,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Keeper Skill Ban".into(),
                },
            },
        )
        .await
        .unwrap();
    let keeper_pin = ApprovedAbilitiesPin {
        abilities: vec![notarium_core::ports::AbilityRef {
            identity: notarium_core::ports::AbilityIdentity::Note {
                note: NoteRef {
                    space_id: personal.scope().space_id.clone(),
                    note_id: k_skill.clone(),
                },
            },
            scope: notarium_core::ports::AbilityScope::Space(personal.scope().space_id.clone()),
            revision: k_skill_commit.value.revision.clone(),
        }],
        auth: None,
        shadow_check_mutes: None,
    };
    // Positive control: a KeeperLog entry disclosing only the pinned Skill note
    // via `disclosed_notes` succeeds with `ScheduledRun` + `approved_abilities`.
    let mut keeper_ok_scope = BranchEgressScope::default();
    keeper_ok_scope.insert_disclosed_note(NoteRef {
        space_id: personal.scope().space_id.clone(),
        note_id: k_skill.clone(),
    });
    let keeper_ok_entry = fixture
        .canonical
        .append_chat(
            keeper_log_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(3, 3),
                    hash: digest(3, 3),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: keeper_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("keeper-ok".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(keeper_ok_scope),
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
    let keeper_ok_origin = fixture
        .canonical
        .read_chat_contents(
            keeper_log_ctx.clone(),
            ChatContentRead {
                thread: keeper_thread.clone(),
                leaf: keeper_ok_entry.seq,
                entries: vec![keeper_ok_entry.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();
    let mut keeper_ok_lease = fixture
        .canonical
        .acquire_egress(
            AccountContext::new(keeper_auth.clone(), budget()),
            ProviderEgressRequest {
                origins: vec![keeper_ok_origin],
                primary: personal.scope().clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: Some(keeper_pin.clone()),
            },
            Cancellation::default(),
        )
        .await
        .expect("pg: valid ScheduledRun Keeper with pinned disclosed_notes must succeed");
    keeper_ok_lease.close().await.unwrap();

    // Negative control (2 layers):
    // (a) `append_chat` itself rejects a Keeper recording `class_scopes(Skill)`
    //     on its `KeeperLog` with `ValidationReason::InvalidQuery`.
    let keeper_skill_scope = ClassEgressScope {
        space_id: personal.scope().space_id.clone(),
        project: None,
        class: DocClass::Skill,
    };
    let mut keeper_bad_scope = BranchEgressScope::default();
    keeper_bad_scope.insert_class_scope(keeper_skill_scope.clone());
    let keeper_append_err = fixture
        .canonical
        .append_chat(
            keeper_log_ctx,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(3, 4),
                    hash: digest(3, 4),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: keeper_thread.clone(),
                    parent: keeper_ok_entry.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("keeper-bad".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(keeper_bad_scope),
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
            keeper_append_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "pg={pg}: canonical append_chat must reject Keeper class_scopes(Skill) with InvalidQuery, got {keeper_append_err:?}"
    );
    // (b) `ClassEgressFence::validate_class_scope` independently rejects
    //     Keeper + `class_scopes(Skill)` with `ResourceNotFound`.
    let keeper_fence_err = notarium_core::classes::ClassEgressFence::validate_class_scope(
        &keeper_auth,
        &personal_rec.space,
        &keeper_skill_scope,
        &notarium_core::classes::ProviderPolicy {
            provider: local.resource.id.clone(),
            audience: notarium_core::classes::ProviderAudience::Personal { consented: true },
            allowed_classes: all_classes.clone(),
        },
    );
    assert_eq!(
        keeper_fence_err,
        Err(DomainError::ResourceNotFound),
        "pg={pg}: ClassEgressFence must NEVER admit Keeper class_scopes(Skill)"
    );

    // Non-Keeper project-confined chat running a 0-hit `list_abilities` MUST still
    // record coarse `class_scopes(space, Some(p1), Skill)`.
    let confined_ab_res = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, p1_run_auth.clone(), 3, 20, Some(p1_ref.clone())),
            "list_abilities",
            json!({ "q": "no-matching-skill-name-xyz" }),
        )
        .await
        .expect("project-confined 0-hit list_abilities");
    assert!(
        confined_ab_res
            .egress
            .class_scopes
            .contains(&ClassEgressScope {
                space_id: personal.scope().space_id.clone(),
                project: Some(p1.clone()),
                class: DocClass::Skill,
            })
            && confined_ab_res.egress.disclosed_notes.is_empty(),
        "pg={pg}: project-confined 0-hit list_abilities must record project class_scopes(Skill) with empty disclosed_notes, got {:?}",
        confined_ab_res.egress
    );

    // =========================================================================
    // Scenario 4: Foreign ProposedDiff taint, secret-only taint, and
    //             unconditional `cursor_b_proj` rejection with >= 2 Space B
    //             project abilities.
    // =========================================================================
    for (idx, slug) in [(1u8, "a-skill-one"), (2u8, "a-skill-two")] {
        fixture
            .canonical
            .create_note_at(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: actor.clone(),
                        key: key(4, idx),
                        hash: digest(4, idx),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        note: NoteId::from_bytes([
                            0xE5, 5, idx, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                        destination: NoteDestination::EnsureSuffix {
                            base: None,
                            suffix: ".abilities".into(),
                        },
                        slug: slug.into(),
                        class: DocClass::Skill,
                        carrier: format!(
                            "---\nkind: skill\nname: {slug}\ndescription: Space A skill {idx}\n---\nBody {idx}.\n"
                        ),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }
    for (idx, slug) in [(1u8, "b-proj-skill-one"), (2u8, "b-proj-skill-two")] {
        fixture
            .canonical
            .create_note_at(
                shared.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: shared.scope().clone(),
                        actor: actor.clone(),
                        key: key(4, 10 + idx),
                        hash: digest(4, 10 + idx),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNoteAt {
                        note: NoteId::from_bytes([
                            0xE5,
                            5,
                            10 + idx,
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
                        destination: NoteDestination::EnsureSuffix {
                            base: Some(shared_work.clone()),
                            suffix: ".abilities".into(),
                        },
                        slug: slug.into(),
                        class: DocClass::Skill,
                        carrier: format!(
                            "---\nkind: skill\nname: {slug}\ndescription: Space B project skill {idx}\n---\nBody {idx}.\n"
                        ),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
    }

    let shared_work_handle = format!("{}/work", shared_rec.slug);
    let primary_work_handle = format!("{}/work", personal_rec.slug);
    let page_a = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(4, 20), 4, 20, None),
            "list_abilities",
            json!({ "space": personal_rec.slug, "limit": 1 }),
        )
        .await
        .expect("Space A list_abilities(limit=1) must succeed");
    let cursor_a = page_a.structured_content["nextCursor"]
        .as_str()
        .expect("Space A with >= 2 abilities must yield nextCursor");

    let page_b_proj = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(4, 21), 4, 21, None),
            "list_abilities",
            json!({ "project": shared_work_handle, "scope": "project", "limit": 1 }),
        )
        .await
        .expect("Space B project list_abilities(limit=1) must succeed");
    let cursor_b_proj = page_b_proj.structured_content["nextCursor"]
        .as_str()
        .expect(
            "pg/sqlite: Space B with >= 2 project abilities MUST unconditionally yield nextCursor",
        );

    for (label, tag, req_args, expected_err) in [
        (
            "space B with Space A cursor",
            22u8,
            json!({ "space": shared_rec.slug, "cursor": cursor_a, "limit": 1 }),
            PortError::Domain(DomainError::validation(
                ValidationReason::CursorScopeMismatch,
            )),
        ),
        (
            "space B + project A/work with Space A cursor",
            23u8,
            json!({ "space": shared_rec.slug, "project": primary_work_handle, "cursor": cursor_a, "limit": 1 }),
            PortError::Domain(DomainError::validation(
                ValidationReason::CursorScopeMismatch,
            )),
        ),
        (
            "space B (no project) with Space B project cursor",
            24u8,
            json!({ "space": shared_rec.slug, "cursor": cursor_b_proj, "limit": 1 }),
            PortError::Domain(DomainError::validation(
                ValidationReason::CursorScopeMismatch,
            )),
        ),
    ] {
        let caller_auth = make_run(4, tag);
        let (err, egress) = *local
            .registry
            .call_tool_with_egress_for_test(
                in_app_ctx(&local, caller_auth.clone(), 4, tag, None),
                "list_abilities",
                req_args,
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("pg={pg}: {label} must fail closed"));
        assert_eq!(err, expected_err, "pg={pg}: {label}");
        assert!(
            egress.is_empty(),
            "pg={pg}: {label} must emit zero egress: {egress:?}"
        );
        assert!(
            !caller_auth.taint().has_external_read(),
            "pg={pg}: {label} must leave caller external taint clean"
        );
    }

    // Foreign-target ProposedDiff marks caller with TAINT_EXTERNAL_SPACE and blocks untainted writes.
    let foreign_prop_thread =
        ChatThreadId::from_bytes([0xE5, 5, 30, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(4, 28),
                    hash: digest(4, 28),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: foreign_prop_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Foreign Proposal Thread".into(),
                },
            },
        )
        .await
        .unwrap();
    let prop_caller = make_run(4, 30);
    let prop_caller_scope =
        SpaceContext::new(prop_caller.clone(), personal.scope().clone(), budget()).unwrap();
    assert_eq!(
        fixture
            .canonical
            .claim_active_run(
                prop_caller_scope.clone(),
                ClaimChatRun {
                    thread: foreign_prop_thread.clone(),
                    run: run_id(4, 30),
                    expected_leaf: ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed
    );
    let foreign_create_args = json!({
        "project": shared_work_handle,
        "title": "Foreign Proposal Note",
        "body": "Body.",
    });
    let foreign_call_key = key(4, 30);
    let foreign_leaf = fixture
        .canonical
        .append_chat(
            prop_caller_scope,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(4, 29),
                    hash: digest(4, 29),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: foreign_prop_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Propose creating a note in foreign space.".into()),
                    tool_calls: vec![notarium_core::ports::ProviderToolCall {
                        id: notarium_core::ports::ProviderToolCallId::new(
                            foreign_call_key.as_str().into(),
                        )
                        .unwrap(),
                        name: "create_note".into(),
                        arguments: foreign_create_args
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
        .value
        .seq;
    prop_caller
        .taint()
        .mark_bits(notarium_core::auth::TAINT_SECRET_CONTENT);
    let foreign_prop = local
        .registry
        .call_personal_tool_with_egress_for_test(
            in_app_ctx(&local, prop_caller.clone(), 4, 30, None),
            PersonalToolInvocation {
                source: personal.scope().clone(),
                thread: foreign_prop_thread.clone(),
                leaf: foreign_leaf,
                owner: fixture.human.clone(),
            },
            "create_note",
            foreign_create_args,
        )
        .await
        .expect("foreign-target create_note proposal must succeed");
    assert_eq!(
        foreign_prop.structured_content["outcome"],
        json!("approvalRequired")
    );
    assert!(
        prop_caller.taint().has_external_read(),
        "pg={pg}: foreign-target ProposedDiff must commit TAINT_EXTERNAL_SPACE"
    );
    assert_ne!(
        prop_caller.taint().bits() & notarium_core::auth::TAINT_SECRET_CONTENT,
        0,
        "pg={pg}: TAINT_SECRET_CONTENT must be preserved"
    );
    let tainted_write_err = local
        .registry
        .call_tool(
            in_app_ctx(&local, prop_caller, 4, 31, None),
            "create_note",
            json!({
                "project": primary_work_handle,
                "title": "Blocked Direct Write",
                "body": "Blocked.",
            }),
        )
        .await
        .err()
        .expect("tainted caller must not execute direct write");
    assert_eq!(
        tainted_write_err,
        PortError::Domain(DomainError::CrossSpaceTainted)
    );

    // =========================================================================
    // Scenario 5: Mixed commit/error batches in both orders, replay,
    //             SpaceReadOnly preservation, and transient rollback.
    // =========================================================================
    let mixed_args_a = json!({
        "project": primary_work_handle,
        "notes": [
            { "title": "Mixed Order A Ok", "body": "ok" },
            { "title": "Mixed Order A Bad", "body": "bad", "fileName": "index.md" }
        ]
    });
    let mixed_a1 = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(5, 1), 5, 1, None),
            "create_notes",
            mixed_args_a.clone(),
        )
        .await
        .expect("mixed batch [ok, err] must succeed partially");
    assert_eq!(mixed_a1.structured_content["results"][0]["ok"], json!(true));
    assert_eq!(
        mixed_a1.structured_content["results"][1]["ok"],
        json!(false)
    );
    let mixed_a2 = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(5, 1), 5, 1, None),
            "create_notes",
            mixed_args_a,
        )
        .await
        .expect("replaying mixed batch [ok, err] must succeed idempotently");
    assert_eq!(mixed_a2.structured_content, mixed_a1.structured_content);

    let mixed_args_b = json!({
        "project": primary_work_handle,
        "notes": [
            { "title": "Mixed Order B Bad", "body": "bad", "fileName": "index.md" },
            { "title": "Mixed Order B Ok", "body": "ok" }
        ]
    });
    let mixed_b1 = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(5, 2), 5, 2, None),
            "create_notes",
            mixed_args_b.clone(),
        )
        .await
        .expect("mixed batch [err, ok] must succeed partially");
    assert_eq!(
        mixed_b1.structured_content["results"][0]["ok"],
        json!(false)
    );
    assert_eq!(mixed_b1.structured_content["results"][1]["ok"], json!(true));
    let mixed_b2 = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(5, 2), 5, 2, None),
            "create_notes",
            mixed_args_b,
        )
        .await
        .expect("replaying mixed batch [err, ok] must succeed idempotently");
    assert_eq!(mixed_b2.structured_content, mixed_b1.structured_content);

    // Transient Unavailable(NotCommitted) discards egress + taint and allows safe retry.
    let shared_note = NoteId::from_bytes([0xE5, 6, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_note(
            shared.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.scope().clone(),
                    actor: actor.clone(),
                    key: key(5, 3),
                    hash: digest(5, 3),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: shared_note.clone(),
                    parent: Some(shared_work.clone()),
                    slug: "transient-probe".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Transient Probe\n\nForeign body.\n".into(),
                },
            },
        )
        .await
        .unwrap();
    let fault_reg = ToolRegistry::new(
        Arc::new(ControlPlane::new(local.provider.clone())),
        settlement_catalog(
            &fixture,
            SettlementFault::LocateNoteTransient(shared_note.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let transient_auth = make_run(5, 4);
    let (transient_err, transient_egress) = *fault_reg
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, transient_auth.clone(), 5, 4, None),
            "get_note",
            json!({ "ref": shared_note }),
        )
        .await
        .err()
        .expect("injected LocateNoteTransient must fail Unavailable");
    assert!(matches!(transient_err, PortError::Unavailable(_)));
    assert!(
        transient_egress.is_empty(),
        "pg={pg}: transient NotCommitted error must discard egress: {transient_egress:?}"
    );
    assert!(
        !transient_auth.taint().has_external_read(),
        "pg={pg}: transient NotCommitted error must leave external taint clean"
    );
    let retried_ok = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, transient_auth.clone(), 5, 4, None),
            "get_note",
            json!({ "ref": shared_note }),
        )
        .await
        .expect("retry with same key after transient error must succeed");
    assert!(
        retried_ok.egress.disclosed_notes.contains(&NoteRef {
            space_id: shared.scope().space_id.clone(),
            note_id: shared_note.clone(),
        }),
        "pg={pg}: successful retry must record foreign note in disclosed_notes"
    );
    assert!(transient_auth.taint().has_external_read());

    // =========================================================================
    // Scenario 6: Cap enforcement (`1024/1025` disclosed_notes, `MAX_BYTES`).
    // =========================================================================
    let mut at_cap = BranchEgressScope::default();
    for i in 0u16..(BranchEgressScope::MAX_DISCLOSED_NOTES as u16) {
        let b = i.to_be_bytes();
        at_cap.insert_disclosed_note(NoteRef {
            space_id: personal.scope().space_id.clone(),
            note_id: NoteId::from_bytes([0xE7, b[0], b[1], 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
        });
    }
    assert!(
        at_cap.validate().is_ok(),
        "pg={pg}: 1024 disclosed_notes must pass validate()"
    );
    at_cap.insert_disclosed_note(NoteRef {
        space_id: personal.scope().space_id.clone(),
        note_id: NoteId::from_bytes([0xE7, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    });
    assert!(
        at_cap.validate().is_err(),
        "pg={pg}: 1025 disclosed_notes must fail validate()"
    );

    // =========================================================================
    // Scenario 8: Memory plan -> project rename + slug reuse -> old key replays
    //             original project target.
    // =========================================================================
    let mem_orig_id = FolderId::from_bytes([0xE5, 8, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let mem_reused_id = FolderId::from_bytes([0xE5, 8, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: mem_orig_id.clone(),
            parent: Some(personal_rec.root_folder_id.clone()),
            slug: "mem-reuse".into(),
            display_name: "Mem Reuse".into(),
            is_project: true,
            project_slug: Some("mem-reuse".into()),
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let mem_orig_ref = FolderRef {
        space_id: personal.scope().space_id.clone(),
        folder_id: mem_orig_id.clone(),
    };
    let mem_handle = format!("{}/mem-reuse", personal_rec.slug);
    let mem_args = json!({
        "project": mem_handle,
        "observation": "Original project memory fact.",
    });
    let mem_first = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(8, 1), 8, 1, None),
            "remember_about_project",
            mem_args.clone(),
        )
        .await
        .expect("initial remember_about_project must succeed");
    let mem_orig_note_id = mem_first.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();

    // Rename original project and reuse its old slug for a brand-new project.
    fixture
        .canonical
        .rename_project(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &mem_orig_ref,
                RenameProject {
                    folder: mem_orig_id.clone(),
                    project_slug: Some("mem-renamed".into()),
                    display_name: Some("Mem Renamed".into()),
                },
            )
            .await,
        )
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: mem_reused_id.clone(),
            parent: Some(personal_rec.root_folder_id.clone()),
            slug: "mem-reuse".into(),
            display_name: "Mem Reused".into(),
            is_project: true,
            project_slug: Some("mem-reuse".into()),
            actor: actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let mem_replay = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(8, 1), 8, 1, None),
            "remember_about_project",
            mem_args,
        )
        .await
        .expect("replaying remember_about_project after slug reuse must succeed");
    assert_eq!(
        mem_replay.structured_content["noteId"].as_str(),
        Some(mem_orig_note_id.as_str()),
        "pg={pg}: replay after rename + slug reuse must target original project memory note"
    );

    // =========================================================================
    // Scenario 9: CanonicalEffect::ChatInput vs ChatInputWithSpaces isolation
    //             including live Space C revocation against simultaneous guards.
    // =========================================================================
    let ungranted_space = SpaceId::from_bytes([0xE5, 9, 99, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let human_auth = fixture.human.auth().clone();
    let human_personal_ctx =
        SpaceContext::new(human_auth.clone(), personal.scope().clone(), budget()).unwrap();
    let plane = ControlPlane::new(local.provider.clone());
    let plain_fenced = plane
        .fence_canonical_effect(
            human_auth.clone(),
            human_personal_ctx.clone(),
            CanonicalEffect::ChatInput,
        )
        .await;
    assert!(
        plain_fenced.is_ok(),
        "pg={pg}: plain ChatInput on Space A must remain unaffected when another Space is absent/revoked: {:?}",
        plain_fenced.err()
    );
    let cross_fenced = plane
        .fence_canonical_effect(
            human_auth,
            human_personal_ctx,
            CanonicalEffect::ChatInputWithSpaces(vec![ungranted_space]),
        )
        .await;
    assert!(
        cross_fenced.is_err(),
        "pg={pg}: ChatInputWithSpaces([ungranted/revoked Space]) must fail closed"
    );

    // Live revocation isolation: create a granted Space C, acquire simultaneous
    // live `ChatInput` (Space A) and `ChatInputWithSpaces([Space C])` guards,
    // revoke Space C live via `change_space_lifecycle(Archived)`, and verify
    // `append_chat` cancels on `ChatInputWithSpaces` while plain `ChatInput` succeeds.
    let revocable_space_id =
        SpaceId::from_bytes([0xE5, 9, 98, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let created_space_c = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: identity(&fixture, &fixture.human, 98).await,
                input: CreateSpace {
                    id: revocable_space_id.clone(),
                    kind: SpaceKind::Shared,
                    name: "Revocable Space C".into(),
                },
            },
        )
        .await
        .expect("creating revocable Space C must succeed");
    let live_human_personal = owner(&fixture.control, personal.scope().clone()).await;
    let thread_s9 = ChatThreadId::from_bytes([0xE5, 9, 97, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    fixture
        .canonical
        .create_chat(
            live_human_personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(9, 10),
                    hash: digest(9, 10),
                },
                preconditions: Preconditions::default(),
                input: CreateChat {
                    thread: thread_s9.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    title: "Scenario 9 live revocation".into(),
                    project_folder: None,
                },
            },
        )
        .await
        .unwrap();
    let live_ctx_a = SpaceContext::new(
        live_human_personal.auth().clone(),
        personal.scope().clone(),
        budget(),
    )
    .unwrap();
    let live_ctx_ac = SpaceContext::new(
        live_human_personal.auth().clone(),
        personal.scope().clone(),
        budget(),
    )
    .unwrap();
    let live_guard_a = plane
        .fence_canonical_effect(
            live_human_personal.auth().clone(),
            live_ctx_a,
            CanonicalEffect::ChatInput,
        )
        .await
        .expect("live ChatInput(Space A) guard must admit");
    let live_guard_ac = plane
        .fence_canonical_effect(
            live_human_personal.auth().clone(),
            live_ctx_ac,
            CanonicalEffect::ChatInputWithSpaces(vec![revocable_space_id.clone()]),
        )
        .await
        .expect("live ChatInputWithSpaces([Space C]) guard must admit while Space C is granted");
    let mgmt_c = fixture
        .control
        .admit_space_management(
            AccountContext::new(live_human_personal.auth().clone(), budget()),
            created_space_c.value.history.clone(),
        )
        .await
        .expect("owner must admit Space C management");
    fixture
        .control
        .change_space_lifecycle(
            mgmt_c,
            SpaceLifecycleChange {
                command: key(9, 11),
                lifecycle: SpaceLifecycle::Archived,
                expected: ControlRevision::new(0).unwrap(),
            },
        )
        .await
        .expect("archiving Space C must succeed and fire Space C revocation");
    let revoked_append = fixture
        .canonical
        .append_chat(
            live_guard_ac,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(9, 12),
                    hash: digest(9, 12),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread_s9.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Cross-space input after Space C revoke".into()),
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
        .await;
    assert!(
        matches!(
            revoked_append,
            Err(notarium_core::error::PortError::Cancelled(_))
        ),
        "pg={pg}: ChatInputWithSpaces([Space C]) must cancel after Space C revocation, got {revoked_append:?}"
    );
    let surviving_append = fixture
        .canonical
        .append_chat(
            live_guard_a,
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(9, 13),
                    hash: digest(9, 13),
                },
                preconditions: Preconditions::default(),
                input: AppendChat {
                    thread: thread_s9,
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Single-space input survives Space C revoke".into()),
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
        .await;
    assert!(
        surviving_append.is_ok(),
        "pg={pg}: plain ChatInput(Space A) must still succeed after unrelated Space C revocation: {surviving_append:?}"
    );

    // =========================================================================
    // Scenarios 10 & 11: Persisted FolderChangeEffects + Unified Folder No-Op
    //                    across Move/Rename/RenameProject + Replay + contains_project.
    // =========================================================================
    let root_ref = FolderRef {
        space_id: personal.scope().space_id.clone(),
        folder_id: personal_rec.root_folder_id.clone(),
    };
    fixture
        .canonical
        .mark_project(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &root_ref,
                MarkProject {
                    folder: personal_rec.root_folder_id.clone(),
                    project_slug: "home-root".into(),
                    display_name: None,
                },
            )
            .await,
        )
        .await
        .unwrap();
    let seq_before_root_rename = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    let root_renamed = fixture
        .canonical
        .rename_project(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &root_ref,
                RenameProject {
                    folder: personal_rec.root_folder_id.clone(),
                    project_slug: Some("home-renamed".into()),
                    display_name: Some("Home Renamed".into()),
                },
            )
            .await,
        )
        .await
        .unwrap();
    let root_rename_seq = root_renamed
        .receipt()
        .expect("distinct root rename_project must commit")
        .seq();
    let ChangeReadResult::Log(root_log) = fixture
        .canonical
        .read_changes(
            personal.clone(),
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: personal.scope().clone(),
                    after: seq_before_root_rename,
                },
                through: root_rename_seq,
                limit: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected change log page");
    };
    let root_change = root_log
        .changes
        .iter()
        .find(|c| c.entity == EntityId::Folder(personal_rec.root_folder_id.clone()))
        .expect("root rename_project change_log row");
    assert_eq!(
        root_change.folder_effects,
        FolderChangeEffects {
            physical_path_changed: false,
            project_boundary_changed: false,
            project_metadata_changed: true,
        },
        "pg={pg}: metadata-only root rename_project must emit physical_path_changed=false"
    );

    // Intra-project vs cross-project `move_folder` `folder_effects`.
    let sub_a = FolderId::from_bytes([0xE5, 10, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let sub_b = FolderId::from_bytes([0xE5, 10, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    for (fid, slug) in [(&sub_a, "fx-sub-a"), (&sub_b, "fx-sub-b")] {
        fixture
            .canonical
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: personal.scope().clone(),
                active_epoch: personal_rec.active_epoch,
                folder_id: fid.clone(),
                parent: Some(p1.clone()),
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
    let sub_a_ref = FolderRef {
        space_id: personal.scope().space_id.clone(),
        folder_id: sub_a.clone(),
    };
    let seq_before_intra = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    let intra_moved = fixture
        .canonical
        .move_folder(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &sub_a_ref,
                MoveFolder {
                    folder: sub_a.clone(),
                    new_parent: Some(sub_b.clone()),
                },
            )
            .await,
        )
        .await
        .unwrap();
    let intra_seq = intra_moved.receipt().unwrap().seq();
    let ChangeReadResult::Log(intra_log) = fixture
        .canonical
        .read_changes(
            personal.clone(),
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: personal.scope().clone(),
                    after: seq_before_intra,
                },
                through: intra_seq,
                limit: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected intra-project change log");
    };
    let intra_change = intra_log
        .changes
        .iter()
        .find(|c| c.entity == EntityId::Folder(sub_a.clone()))
        .unwrap();
    assert_eq!(
        intra_change.folder_effects,
        FolderChangeEffects {
            physical_path_changed: true,
            project_boundary_changed: false,
            project_metadata_changed: false,
        },
        "pg={pg}: intra-project move_folder must set physical_path_changed=true, project_boundary_changed=false"
    );

    let cross_moved = fixture
        .canonical
        .move_folder(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &sub_a_ref,
                MoveFolder {
                    folder: sub_a.clone(),
                    new_parent: Some(p2.clone()),
                },
            )
            .await,
        )
        .await
        .unwrap();
    let cross_seq = cross_moved.receipt().unwrap().seq();
    let ChangeReadResult::Log(cross_log) = fixture
        .canonical
        .read_changes(
            personal.clone(),
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: personal.scope().clone(),
                    after: intra_seq,
                },
                through: cross_seq,
                limit: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected cross-project change log");
    };
    let cross_change = cross_log
        .changes
        .iter()
        .find(|c| c.entity == EntityId::Folder(sub_a.clone()))
        .unwrap();
    assert_eq!(
        cross_change.folder_effects,
        FolderChangeEffects {
            physical_path_changed: true,
            project_boundary_changed: true,
            project_metadata_changed: false,
        },
        "pg={pg}: cross-project move_folder must set physical_path_changed=true, project_boundary_changed=true"
    );

    // Unified MCP no-op on rename_folder, move_folder, rename_project: 0 new SpaceSeq + replay after rename!
    let seq_before_noops = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    let noop_rename_args = json!({ "folder": "peer/fx-sub-a", "name": "fx-sub-a" });
    let noop_rename = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(11, 1), 11, 1, None),
            "rename_folder",
            noop_rename_args.clone(),
        )
        .await
        .expect("no-op rename_folder must succeed");
    assert_eq!(
        noop_rename.structured_content["outcome"],
        json!("unchanged")
    );
    let noop_move_args = json!({ "folder": "peer/fx-sub-a", "toFolder": "peer" });
    let noop_move = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(11, 2), 11, 2, None),
            "move_folder",
            noop_move_args.clone(),
        )
        .await
        .expect("no-op move_folder must succeed");
    assert_eq!(noop_move.structured_content["outcome"], json!("unchanged"));
    assert_eq!(
        fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_before_noops,
        "pg={pg}: initial no-op rename_folder and move_folder must allocate 0 new SpaceSeq"
    );
    // Also create a parent folder containing a nested project and verify its
    // no-op `move_folder` preserves `contains_project` across a later rename replay.
    let proj_parent_id = FolderId::from_bytes([0xE5, 11, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let nested_proj_id = FolderId::from_bytes([0xE5, 11, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    let personal_actor = personal.auth().principal().clone();
    let personal_epoch = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .active_epoch;
    let personal_root = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .root_folder_id;
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_epoch,
            folder_id: proj_parent_id.clone(),
            parent: Some(personal_root.clone()),
            slug: "fx-wrap".into(),
            display_name: "fx-wrap".into(),
            is_project: false,
            project_slug: None,
            actor: personal_actor.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal.scope().clone(),
            active_epoch: personal_epoch,
            folder_id: nested_proj_id,
            parent: Some(proj_parent_id.clone()),
            slug: "fx-inner-proj".into(),
            display_name: "fx-inner-proj".into(),
            is_project: true,
            project_slug: Some("fx-inner-proj".into()),
            actor: personal_actor,
            timestamp: None,
        })
        .await
        .unwrap();
    let seq_after_wrap_setup = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    let noop_wrap_move_args = json!({ "folder": "fx-wrap", "toFolder": "" });
    let noop_wrap_move = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(11, 4), 11, 4, None),
            "move_folder",
            noop_wrap_move_args.clone(),
        )
        .await
        .expect("no-op move_folder on folder containing nested project must succeed");
    assert_eq!(
        noop_wrap_move.structured_content["outcome"],
        json!("unchanged")
    );
    let noop_rp = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(11, 3), 11, 3, None),
            "rename_project",
            json!({ "project": format!("{}/peer", personal_rec.slug), "displayName": "peer", "slug": "peer" }),
        )
        .await
        .expect("no-op rename_project must succeed");
    assert_eq!(noop_rp.structured_content["outcome"], json!("unchanged"));
    assert_eq!(
        fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_after_wrap_setup,
        "pg={pg}: no-op rename_folder, move_folder, rename_project must allocate 0 new SpaceSeq"
    );
    // Perform real renames afterward, then replay the original no-op command keys.
    fixture
        .canonical
        .rename_folder(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &sub_a_ref,
                RenameFolder {
                    folder: sub_a.clone(),
                    name: "fx-sub-a-later".into(),
                },
            )
            .await,
        )
        .await
        .unwrap();
    let wrap_ref = FolderRef {
        space_id: personal.scope().space_id.clone(),
        folder_id: proj_parent_id.clone(),
    };
    fixture
        .canonical
        .rename_folder(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &wrap_ref,
                RenameFolder {
                    folder: proj_parent_id.clone(),
                    name: "fx-wrap-later".into(),
                },
            )
            .await,
        )
        .await
        .unwrap();
    let seq_after_real_rename = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    assert!(seq_after_real_rename > seq_after_wrap_setup);
    let replayed_noop = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(11, 1), 11, 1, None),
            "rename_folder",
            noop_rename_args,
        )
        .await
        .expect("replaying original no-op rename_folder after later rename must succeed");
    assert_eq!(
        replayed_noop.structured_content["outcome"],
        json!("unchanged")
    );
    let replayed_noop_move = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(11, 2), 11, 2, None),
            "move_folder",
            noop_move_args,
        )
        .await
        .expect("replaying original no-op move_folder after later rename must succeed");
    assert_eq!(
        replayed_noop_move.structured_content["outcome"],
        json!("unchanged")
    );
    let replayed_noop_wrap_move = local
        .registry
        .call_tool(
            in_app_ctx(&local, make_run(11, 4), 11, 4, None),
            "move_folder",
            noop_wrap_move_args,
        )
        .await
        .expect("replaying original no-op move_folder on project-containing folder after rename must succeed");
    assert_eq!(
        replayed_noop_wrap_move.structured_content["outcome"],
        json!("unchanged")
    );
    assert_eq!(
        replayed_noop_wrap_move.structured_content["folderId"],
        json!(proj_parent_id.to_string())
    );
    assert_eq!(
        fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_after_real_rename,
        "pg={pg}: replaying no-op receipts must allocate 0 new SpaceSeq"
    );
    // Also verify directly at the Canonical port that a receipt-only no-op
    // `move_folder` on a folder containing a nested project preserves
    // `contains_project == true` when replayed after a subsequent real rename.
    let direct_noop_move = change(
        &fixture.canonical,
        &personal,
        &wrap_ref,
        MoveFolder {
            folder: proj_parent_id.clone(),
            new_parent: Some(personal_root.clone()),
        },
    )
    .await;
    let first_direct_noop = fixture
        .canonical
        .move_folder(personal.clone(), direct_noop_move.clone())
        .await
        .expect("direct canonical no-op move_folder must succeed");
    assert!(
        matches!(
            first_direct_noop,
            notarium_core::ports::FolderWriteOutcome::Unchanged {
                replayed: false,
                ..
            }
        ),
        "pg={pg}: initial direct no-op move_folder must be Unchanged(replayed=false)"
    );
    assert!(
        first_direct_noop.value().contains_project,
        "pg={pg}: initial direct no-op move_folder must report contains_project=true"
    );
    assert_eq!(
        fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_after_real_rename,
        "pg={pg}: direct canonical no-op move_folder must allocate 0 SpaceSeq"
    );
    fixture
        .canonical
        .rename_folder(
            personal.clone(),
            change(
                &fixture.canonical,
                &personal,
                &wrap_ref,
                RenameFolder {
                    folder: proj_parent_id.clone(),
                    name: "fx-wrap-direct-later".into(),
                },
            )
            .await,
        )
        .await
        .unwrap();
    let seq_after_second_rename = fixture
        .canonical
        .read_space(&personal.scope().space_id)
        .await
        .unwrap()
        .last_seq;
    assert!(seq_after_second_rename > seq_after_real_rename);
    let replayed_direct_noop = fixture
        .canonical
        .move_folder(personal.clone(), direct_noop_move)
        .await
        .expect("replaying direct canonical no-op move_folder after later rename must succeed");
    assert!(
        matches!(
            replayed_direct_noop,
            notarium_core::ports::FolderWriteOutcome::Unchanged { replayed: true, .. }
        ),
        "pg={pg}: replayed direct no-op move_folder must return Unchanged(replayed=true)"
    );
    assert!(
        replayed_direct_noop.value().contains_project,
        "pg={pg}: replayed direct no-op move_folder must preserve contains_project=true"
    );
    assert_eq!(
        fixture
            .canonical
            .read_space(&personal.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        seq_after_second_rename,
        "pg={pg}: replaying direct canonical no-op move_folder must allocate 0 SpaceSeq"
    );

    // =========================================================================
    // Scenario 12: Header-first display, optional `space` on `get_note` for
    //              duplicate NoteId across Spaces, and strict v1-only IDs.
    // =========================================================================
    let dup_note_id = NoteId::from_bytes([0xE5, 12, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let large_body = format!(
        "# Duplicate Space A\n\n{}\n",
        "Long paragraph content for header-first truncation verification. ".repeat(120)
    );
    fixture
        .canonical
        .create_note(
            personal.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: personal.scope().clone(),
                    actor: actor.clone(),
                    key: key(12, 1),
                    hash: digest(12, 1),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: dup_note_id.clone(),
                    parent: Some(p1.clone()),
                    slug: "dup-id-a".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: large_body,
                },
            },
        )
        .await
        .unwrap();
    fixture
        .canonical
        .create_note(
            shared.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: shared.scope().clone(),
                    actor: actor.clone(),
                    key: key(12, 2),
                    hash: digest(12, 2),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: dup_note_id.clone(),
                    parent: Some(shared_work.clone()),
                    slug: "dup-id-b".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Duplicate Space B\n\nDistinct Space B body.\n".into(),
                },
            },
        )
        .await
        .unwrap();

    let got_dup_a = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, make_run(12, 3), 12, 3, None),
            "get_note",
            json!({ "ref": dup_note_id, "space": personal_rec.slug }),
        )
        .await
        .expect("get_note with explicit primary space must disambiguate duplicate NoteId");
    assert!(
        got_dup_a.structured_content["content"]
            .as_str()
            .unwrap()
            .contains("Duplicate Space A")
    );
    // Header-first display under tight budget preserves noteId + versionToken!
    let rendered_tight = got_dup_a.bounded_display_for_test(512, 512);
    assert!(
        rendered_tight.contains(dup_note_id.as_str()),
        "pg={pg}: header-first truncated display must preserve noteId: {rendered_tight}"
    );
    let version_token = got_dup_a.structured_content["versionToken"]
        .as_str()
        .unwrap();
    assert!(
        rendered_tight.contains(version_token),
        "pg={pg}: header-first truncated display must preserve versionToken: {rendered_tight}"
    );

    let dup_b_auth = make_run(12, 4);
    let got_dup_b = local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, dup_b_auth.clone(), 12, 4, None),
            "get_note",
            json!({ "ref": dup_note_id, "space": shared_rec.slug }),
        )
        .await
        .expect("get_note with explicit foreign space must disambiguate duplicate NoteId");
    assert!(
        got_dup_b.structured_content["content"]
            .as_str()
            .unwrap()
            .contains("Distinct Space B body.")
    );
    assert!(dup_b_auth.taint().has_external_read());
    assert!(got_dup_b.egress.disclosed_notes.contains(&NoteRef {
        space_id: shared.scope().space_id.clone(),
        note_id: dup_note_id.clone(),
    }));

    // Unrecognized/unconsented space collapses to ResourceNotFound with zero taint.
    let unknown_space_auth = make_run(12, 5);
    let (unknown_space_err, unknown_space_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, unknown_space_auth.clone(), 12, 5, None),
            "get_note",
            json!({ "ref": dup_note_id, "space": "no-such-space-slug" }),
        )
        .await
        .err()
        .expect("get_note with unknown space must fail ResourceNotFound");
    assert_eq!(
        unknown_space_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(unknown_space_egress.is_empty());
    assert!(!unknown_space_auth.taint().has_external_read());

    // Explicit consented foreign Active Space miss MUST commit TAINT_EXTERNAL_SPACE
    // and foreign `folder_scopes` (Two-Phase Space Boundary Gate parity).
    let foreign_miss_auth = make_run(12, 7);
    let missing_note_id = NoteId::from_bytes([0xE5, 12, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
    let (foreign_miss_err, foreign_miss_egress) = *local
        .registry
        .call_tool_with_egress_for_test(
            in_app_ctx(&local, foreign_miss_auth.clone(), 12, 7, None),
            "get_note",
            json!({ "ref": missing_note_id, "space": shared_rec.slug }),
        )
        .await
        .err()
        .expect("get_note miss in consented foreign space must return ResourceNotFound");
    assert_eq!(
        foreign_miss_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        foreign_miss_auth.taint().has_external_read(),
        "pg={pg}: get_note miss in consented foreign Space must commit TAINT_EXTERNAL_SPACE"
    );
    assert!(
        foreign_miss_egress
            .spaces()
            .contains(&shared.scope().space_id),
        "pg={pg}: get_note miss in consented foreign Space must record foreign folder_scopes, got {foreign_miss_egress:?}"
    );

    // Strict v1-only ID rejection across MCP (`get_note` with former legacy
    // 12-char URL-safe and 16-char hex ID formats must fail specifically with InvalidId).
    for (idx, legacy_id) in ["Az09_-bcDE12", "0123456789abcdef"].into_iter().enumerate() {
        let legacy_id_err = local
            .registry
            .call_tool(
                in_app_ctx(&local, make_run(12, 6 + idx as u8), 12, 6 + idx as u8, None),
                "get_note",
                json!({ "ref": legacy_id }),
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("legacy ID {legacy_id} must fail validation"));
        assert!(
            matches!(
                legacy_id_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidId
            ),
            "pg={pg}: legacy ID {legacy_id} must fail with ValidationReason::InvalidId, got {legacy_id_err:?}"
        );
    }

    fixture.close().await;
}
