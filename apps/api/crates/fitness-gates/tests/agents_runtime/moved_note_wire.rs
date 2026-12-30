use super::{runtime_ability_cases as wire, *};
use notarium_canonical::CreateFolderSpec;
use notarium_core::{
    auth::{ChatAudience, SpaceKind},
    classes::{CanonicalChatContent, ClassEgressFence, DocClass, ProviderMessage, ProviderOrigin},
    error::ValidationReason,
    ports::{BranchEgressScope, ClassEgressScope},
    receipt::ReceiptSet,
};
use std::time::Duration;
use tokio::{net::TcpListener, time::timeout};

const TEXT: &str = "# Project note\n\nAn exact canonical carrier.\n";
const WIRE_DEADLINE: Duration = Duration::from_secs(15);

#[tokio::test]
async fn sqlite_provider_rejects_note_carried_from_old_project() {
    exercise(false).await;
}

#[tokio::test]
async fn postgres_provider_rejects_note_carried_from_old_project() {
    exercise(true).await;
}

async fn exercise(pg: bool) {
    let _fixture = support::AUTH_TEST_LOCK.lock().await;
    let fixture = RuntimeFixture::open_named(pg, "moved_note_wire").await;
    Box::pin(moved_note_history(&fixture)).await;
    fixture.close().await;
}

async fn moved_note_history(fixture: &RuntimeFixture) {
    let canonical = &fixture.canonical;
    let shared = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: wire::identity(fixture, &fixture.human, 18).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([18; 16]),
                    kind: SpaceKind::Shared,
                    name: "Moved note proof".into(),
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
    let scope = SpaceContext::new(human.auth().clone(), shared.history, budget()).unwrap();
    let space = &scope.scope().space_id;
    let actor = human.auth().principal();
    let project_a = FolderId::from_bytes([18; 16]);
    let project_b = FolderId::from_bytes([19; 16]);
    let folder = FolderId::from_bytes([20; 16]);
    let note = NoteId::from_bytes([18; 16]);
    let active_epoch = canonical.read_space(space).await.unwrap().active_epoch;
    for (folder_id, parent, slug) in [
        (project_a.clone(), None, "first"),
        (project_b.clone(), None, "second"),
        (folder.clone(), Some(project_a.clone()), "relocated"),
    ] {
        let is_project = parent.is_none();
        canonical
            .create_folder(CreateFolderSpec {
                scope: scope.scope().clone(),
                active_epoch,
                folder_id,
                parent,
                slug: slug.into(),
                display_name: slug.into(),
                is_project,
                project_slug: is_project.then(|| slug.into()),
                actor: actor.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    canonical
        .create_note(
            scope.clone(),
            mutation(
                &scope,
                18,
                CreateNote {
                    note: note.clone(),
                    parent: Some(folder.clone()),
                    slug: "disclosure".into(),
                    class: DocClass::UserDoc,
                    carrier: TEXT.into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();

    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = wire::loopback_provider(fixture, &human, &socket, 20, false).await;
    for (tag, target) in [
        (
            22,
            ProviderAttachmentTarget::Personal {
                owner: actor.clone(),
                space: space.clone(),
            },
        ),
        (23, ProviderAttachmentTarget::Space(space.clone())),
    ] {
        wire::approve_disclosure(
            fixture,
            &human,
            &local,
            tag,
            target,
            [DocClass::UserDoc].into(),
        )
        .await;
    }
    let selected = local
        .provider
        .select_provider(
            scope.clone(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(local.resource.id.clone()),
                model: Some(local.model.clone()),
                project: None,
            },
        )
        .await
        .unwrap();
    assert!(selected.project_only.is_none());
    let get = GetNote {
        note,
        revision: None,
        causal: CausalBasis::Exact(ReceiptSet::default()),
    };
    let first = canonical
        .get_note(scope.clone(), get.clone())
        .await
        .unwrap();
    assert_eq!(
        first.provenance.as_ref().unwrap().project.as_ref(),
        Some(&project_a)
    );
    let first_origin = first.document.origin();
    let classified = |note: NoteSnapshot| {
        ProviderMessage::Document(
            ClassEgressFence::provider(note.document, scope.auth(), &selected.policy).unwrap(),
        )
    };
    let mut first_scope = BranchEgressScope::default();
    first_scope.record_note_document(&first.document);
    let first_ref = first.document.reference().clone();
    let original = classified(first);
    send(
        &local.provider,
        &scope,
        &selected,
        &socket,
        21,
        original.clone(),
        TEXT,
    )
    .await;

    let (previous_model, summary_for_recheck) =
        persist_summary(canonical, &scope, 30, Some(project_a.clone()), first_scope).await;
    let classified_chat = |content| {
        ProviderMessage::Chat(
            ClassEgressFence::chat(content, scope.auth(), &selected.policy).unwrap(),
        )
    };
    let history = classified_chat(summary_for_recheck.clone());
    send(
        &local.provider,
        &scope,
        &selected,
        &socket,
        22,
        history.clone(),
        "Prior note summary.",
    )
    .await;

    let project_a_ref = notarium_core::model::FolderRef {
        space_id: space.clone(),
        folder_id: project_a.clone(),
    };
    let project_socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local_project_a =
        wire::loopback_provider(fixture, &human, &project_socket, 40, false).await;
    for (tag, target) in [
        (
            44,
            ProviderAttachmentTarget::Personal {
                owner: actor.clone(),
                space: space.clone(),
            },
        ),
        (48, ProviderAttachmentTarget::Project(project_a_ref.clone())),
    ] {
        wire::approve_disclosure(
            fixture,
            &human,
            &local_project_a,
            tag,
            target,
            [DocClass::UserDoc].into(),
        )
        .await;
    }
    let selected_project_a = local_project_a
        .provider
        .select_provider(
            scope.clone(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(local_project_a.resource.id.clone()),
                model: Some(local_project_a.model.clone()),
                project: Some(project_a_ref.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(selected_project_a.project_only, Some(project_a_ref));

    // A chat branch carrying a Space-wide class scope fails closed under a
    // project-confined provider policy before reaching the provider wire.
    let mut mismatched_scope = BranchEgressScope::default();
    mismatched_scope.class_scopes.insert(ClassEgressScope {
        space_id: first_ref.space_id.clone(),
        project: None,
        class: DocClass::UserDoc,
    });
    let (_, mismatched_summary) =
        persist_summary(canonical, &scope, 33, None, mismatched_scope).await;
    let classified_project_a = |content| {
        ProviderMessage::Chat(
            ClassEgressFence::chat(content, scope.auth(), &selected_project_a.policy).unwrap(),
        )
    };
    refuse_denied(
        &local_project_a.provider,
        &scope,
        &selected_project_a,
        23,
        classified_project_a(mismatched_summary),
    )
    .await;
    // Positive pre-move control: while the disclosed note still lives in `project_a`,
    // the project-A chat branch MUST succeed over the wire on `project_only(project_a)`.
    send(
        &local_project_a.provider,
        &scope,
        &selected_project_a,
        &project_socket,
        29,
        classified_project_a(summary_for_recheck.clone()),
        "Prior note summary.",
    )
    .await;

    canonical
        .move_folder(
            scope.clone(),
            mutation(
                &scope,
                19,
                MoveFolder {
                    folder,
                    new_parent: Some(project_b.clone()),
                },
            ),
        )
        .await
        .unwrap();
    // Stale direct document origin still fails with SourceMismatch even under Space-wide.
    refuse(&local.provider, &scope, &selected, 24, original).await;
    // Under a project_only(project_a) provider, both the uncompacted and compacted
    // chat branches referencing the moved note fail closed with AccessDenied before wire.
    refuse_denied(
        &local_project_a.provider,
        &scope,
        &selected_project_a,
        25,
        classified_project_a(previous_model.clone()),
    )
    .await;
    refuse_denied(
        &local_project_a.provider,
        &scope,
        &selected_project_a,
        26,
        classified_project_a(summary_for_recheck.clone()),
    )
    .await;
    assert!(
        timeout(Duration::from_millis(300), project_socket.accept())
            .await
            .is_err()
    );
    // Under Space-wide policy, the branch referencing the moved note resolves live
    // post-move project_b and remains sendable without false SourceMismatch refusal.
    send(
        &local.provider,
        &scope,
        &selected,
        &socket,
        28,
        history.clone(),
        "Prior note summary.",
    )
    .await;

    // Lifecycle check for the chat thread's OWN `project_folder` (`project_a`)
    // under Space-wide dispatch (even after its disclosed note moved to `project_b`):
    // Archive(project_a) -> allowed; Trash(project_a) -> blocked (0 HTTP requests);
    // Restore(project_a) -> allowed again.
    let project_a_rev = canonical
        .resolve_folder_path(scope.clone(), Some(project_a.clone()), String::new())
        .await
        .unwrap()
        .unwrap()
        .revision;
    let archived_a = canonical
        .set_project_archived(
            scope.clone(),
            Mutation {
                preconditions: Preconditions {
                    revision: Some(project_a_rev),
                    ..Preconditions::default()
                },
                ..mutation(
                    &scope,
                    41,
                    notarium_core::ports::SetProjectArchived {
                        folder: project_a.clone(),
                        archived: true,
                    },
                )
            },
        )
        .await
        .unwrap();
    send(
        &local.provider,
        &scope,
        &selected,
        &socket,
        42,
        history.clone(),
        "Prior note summary.",
    )
    .await;
    let unarchived_a = canonical
        .set_project_archived(
            scope.clone(),
            Mutation {
                preconditions: Preconditions {
                    revision: Some(archived_a.value.revision),
                    ..Preconditions::default()
                },
                ..mutation(
                    &scope,
                    43,
                    notarium_core::ports::SetProjectArchived {
                        folder: project_a.clone(),
                        archived: false,
                    },
                )
            },
        )
        .await
        .unwrap();
    let space_rec = canonical.read_space(space).await.unwrap();
    let (trashed_a_rev, _) = canonical
        .set_folder_lifecycle(
            scope.scope(),
            space_rec.active_epoch,
            &project_a,
            &unarchived_a.value.revision,
            notarium_core::model::Lifecycle::Trashed,
            actor,
            None,
        )
        .await
        .unwrap();
    let mut trashed_stream = local
        .provider
        .complete(scope.clone(), request(&selected, 44, history.clone()))
        .await
        .unwrap();
    let trashed_err = trashed_stream
        .next()
        .await
        .expect_err("chat bound to a trashed project must fail closed under Space-wide dispatch");
    assert!(
        matches!(
            trashed_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "expected ResourceNotFound for chat bound to trashed project_a, got {trashed_err:?}"
    );
    assert!(
        timeout(Duration::from_millis(300), socket.accept())
            .await
            .is_err(),
        "trashed chat project must fail before any provider HTTP request"
    );
    let space_rec = canonical.read_space(space).await.unwrap();
    canonical
        .set_folder_lifecycle(
            scope.scope(),
            space_rec.active_epoch,
            &project_a,
            &trashed_a_rev,
            notarium_core::model::Lifecycle::Active,
            actor,
            None,
        )
        .await
        .unwrap();
    send(
        &local.provider,
        &scope,
        &selected,
        &socket,
        45,
        history,
        "Prior note summary.",
    )
    .await;

    let fresh = canonical.get_note(scope.clone(), get).await.unwrap();
    assert_eq!(fresh.provenance.as_ref().unwrap().project, Some(project_b));
    assert!(matches!(
        (&first_origin, fresh.document.origin()),
        (ProviderOrigin::Note { revision: before, digest: old_digest, .. },
         ProviderOrigin::Note { revision: after, digest: new_digest, .. })
            if before == &after && old_digest == &new_digest
    ));
    assert_ne!(first_origin, fresh.document.origin());
    send(
        &local.provider,
        &scope,
        &selected,
        &socket,
        27,
        classified(fresh),
        TEXT,
    )
    .await;
}

fn mutation<T>(scope: &SpaceContext, tag: u8, input: T) -> Mutation<T> {
    Mutation {
        identity: CommandIdentity {
            scope: scope.scope().clone(),
            actor: scope.auth().principal().clone(),
            key: CommandKey::from_bytes([tag; 16]),
            hash: ContentDigest::from_bytes([tag; 32]),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

async fn persist_summary(
    canonical: &CanonicalStore,
    scope: &SpaceContext,
    tag: u8,
    project_folder: Option<FolderId>,
    egress_delta: BranchEgressScope,
) -> (CanonicalChatContent, CanonicalChatContent) {
    let thread = ChatThreadId::from_bytes([tag; 16]);
    let run = AgentRunId::from_bytes([tag; 16]);
    canonical
        .create_chat(
            scope.clone(),
            mutation(
                scope,
                tag,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    owner: scope.auth().principal().clone(),
                    title: "Note disclosure history".into(),
                    project_folder,
                },
            ),
        )
        .await
        .unwrap();
    let agent = SpaceContext::new(
        scope
            .auth()
            .for_agent_run(
                run.clone(),
                scope.scope().space_id.clone(),
                ChatAudience::Shared,
                scope.auth().spaces().clone(),
            )
            .unwrap(),
        scope.scope().clone(),
        budget(),
    )
    .unwrap();
    assert_eq!(
        canonical
            .claim_active_run(
                agent.clone(),
                ClaimChatRun {
                    thread: thread.clone(),
                    run: run.clone(),
                    expected_leaf: ThreadEntrySeq::ZERO,
                    previous_run: None
                },
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed,
    );
    let append = |parent,
                  kind,
                  text: &str,
                  compacts_through: Option<ThreadEntrySeq>,
                  egress_delta: Option<BranchEgressScope>| AppendChat {
        thread: thread.clone(),
        parent,
        kind,
        body: ChatInputBody::Text(text.into()),
        tool_calls: vec![],
        compacts_through,
        egress_delta,
        interruption: None,
        proposed_diff: None,
        proposed_effect: None,
        referenced_notes: vec![],
        tainted: false,
    };
    let model = canonical
        .append_chat(
            agent.clone(),
            mutation(
                &agent,
                tag + 1,
                append(
                    ThreadEntrySeq::ZERO,
                    ChatEntryKind::Model,
                    "I read the note.",
                    None,
                    Some(egress_delta),
                ),
            ),
        )
        .await
        .unwrap()
        .value;
    let read = async |seq| {
        canonical
            .read_chat_contents(
                agent.clone(),
                ChatContentRead {
                    thread: thread.clone(),
                    leaf: seq,
                    entries: vec![seq],
                },
            )
            .await
            .unwrap()
            .pop()
            .unwrap()
            .content
    };
    let model = read(model.seq).await;
    let summary = canonical
        .append_chat(
            agent.clone(),
            mutation(
                &agent,
                tag + 2,
                append(
                    model.entry,
                    ChatEntryKind::Compaction,
                    "Prior note summary.",
                    Some(model.entry),
                    None,
                ),
            ),
        )
        .await
        .unwrap()
        .value;
    let summary = read(summary.seq).await;
    canonical
        .finish_run_if_queue_empty(
            agent,
            ChatRunRequest {
                thread,
                expected_run: run,
            },
        )
        .await
        .unwrap();
    (model, summary)
}

fn request(selected: &ProviderSelection, tag: u8, content: ProviderMessage) -> CompletionRequest {
    CompletionRequest {
        intent: CommandKey::from_bytes([tag; 16]),
        selection: selected.clone(),
        messages: vec![CompletionMessage {
            role: CompletionRole::User,
            instruction: None,
            parts: vec![content],
            tool_calls: vec![],
            result_for: None,
        }],
        tools: vec![],
        budget: CompletionBudget {
            max_input_tokens: 4096,
            max_output_tokens: 256,
            max_tool_calls: 0,
        },
    }
}

async fn send(
    provider: &ProviderService,
    scope: &SpaceContext,
    selected: &ProviderSelection,
    socket: &TcpListener,
    tag: u8,
    content: ProviderMessage,
    expected: &str,
) {
    let wire = async {
        let (mut peer, request) = timeout(WIRE_DEADLINE, wire::read_request(socket))
            .await
            .unwrap();
        assert_eq!(request["messages"][0]["content"], expected);
        wire::send_ollama(
            &mut peer,
            json!({"role":"assistant","content":"Verified"}),
            "stop",
        )
        .await;
    };
    let response = async {
        let mut stream = provider
            .complete(scope.clone(), request(selected, tag, content))
            .await
            .unwrap();
        let mut finished = false;
        while let Some(event) = stream.next().await.unwrap() {
            finished |= matches!(event, CompletionEvent::Finished(CompletionFinish::Stop));
        }
        assert!(finished);
    };
    tokio::join!(wire, response);
}

async fn refuse_denied(
    provider: &ProviderService,
    scope: &SpaceContext,
    selected: &ProviderSelection,
    tag: u8,
    content: ProviderMessage,
) {
    let mut stream = provider
        .complete(scope.clone(), request(selected, tag, content))
        .await
        .unwrap();
    let error = stream
        .next()
        .await
        .expect_err("stale disclosure unexpectedly admitted");
    assert!(
        matches!(error, PortError::Domain(DomainError::AccessDenied)),
        "expected AccessDenied for project-confined moved-note branch, got {error:?}"
    );
}

async fn refuse(
    provider: &ProviderService,
    scope: &SpaceContext,
    selected: &ProviderSelection,
    tag: u8,
    content: ProviderMessage,
) {
    let mut stream = provider
        .complete(scope.clone(), request(selected, tag, content))
        .await
        .unwrap();
    let error = stream
        .next()
        .await
        .expect_err("stale disclosure unexpectedly admitted");
    assert!(matches!(
        error,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::SourceMismatch
    ));
}
