//! Exercise the session, MCP and provider boundaries over the same live tree.
use std::{sync::atomic::Ordering, time::Duration};

use notarium_agents::chats::{AgentRunSupervisor, ChatRunOptions, ExclusiveDataRoot};
use notarium_core::{
    auth::{AuthenticatedCredential, ChatAudience},
    classes::DocClass,
    model::FolderRef,
};
use tokio::{net::TcpListener, time::timeout};

use super::{
    moved_folder_cases::wait_idle,
    project_tree::{ProjectTree, change, mutation, owner, shared_history},
    real_reads::{ProjectorHarness, wait_projected},
    runtime_ability_cases::{
        LoopbackProvider, approve_disclosure, identity, loopback_provider, read_request,
        send_ollama,
    },
    *,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_project_sessions_sqlite() {
    Box::pin(exercise(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_project_sessions_pg() {
    Box::pin(exercise(true)).await;
}

async fn exercise(pg: bool) {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    let fixture = RuntimeFixture::open_named(pg, "mcp_nested_sessions").await;
    let ctx = fixture.personal_scope().await;
    let (harness, _, search) =
        ProjectorHarness::bind_reads(&fixture, "proj_nested_sessions", ctx.scope()).await;
    let store = &fixture.canonical;
    let slug = store.read_space(&ctx.scope().space_id).await.unwrap().slug;
    let unmarked = call(
        &fixture,
        &fixture.human,
        1,
        "start_session",
        json!({"project":slug}),
    )
    .await;
    assert!(matches!(
        unmarked,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    let tree = ProjectTree::create(store, &ctx).await;
    wait_projected(&fixture, &ctx).await;
    let session = Box::pin(addresses(&fixture, &ctx, &tree, &slug)).await;
    Box::pin(profile_search(&fixture, &ctx, &tree, &slug)).await;
    tree.archive_team(store, &ctx, true).await;
    Box::pin(chat_projects(&fixture, &ctx, &tree, &slug)).await;
    tree.archive_team(store, &ctx, false).await;
    Box::pin(concurrent_bootstrap(&fixture, &ctx, &tree, &slug)).await;

    tree.move_docs(store, &ctx).await;
    wait_projected(&fixture, &ctx).await;
    let moved = call(
        &fixture,
        &fixture.human,
        39,
        "list_notes",
        json!({"session":session,"path":"API"}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(moved["folderPage"]["folderPath"], "Other/Box/Docs/API");
    assert_eq!(
        moved["folderPage"]["createWith"]["project"],
        format!("{slug}/con")
    );

    search.shutdown().await;
    harness.shutdown().await;
    fixture.close().await;
}

fn pin(account: &AccountContext, project: &FolderRef) -> AccountContext {
    AccountContext::new(
        account.auth().restrict_to_project(project).unwrap(),
        budget(),
    )
}

async fn profile_search(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    slug: &str,
) {
    for key in [101, 102] {
        let profile = CreateNote {
            note: NoteId::from_bytes([key; 16]),
            parent: Some(tree.docs.folder_id.clone()),
            slug: format!("profile-{key}"),
            class: DocClass::Profile,
            carrier: "Privateprofileword".into(),
            folder_page: false,
        };
        fixture
            .canonical
            .create_note(ctx.clone(), mutation(ctx, profile))
            .await
            .unwrap();
    }
    wait_projected(fixture, ctx).await;
    let query = json!({"query":"Privateprofileword","class":"profile","limit":1});
    let unbound = call(fixture, &fixture.human, 18, "search", query.clone())
        .await
        .unwrap()
        .structured_content;
    assert_eq!(unbound["results"].as_array().unwrap().len(), 1);
    for (key, handle) in [(19, format!("{slug}/con")), (20, format!("{slug}/team"))] {
        let mut selected = query.clone();
        selected["project"] = json!(handle);
        let results = call(fixture, &fixture.human, key, "search", selected)
            .await
            .unwrap()
            .structured_content;
        assert_eq!(results["results"], json!([]));
        assert_eq!(results["truncated"], false);
    }
}

async fn addresses(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    slug: &str,
) -> EpisodeId {
    let human = &fixture.human;
    let store = &fixture.canonical;
    let start = |key, args| call(fixture, human, key, "start_session", args);
    let unbound = start(2, json!({})).await.unwrap().structured_content;
    assert!(unbound.get("project").is_none());
    for (key, address) in [(3, slug.to_owned()), (4, format!("{slug}/home"))] {
        let session = start(key, json!({"project":address}))
            .await
            .unwrap()
            .structured_content;
        assert_eq!(session["project"]["id"], json!(tree.root.folder_id));
        assert_eq!(session["project"]["name"], "Home");
        assert_eq!(session["project"]["folderPage"]["folderPath"], "");
    }
    let old = format!("{slug}/team-docs");
    let direct = format!("{slug}/con");
    let original = start(5, json!({"project":old}))
        .await
        .unwrap()
        .structured_content;
    // The logical slug is independent of the physical directory "Docs".
    for (key, project, name) in [(6, &old, "Guide docs"), (7, &direct, "Reference")] {
        call(
            fixture,
            human,
            key,
            "rename_project",
            json!({"project":project,"slug":"con","displayName":name}),
        )
        .await
        .unwrap();
    }
    store
        .ensure_folder_path(
            ctx.clone(),
            mutation(
                ctx,
                EnsureFolderPath {
                    base: Some(tree.docs.folder_id.clone()),
                    path: "API".into(),
                },
            ),
        )
        .await
        .unwrap();
    wait_projected(fixture, ctx).await;
    for (key, address, path) in [(8, old.as_str(), "API"), (9, slug, "Team/Docs/API")] {
        let page = call(
            fixture,
            human,
            key,
            "list_notes",
            json!({"project":address,"path":path}),
        )
        .await
        .unwrap()
        .structured_content;
        assert_eq!(
            page["folderPage"]["createWith"],
            json!({
                "project":direct, "path":"API", "folderPage":true
            })
        );
    }
    let resumed = start(10, json!({"session":{"id":original["session"]["id"]}}))
        .await
        .unwrap()
        .structured_content;
    assert_eq!(resumed["project"]["id"], json!(tree.docs.folder_id));
    assert_eq!(resumed["project"]["name"], "Reference");
    assert_eq!(resumed["project"]["slug"], "con");
    let docs = pin(human, &tree.docs);
    let scoped = call(
        fixture,
        &docs,
        11,
        "start_session",
        json!({"project":direct}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(scoped["project"]["folderPage"]["folderPath"], "Docs");
    assert_eq!(scoped["project"]["index"]["folders"][0]["path"], "Docs/API");

    let rename = || {
        call(
            fixture,
            human,
            12,
            "rename_project",
            json!({"project":slug,"slug":"home-base","displayName":"Workspace"}),
        )
    };
    rename().await.unwrap();
    rename().await.unwrap();
    let projects = call(fixture, human, 13, "get_my_projects", json!({}))
        .await
        .unwrap()
        .structured_content;
    let root = projects["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["projectId"] == json!(tree.root.folder_id))
        .unwrap();
    assert_eq!(root["handle"], slug);
    assert_eq!(root["slug"], "home-base");
    assert_eq!(root["name"], "Workspace");
    call(
        fixture,
        human,
        14,
        "delete_note",
        json!({"ref":tree.covers[0]}),
    )
    .await
    .unwrap();
    wait_projected(fixture, ctx).await;
    let root = call(
        fixture,
        human,
        15,
        "list_notes",
        json!({"project":format!("{slug}/home"),"limit":1}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        root["folderPage"]["createWith"],
        json!({
            "project":slug, "path":"", "folderPage":true
        })
    );
    // Both addresses select the same ID. Omitting the selector switches to
    // the Space directory, even though its physical folder ID is identical.
    let cursor = root["nextCursor"].as_str().unwrap();
    let unbound = call(
        fixture,
        human,
        16,
        "list_notes",
        json!({"cursor":cursor,"limit":1}),
    )
    .await;
    assert!(
        matches!(unbound, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
        if diagnostic.reason == notarium_core::error::ValidationReason::CursorScopeMismatch)
    );
    let next = call(
        fixture,
        human,
        17,
        "list_notes",
        json!({
            "project":slug,"cursor":cursor,"limit":1,
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_ne!(root["items"][0]["noteId"], next["items"][0]["noteId"]);
    assert_eq!(next["total"], 6);
    EpisodeId::parse(original["session"]["id"].as_str().unwrap()).unwrap()
}

async fn chat_projects(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    slug: &str,
) {
    let owner = fixture.human.auth().principal().clone();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(fixture, &fixture.human, &listener, 151, true).await;
    // Even broad provider consent must preserve the thread's exact project.
    approve_disclosure(
        fixture,
        &fixture.human,
        &local,
        155,
        ProviderAttachmentTarget::Personal {
            owner: owner.clone(),
            space: ctx.scope().space_id.clone(),
        },
        [DocClass::UserDoc].into(),
    )
    .await;
    // The full path names a parent that a later Docs-only provider may not see.
    // A project-relative path can travel with just the note's project witness.
    for (tag, project, path) in [
        (191, None, "Team/Docs/guide.md"),
        (192, Some(&tree.docs), "Docs/guide.md"),
    ] {
        let account = project.map_or_else(|| fixture.human.clone(), |p| pin(&fixture.human, p));
        let run = fixture
            .human
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([tag; 16]),
                ctx.scope().space_id.clone(),
                ChatAudience::Personal,
                account.auth().spaces().clone(),
            )
            .unwrap();
        let result = local
            .registry
            .call_tool(
                McpInvocationContext {
                    account: AccountContext::new(run, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: local.resource.id.clone(),
                        model: local.model.clone(),
                        primary_project: project.cloned(),
                    },
                    request_key: CommandKey::from_bytes([tag; 16]),
                },
                "get_note",
                json!({"ref":tree.notes[2],"responseFormat":"concise"}),
            )
            .await
            .unwrap();
        assert_eq!(result.structured_content["path"], path);
        assert_eq!(
            result
                .egress
                .folder_scopes
                .contains(&notarium_core::ports::FolderEgressScope {
                    space_id: ctx.scope().space_id.clone(),
                    project: None,
                }),
            project.is_none()
        );
    }
    let supervisor = AgentRunSupervisor::new_local(
        local.registry.clone(),
        fixture.revocations.clone(),
        ExclusiveDataRoot::attest_open_writer(),
    );
    let options = ChatRunOptions {
        provider: Some(local.resource.id.clone()),
        model: Some(local.model.clone()),
        ..ChatRunOptions::default()
    };
    let chat = ProjectChat {
        fixture,
        listener,
        supervisor,
        options,
    };
    for (tag, project, name) in [
        (201, None, "get_my_projects"),
        (202, Some(&tree.root), "get_my_projects"),
        (203, Some(&tree.docs), "list_notes"),
        (204, Some(&tree.team), "list_notes"),
    ] {
        let (tool, _, _) = chat.turn(ctx, tag, project, name, json!({})).await;
        if name == "get_my_projects" {
            assert!(tool.contains(tree.root.folder_id.as_str()), "{tool}");
            assert!(tool.contains("Workspace"), "{tool}");
            assert!(tool.contains(&format!("\"handle\": \"{slug}\"")), "{tool}");
            assert!(!tool.contains(&format!("{slug}/home-base")), "{tool}");
            assert_eq!(
                tool.contains(&format!("{slug}/con")),
                project.is_none(),
                "{tool}"
            );
            for nested in tree.projects().into_iter().skip(1) {
                assert_eq!(
                    tool.contains(nested.folder_id.as_str()),
                    project.is_none() && nested != &tree.team,
                    "{tool}"
                );
            }
        } else {
            for (i, id) in tree.notes.iter().enumerate() {
                let allowed = if project == Some(&tree.team) {
                    matches!(i, 1 | 5)
                } else {
                    i == 2
                };
                assert_eq!(tool.contains(id.as_str()), allowed, "{tool}");
            }
            if project == Some(&tree.docs) {
                assert!(tool.contains("Docs/guide.md"), "{tool}");
                assert!(!tool.contains("Team/"), "{tool}");
                assert!(!tool.contains(tree.team.folder_id.as_str()), "{tool}");
            } else {
                assert!(!tool.contains(tree.docs.folder_id.as_str()), "{tool}");
            }
        }
    }
    Box::pin(chat.shared_transitions(&local)).await;
    chat.supervisor.shutdown();
}

struct ProjectChat<'a> {
    fixture: &'a RuntimeFixture,
    listener: TcpListener,
    supervisor: AgentRunSupervisor,
    options: ChatRunOptions,
}

impl ProjectChat<'_> {
    async fn submit(
        &self,
        ctx: &SpaceContext,
        thread: &ChatThreadId,
        tag: u8,
        head: ThreadEntrySeq,
    ) -> ThreadEntrySeq {
        let submission = self
            .supervisor
            .enqueue_input(
                AccountContext::new(ctx.auth().clone(), budget()),
                SubmitUserChatInput {
                    identity: mutation(ctx, ()).identity,
                    thread: thread.clone(),
                    id: PendingInputId::from_bytes([tag; 16]),
                    expected_leaf: head,
                    body: "Which resources can I see?".into(),
                    mentions_agent: false,
                },
                self.options.clone(),
            )
            .await
            .unwrap();
        assert!(submission.run.is_some());
        let SubmitUserChatOutcome::Appended(input) = submission.outcome else {
            panic!("expected an appended user entry")
        };
        input.value.seq
    }

    async fn turn(
        &self,
        ctx: &SpaceContext,
        tag: u8,
        project: Option<&FolderRef>,
        name: &str,
        args: Value,
    ) -> (String, ChatThreadId, ThreadEntrySeq) {
        let thread = ChatThreadId::from_bytes([tag; 16]);
        self.fixture
            .canonical
            .create_chat(
                ctx.clone(),
                mutation(
                    ctx,
                    CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: ctx.auth().principal().clone(),
                        project_folder: project.map(|p| p.folder_id.clone()),
                        title: "Browse the selected project".into(),
                    },
                ),
            )
            .await
            .unwrap();
        self.submit(ctx, &thread, tag, ThreadEntrySeq::ZERO).await;
        let (mut socket, _) = timeout(Duration::from_secs(15), read_request(&self.listener))
            .await
            .unwrap();
        send_ollama(
            &mut socket,
            json!({"role":"assistant","tool_calls":[{"function":{
                "index":0,"name":name,"arguments":args
            }}]}),
            "tool_calls",
        )
        .await;
        drop(socket);
        let (mut socket, wire) = timeout(Duration::from_secs(15), read_request(&self.listener))
            .await
            .unwrap();
        let tool = wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["role"] == "tool")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        send_ollama(
            &mut socket,
            json!({"role":"assistant","content":"Done."}),
            "stop",
        )
        .await;
        drop(socket);
        let head = wait_idle(self.fixture, ctx, &thread).await;
        (tool.to_owned(), thread, head)
    }

    async fn shared_transitions(&self, local: &LoopbackProvider) {
        // Only a Shared Space can require a project attachment as well as
        // personal consent. Keep this tree independent of the bootstrap race.
        let history = shared_history(self.fixture).await;
        let reads = self.fixture.projections.real.get().unwrap();
        reads.search.start_space(history.clone()).unwrap();
        let ctx = owner(&self.fixture.control, history).await;
        let store = &self.fixture.canonical;
        let tree = ProjectTree::create(store, &ctx).await;
        let human = AccountContext::new(ctx.auth().clone(), budget());
        assert!(human.auth().can_access_space_wide(&tree.team.space_id));
        let approve = |tag, target| {
            approve_disclosure(
                self.fixture,
                &human,
                local,
                tag,
                target,
                [DocClass::UserDoc].into(),
            )
        };
        approve(
            161,
            ProviderAttachmentTarget::Personal {
                owner: human.auth().principal().clone(),
                space: tree.team.space_id.clone(),
            },
        )
        .await;
        let [_, team, docs, _, _, loose] = &tree.notes;
        let original = store
            .get_note(
                ctx.clone(),
                GetNote {
                    note: loose.clone(),
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .unwrap();
        let revision = original.document.revision();
        assert_eq!(
            original.provenance.unwrap().project.as_ref(),
            Some(&tree.team.folder_id)
        );
        approve(165, ProviderAttachmentTarget::Project(tree.team.clone())).await;
        let selection = local
            .provider
            .select_provider(
                ctx.clone(),
                SelectProvider {
                    kind: PreferenceModelKind::Completion,
                    resource: self.options.provider.clone(),
                    model: self.options.model.clone(),
                    project: Some(tree.team.clone()),
                },
            )
            .await
            .unwrap();
        assert_eq!(selection.project_only.as_ref(), Some(&tree.team));
        wait_projected(self.fixture, &ctx).await;
        let (listing, list_thread, list_head) = self
            .turn(&ctx, 211, Some(&tree.team), "list_notes", json!({}))
            .await;
        assert!(listing.contains(team.as_str()), "{listing}");
        assert!(listing.contains(loose.as_str()), "{listing}");
        assert!(!listing.contains(docs.as_str()), "{listing}");
        assert!(!listing.contains(tree.docs.folder_id.as_str()), "{listing}");
        let list_saved = store
            .read_chat_contents(
                ctx.clone(),
                ChatContentRead {
                    thread: list_thread,
                    leaf: list_head,
                    entries: vec![list_head],
                },
            )
            .await
            .unwrap();
        let list_egress = list_saved[0].content.egress_scope().unwrap();
        assert!(
            list_egress.disclosed_notes.is_empty()
                && list_egress.class_scopes.iter().any(|scope| {
                    scope.matches_project(&tree.team) && scope.class == DocClass::UserDoc
                }),
            "list_notes must record coarse class_scopes without inserting unread cards into disclosed_notes: {list_egress:?}"
        );

        let (initial, mut thread, mut head) = self
            .turn(
                &ctx,
                212,
                Some(&tree.team),
                "get_note",
                json!({"ref": loose, "responseFormat": "concise"}),
            )
            .await;
        assert!(
            initial.contains("Unicornword loose field notes."),
            "{initial}"
        );
        assert!(initial.contains(revision.as_str()), "{initial}");

        for (tag, from, to) in [
            (215, &tree.team, &tree.other),
            (220, &tree.other, &tree.loose),
        ] {
            if to == &tree.other {
                tree.move_loose(store, &ctx).await;
            } else {
                let input = MarkProject {
                    folder: tree.loose.folder_id.clone(),
                    project_slug: "loose".into(),
                    display_name: None,
                };
                let request = change(store, &ctx, &tree.loose, input).await;
                store.mark_project(ctx.clone(), request).await.unwrap();
            }
            // Reading the original head explicitly must use the live boundary,
            // even before the projector observes the structural change.
            let exact = |project: &FolderRef| {
                store.get_note(
                    ctx.clone().restrict_to_project(project).unwrap(),
                    GetNote {
                        note: loose.clone(),
                        revision: Some(revision.clone()),
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
            };
            assert!(matches!(
                exact(from).await,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ));
            assert_eq!(
                exact(to)
                    .await
                    .unwrap()
                    .provenance
                    .unwrap()
                    .project
                    .as_ref(),
                Some(&to.folder_id)
            );
            // The old consent is still live. Neither a saved branch nor a
            // fresh tool call from that project may send the old content.
            self.blocked_resend(&ctx, tag, &thread, head).await;
            let args = json!({"ref": loose, "responseFormat": "concise"});
            let (denied, _, _) = self
                .turn(&ctx, tag + 1, Some(from), "get_note", args.clone())
                .await;
            assert!(denied.contains("resource_not_found"), "{denied}");
            assert!(!denied.contains("Unicornword"), "{denied}");
            assert!(!denied.contains(revision.as_str()), "{denied}");

            approve(tag, ProviderAttachmentTarget::Project(to.clone())).await;
            let (message, current_thread, leaf) =
                self.turn(&ctx, tag + 2, Some(to), "get_note", args).await;
            assert!(
                message.contains("Unicornword loose field notes."),
                "{message}"
            );
            assert!(message.contains(revision.as_str()), "{message}");
            assert!(message.contains(to.folder_id.as_str()), "{message}");
            assert!(!message.contains(from.folder_id.as_str()), "{message}");
            thread = current_thread;
            head = leaf;
            let saved = store
                .read_chat_contents(
                    ctx.clone(),
                    ChatContentRead {
                        thread: thread.clone(),
                        leaf: head,
                        entries: vec![head],
                    },
                )
                .await
                .unwrap();
            let egress = saved[0].content.egress_scope().unwrap();
            assert!(
                egress
                    .disclosed_notes
                    .contains(&notarium_core::model::NoteRef {
                        space_id: to.space_id.clone(),
                        note_id: loose.clone(),
                    })
            );
            assert!(
                egress
                    .class_scopes
                    .iter()
                    .any(|scope| scope.matches_project(to) && scope.class == DocClass::UserDoc)
            );
            assert!(
                !egress
                    .folder_scopes
                    .contains(&notarium_core::ports::FolderEgressScope {
                        space_id: to.space_id.clone(),
                        project: None,
                    })
            );
        }
    }

    async fn blocked_resend(
        &self,
        ctx: &SpaceContext,
        tag: u8,
        thread: &ChatThreadId,
        head: ThreadEntrySeq,
    ) {
        let entry = self.submit(ctx, thread, tag, head).await;
        tokio::select! {
            _ = self.listener.accept() => panic!("a stale branch reached the provider"),
            settled = wait_idle(self.fixture, ctx, thread) => assert_eq!(settled, entry),
        }
    }
}

/// Freeze a real start between its single canonical snapshot and the projection
/// call. Waiting for the new watermark makes the race independent of scheduling.
async fn interleave(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    start: PortFuture<'_, McpToolResult>,
    change: impl Future<Output = ()>,
) -> Result<Value, PortError> {
    let count = &fixture.projections.project_bootstraps;
    let before = count.load(Ordering::Relaxed);
    let (entered, resume) = fixture.projections.pause_after_project_bootstrap();
    let (result, ()) = tokio::join!(start, async {
        timeout(budget().remaining, entered).await.unwrap().unwrap();
        change.await;
        wait_projected(fixture, ctx).await;
        resume.send(()).unwrap();
    });
    assert_eq!(count.load(Ordering::Relaxed), before + 1);
    result.map(|response| response.structured_content)
}

fn assert_counts_omitted(output: &Value) {
    assert!(output["session"]["id"].is_string());
    let project = &output["project"];
    assert_eq!(project["index"]["countsAvailable"], false);
    assert!(project["index"].get("noteCount").is_none());
    assert!(project.get("knownValues").is_none());
}

async fn concurrent_bootstrap(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    slug: &str,
) {
    let human = &fixture.human;
    let store = &fixture.canonical;
    let reader = fixture.pat(BearerScope::Read, false).await;
    let pinned = pin(&reader, &tree.team);
    let handle = format!("{slug}/team");
    let start = |key| {
        call(
            fixture,
            &pinned,
            key,
            "start_session",
            json!({"project":handle}),
        )
    };

    // An ordinary write in a sibling project can advance the projection cut.
    // It must neither invalidate project metadata nor force a bootstrap retry.
    for key in 30..33 {
        let session = interleave(fixture, ctx, start(key), async {
            store
                .create_note(
                    ctx.clone(),
                    mutation(
                        ctx,
                        CreateNote {
                            note: NoteId::from_bytes([key; 16]),
                            parent: Some(tree.other.folder_id.clone()),
                            slug: format!("sibling-{key}"),
                            class: DocClass::UserDoc,
                            carrier: "---\ntitle: Sibling\ntags: [hidden]\n---\nSibling write."
                                .into(),
                            folder_page: false,
                        },
                    ),
                )
                .await
                .unwrap();
        })
        .await
        .unwrap();
        let project = &session["project"];
        assert_eq!(project["index"]["noteCount"], 2);
        assert_eq!(
            project["knownValues"]["tags"],
            json!(["topic-loose", "topic-team"])
        );
        assert_eq!(project["index"]["folders"].as_array().unwrap().len(), 1);
        assert_eq!(
            project["index"]["folders"][0]["folderId"],
            json!(tree.loose.folder_id)
        );
        assert!(!pinned.auth().taint().is_tainted());
    }

    let before_mark = interleave(fixture, ctx, start(33), async {
        let request = change(
            store,
            ctx,
            &tree.loose,
            MarkProject {
                folder: tree.loose.folder_id.clone(),
                project_slug: "loose".into(),
                display_name: None,
            },
        )
        .await;
        store.mark_project(ctx.clone(), request).await.unwrap();
    })
    .await
    .unwrap();
    assert_counts_omitted(&before_mark);
    assert_eq!(
        before_mark["project"]["index"]["folders"][0]["folderId"],
        json!(tree.loose.folder_id)
    );
    let after_mark = start(33).await.unwrap().structured_content;
    assert_eq!(after_mark["session"]["id"], before_mark["session"]["id"]);
    assert_eq!(after_mark["project"]["index"]["noteCount"], 1);
    assert_eq!(after_mark["project"]["index"]["folders"], json!([]));
    assert_eq!(
        after_mark["project"]["knownValues"]["tags"],
        json!(["topic-team"])
    );

    let before_swap = interleave(fixture, ctx, start(34), async {
        call(
            fixture,
            human,
            35,
            "delete_note",
            json!({"ref":tree.covers[1]}),
        )
        .await
        .unwrap();
        call(
            fixture,
            human,
            36,
            "create_note",
            json!({
                "project":handle,"folderPage":true,"title":"Replacement","body":"New cover.",
            }),
        )
        .await
        .unwrap();
    })
    .await
    .unwrap();
    assert_counts_omitted(&before_swap);
    assert_eq!(
        before_swap["project"]["folderPage"]["noteId"],
        json!(tree.covers[1])
    );
    let after_swap = start(34).await.unwrap().structured_content;
    assert_eq!(after_swap["session"]["id"], before_swap["session"]["id"]);
    assert_eq!(after_swap["project"]["folderPage"]["title"], "Replacement");
    assert_eq!(after_swap["project"]["index"]["noteCount"], 1);
    assert!(!pinned.auth().taint().is_tainted());

    let Some(AuthenticatedCredential::Pat(token)) = reader.auth().credential() else {
        panic!("expected PAT");
    };
    let revoked = interleave(fixture, ctx, start(37), async {
        fixture
            .control
            .revoke_pat(
                human.clone(),
                AccountMutation {
                    identity: identity(fixture, human, 38).await,
                    input: RevokePat {
                        account: human.auth().principal().clone(),
                        token: token.clone(),
                    },
                },
            )
            .await
            .unwrap();
    })
    .await;
    assert!(
        matches!(
            revoked,
            Err(PortError::Domain(
                DomainError::AuthenticationFailed | DomainError::ResourceNotFound
            ))
        ),
        "interleaved revoked PAT bootstrap must fail AuthenticationFailed or ResourceNotFound, got {revoked:?}"
    );
    let after_revoke = start(37).await;
    assert!(
        matches!(
            after_revoke,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "post-revocation PAT bootstrap must fail AuthenticationFailed"
    );
}
