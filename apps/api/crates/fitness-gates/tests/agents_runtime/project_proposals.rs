//! Exercise project-relative MCP writes and confirmed actions on the same live tree.
use super::{
    project_tree::{ProjectTree, change, mutation},
    proposal_note_cases::{pending_note_action, pending_note_action_in},
    runtime_ability_cases::{LoopbackProvider, approve_disclosure, loopback_provider},
    *,
};
use notarium_core::{classes::DocClass, error::ValidationReason};
use tokio::net::TcpListener;

#[tokio::test]
async fn sqlite_project_proposals_and_folder_receipts() {
    Box::pin(exercise(false)).await;
}

#[tokio::test]
async fn postgres_project_proposals_and_folder_receipts() {
    Box::pin(exercise(true)).await;
}

async fn exercise(pg: bool) {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    let fixture = RuntimeFixture::open_named(pg, "project_proposals").await;
    let ctx = fixture.personal_scope().await;
    let slug = fixture
        .canonical
        .read_space(&ctx.scope().space_id)
        .await
        .unwrap()
        .slug;
    let tree = ProjectTree::create(&fixture.canonical, &ctx).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &fixture.human, &listener, 210, true).await;
    approve_disclosure(
        &fixture,
        &fixture.human,
        &local,
        214,
        ProviderAttachmentTarget::Personal {
            owner: fixture.human.auth().principal().clone(),
            space: ctx.scope().space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::AgentMemory].into(),
    )
    .await;
    Box::pin(project_paths(&fixture, &ctx, &tree, &local, &slug)).await;
    Box::pin(ambiguous_project_path(&fixture, &ctx, &tree, &slug)).await;
    Box::pin(memory_targets(&fixture, &ctx, &tree, &local, &slug)).await;
    Box::pin(stale_assignments(&fixture, &ctx, &tree, &local, &slug)).await;
    Box::pin(folder_receipts(&fixture, &ctx, &tree, &slug)).await;
    fixture.close().await;
}

async fn ambiguous_project_path(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    slug: &str,
) {
    let store = &fixture.canonical;
    let base = Some(tree.team.folder_id.clone());
    for path in ["Team/sub", "sub"] {
        store
            .ensure_folder_path(
                ctx.clone(),
                mutation(
                    ctx,
                    EnsureFolderPath {
                        base: base.clone(),
                        path: path.into(),
                    },
                ),
            )
            .await
            .unwrap();
    }
    for (key, path) in [(156, "Team/sub"), (157, "Team")] {
        let target = store
            .resolve_folder_path(ctx.clone(), base.clone(), path.into())
            .await
            .unwrap()
            .unwrap();
        let mark = MarkProject {
            folder: target.reference.folder_id.clone(),
            project_slug: format!("inner-{key}"),
            display_name: None,
        };
        store
            .mark_project(
                ctx.clone(),
                change(store, ctx, &target.reference, mark).await,
            )
            .await
            .unwrap();
        let seq = store
            .read_space(&ctx.scope().space_id)
            .await
            .unwrap()
            .last_seq;
        let result = call(
            fixture,
            &fixture.human,
            key,
            "create_note",
            json!({
                "project": format!("{slug}/team"), "path":path, "title":"Inner", "body":"Nested"
            }),
        )
        .await;
        assert!(
            matches!(
                result,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ),
            "{path}: {:?}",
            result.err()
        );
        assert_eq!(
            store
                .read_space(&ctx.scope().space_id)
                .await
                .unwrap()
                .last_seq,
            seq
        );
    }
}

async fn project_paths(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    local: &LoopbackProvider,
    slug: &str,
) {
    let owner = &fixture.human;
    let docs = format!("{slug}/team-docs");
    let project = (ctx, Some(&tree.docs));
    let hidden = fixture
        .canonical
        .resolve_folder_path(
            ctx.clone(),
            Some(tree.team.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let check_provider_display = |display: &Value| {
        let wire = display.to_string();
        assert!(!wire.contains("Team/"));
        for id in &hidden.ancestor_folders {
            assert!(!wire.contains(id.as_str()));
        }
        for revision in &hidden.ancestor_revisions {
            assert!(!wire.contains(revision.as_str()));
        }
    };
    let provider = &local.resource.id;
    let model = &local.model;
    let get = |key, note: Value| {
        call(
            fixture,
            owner,
            key,
            "get_note",
            json!({
                "ref":note, "responseFormat":"concise"
            }),
        )
    };
    let direct = call(
        fixture,
        owner,
        1,
        "create_note",
        json!({
            "project":docs, "title":"Direct", "body":"Space-relative path.", "path":"Team/Docs/API"
        }),
    )
    .await
    .unwrap()
    .structured_content;
    let note = get(2, direct["noteId"].clone())
        .await
        .unwrap()
        .structured_content;
    assert_eq!(note["path"], "Team/Docs/API/direct.md");

    let invalid = super::proposal_note_cases::try_pending_note_action_in(
        fixture, project, provider, model, 168, "create_note",
        json!({"project":docs, "title":"Invalid", "body":"No proposal.", "path":"Docs/New/\u{a0}/Leaf"}),
    ).await;
    assert!(
        matches!(invalid, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic })) if diagnostic.reason == ValidationReason::InvalidPathComponent)
    );

    // Side-effect-free existence-oracle closure in proposal planning: a tainted
    // project-pinned Personal chat bound to `tree.team` (where `provider` cannot see
    // nested project `Docs` while detached `owner` can) must NOT distinguish hidden
    // nested project `Docs` from nonexistent `NoSuch` when planning `create_note`.
    let team_handle = format!("{slug}/team");
    let team_pinned_ctx = ctx.clone().restrict_to_project(&tree.team).unwrap();
    let mut probe_confirm = None;
    let mut probe_outcomes = Vec::new();
    for (tag, path) in [(1u8, "Docs"), (5u8, "NoSuch")] {
        let actor = owner.auth().principal();
        let bytes16 = |b: u8| {
            [
                0x7c, b, 0x7c, b, 0x7c, b, 0x7c, b, 0x7c, b, 0x7c, b, 0x7c, b, 0x7c, b,
            ]
        };
        let bytes32 = |b: u8| {
            let half = bytes16(b);
            let mut out = [0u8; 32];
            out[..16].copy_from_slice(&half);
            out[16..].copy_from_slice(&half);
            out
        };
        let thread = ChatThreadId::from_bytes(bytes16(tag));
        let run = AgentRunId::from_bytes(bytes16(tag));
        let mutation = |id| CommandIdentity {
            scope: ctx.scope().clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes(bytes16(id)),
            hash: ContentDigest::from_bytes(bytes32(id)),
        };
        fixture
            .canonical
            .create_chat(
                ctx.clone(),
                Mutation {
                    identity: mutation(tag),
                    preconditions: Preconditions::default(),
                    input: CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: actor.clone(),
                        project_folder: Some(tree.team.folder_id.clone()),
                        title: "Pinned team oracle fixture".into(),
                    },
                },
            )
            .await
            .unwrap();
        let team_grants = team_pinned_ctx.auth().spaces().clone();
        let run_auth = owner
            .auth()
            .for_agent_run(
                run.clone(),
                ctx.scope().space_id.clone(),
                notarium_core::auth::ChatAudience::Personal,
                team_grants,
            )
            .unwrap();
        let run_scope = SpaceContext::new(run_auth.clone(), ctx.scope().clone(), budget()).unwrap();
        assert_eq!(
            fixture
                .canonical
                .claim_active_run(
                    run_scope.clone(),
                    ClaimChatRun {
                        thread: thread.clone(),
                        run,
                        expected_leaf: ThreadEntrySeq::ZERO,
                        previous_run: None,
                    },
                )
                .await
                .unwrap(),
            ClaimChatRunOutcome::Claimed
        );
        let key = CommandKey::from_bytes(bytes16(tag + 1));
        let args = json!({
            "project": team_handle,
            "title": format!("Probe{tag}"),
            "body": "Probe.",
            "path": path,
        });
        let model_entry = fixture
            .canonical
            .append_chat(
                run_scope.clone(),
                Mutation {
                    identity: mutation(tag + 1),
                    preconditions: Preconditions::default(),
                    input: AppendChat {
                        thread: thread.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text("Propose create_note.".into()),
                        tool_calls: vec![ProviderToolCall {
                            id: ProviderToolCallId::new(key.as_str().into()).unwrap(),
                            name: "create_note".into(),
                            arguments: args.as_object().unwrap().clone().into_iter().collect(),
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
        run_auth.taint().mark_external_read();
        let res = fixture
            .registry
            .call_personal_tool(
                McpInvocationContext {
                    account: AccountContext::new(run_auth, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: provider.clone(),
                        model: model.clone(),
                        primary_project: Some(tree.team.clone()),
                    },
                    request_key: key.clone(),
                },
                notarium_agents::mcp::PersonalToolInvocation {
                    source: ctx.scope().clone(),
                    thread: thread.clone(),
                    leaf: model_entry.value.seq,
                    owner: owner.clone(),
                },
                "create_note",
                args,
            )
            .await
            .expect(
                "tainted project-pinned proposal must return approvalRequired, not ResourceNotFound",
            );
        probe_outcomes.push(res.structured_content["outcome"].clone());
        if path == "Docs" {
            let proposal = res.proposal().unwrap();
            let entry = fixture
                .canonical
                .append_chat(
                    run_scope,
                    Mutation {
                        identity: mutation(tag + 2),
                        preconditions: Preconditions::default(),
                        input: AppendChat {
                            thread: thread.clone(),
                            parent: model_entry.value.seq,
                            kind: ChatEntryKind::Tool { call_id: key },
                            body: ChatInputBody::Text(res.content[0].text.clone()),
                            tool_calls: vec![],
                            compacts_through: None,
                            egress_delta: Some(res.egress.clone()),
                            interruption: None,
                            proposed_diff: Some(proposal.envelope().to_owned()),
                            proposed_effect: Some(proposal.effect()),
                            referenced_notes: vec![],
                            tainted: true,
                        },
                    },
                )
                .await
                .unwrap();
            probe_confirm = Some(notarium_agents::mcp::ConfirmProposedDiff {
                source: ctx.scope().clone(),
                thread,
                entry: entry.value.seq,
                proposal: proposal.id(),
            });
        }
    }
    assert_eq!(
        probe_outcomes[0], probe_outcomes[1],
        "hidden nested project Docs must be indistinguishable from absent NoSuch during proposal planning"
    );
    assert!(
        matches!(
            fixture
                .registry
                .apply_proposed_diff(owner.clone(), probe_confirm.unwrap())
                .await,
            Err(PortError::Domain(
                DomainError::RevisionConflict { .. } | DomainError::ResourceNotFound
            ))
        ),
        "applying a proposal whose missing suffix collides with a hidden nested project must fail"
    );

    let (stale, _) = pending_note_action_in(
        fixture,
        project,
        provider,
        model,
        172,
        "create_note",
        json!({"project":docs, "title":"Stale", "body":"Changed parent.", "path":"Docs/Queue"}),
    )
    .await;
    tree.archive_team(&fixture.canonical, ctx, true).await;
    assert!(matches!(
        fixture
            .registry
            .preview_proposed_diff(owner.clone(), stale)
            .await,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    tree.archive_team(&fixture.canonical, ctx, false).await;

    // The provider sees only "Docs" as its root. The detached reviewer sees
    // "Team/Docs". The same folder must be selected through both grants.
    let (create, display) = pending_note_action_in(
        fixture,
        project,
        provider,
        model,
        10,
        "create_note",
        json!({
            "project":docs, "title":"Pending", "body":"Scoped path.", "path":"Docs/Queue"
        }),
    )
    .await;
    check_provider_display(&display);
    // A reviewer who can only see Docs cannot attest the original chain.
    let restricted = || {
        AccountContext::new(
            owner.auth().restrict_to_project(&tree.docs).unwrap(),
            budget(),
        )
    };
    let preview = fixture
        .registry
        .preview_proposed_diff(restricted(), create.clone())
        .await;
    let applied = fixture
        .registry
        .apply_proposed_diff(restricted(), create.clone())
        .await;
    assert!(
        matches!(
            applied,
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
        ),
        "{applied:?}"
    );
    assert!(
        matches!(
            preview,
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
        ),
        "{preview:?}"
    );
    let preview = fixture
        .registry
        .preview_proposed_diff(owner.clone(), create.clone())
        .await
        .unwrap();
    let draft = &preview.change.as_ref().unwrap()["notes"][0];
    assert_eq!(
        draft["destination"]["projectFolder"],
        json!(tree.docs.folder_id)
    );
    assert_eq!(draft["destination"]["folderPath"], "Docs/Queue");
    let created = fixture
        .registry
        .apply_proposed_diff(owner.clone(), create)
        .await
        .unwrap();
    let id = &created.result["noteId"];
    assert_eq!(
        get(3, id.clone()).await.unwrap().structured_content["path"],
        "Team/Docs/Queue/pending.md"
    );

    let (move_note, display) = pending_note_action_in(
        fixture,
        project,
        provider,
        model,
        14,
        "move_note",
        json!({"ref":id, "toFolder":"Docs/Published"}),
    )
    .await;
    check_provider_display(&display);
    assert!(matches!(
        fixture
            .registry
            .preview_proposed_diff(restricted(), move_note.clone())
            .await,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    let (entered, resume) = fixture.projections.pause_note_metadata();
    let preview = fixture
        .registry
        .preview_proposed_diff(owner.clone(), move_note.clone());
    let (mixed, ()) = tokio::join!(preview, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        fixture
            .canonical
            .ensure_folder_path(
                ctx.clone(),
                mutation(
                    ctx,
                    EnsureFolderPath {
                        base: Some(tree.docs.folder_id.clone()),
                        path: "DuringPreview".into(),
                    },
                ),
            )
            .await
            .unwrap();
        resume.send(()).unwrap();
    });
    assert!(
        matches!(mixed, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic })) if diagnostic.reason == ValidationReason::CursorStale)
    );
    let moved = fixture
        .registry
        .preview_proposed_diff(owner.clone(), move_note.clone())
        .await
        .unwrap();
    let destination = &moved.change.as_ref().unwrap()["destination"];
    assert_eq!(destination["projectFolder"], json!(tree.docs.folder_id));
    assert_eq!(destination["folderPath"], "Team/Docs/Published");
    let first = fixture
        .registry
        .apply_proposed_diff(owner.clone(), move_note.clone())
        .await
        .unwrap();
    let replay = fixture
        .registry
        .apply_proposed_diff(owner.clone(), move_note)
        .await
        .unwrap();
    assert_eq!(first.result, replay.result);
    assert_eq!(
        get(4, id.clone()).await.unwrap().structured_content["path"],
        "Team/Docs/Published/pending.md"
    );

    // An actual relative subfolder wins over an optional pasted prefix.
    fixture
        .canonical
        .ensure_folder_path(
            ctx.clone(),
            mutation(
                ctx,
                EnsureFolderPath {
                    base: Some(tree.docs.folder_id.clone()),
                    path: "Docs/Live".into(),
                },
            ),
        )
        .await
        .unwrap();
    let (relative, _) = pending_note_action_in(
        fixture,
        project,
        provider,
        model,
        18,
        "create_note",
        json!({"project":docs, "title":"Relative", "body":"Real subfolder.", "path":"Docs/Live"}),
    )
    .await;
    let created = fixture
        .registry
        .apply_proposed_diff(owner.clone(), relative)
        .await
        .unwrap();
    let actual = get(5, created.result["noteId"].clone())
        .await
        .unwrap()
        .structured_content;
    assert_eq!(actual["path"], "Team/Docs/Docs/Live/relative.md");

    // The preview hides Team from the provider, but both Team and Docs
    // count against the physical depth limit. Check each draft separately.
    let limit = std::iter::repeat_n("x", 254).collect::<Vec<_>>().join("/");
    let (batch, display) = pending_note_action_in(
        fixture,
        project,
        provider,
        model,
        22,
        "create_notes",
        json!({"project":docs, "notes":[
            {"title":"At the limit", "body":"Allowed.", "path":limit},
            {"title":"Beyond the limit", "body":"Rejected.", "path":format!("{limit}/extra")},
        ]}),
    )
    .await;
    check_provider_display(&display);
    let preview = fixture
        .registry
        .preview_proposed_diff(owner.clone(), batch)
        .await
        .unwrap();
    let drafts = &preview.change.as_ref().unwrap()["notes"];
    assert_eq!(
        drafts[0]["destination"]["folderPath"],
        format!("Docs/{limit}")
    );
    assert_eq!(drafts[1]["error"], "validation_failed");
    assert!(drafts[1].get("destination").is_none());

    let root = call(
        fixture,
        owner,
        6,
        "create_note",
        json!({
            "project":slug, "title":"Home draft", "body":"In the root."
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(
        get(7, root["noteId"].clone())
            .await
            .unwrap()
            .structured_content["path"],
        "home-draft.md"
    );
    // Selecting the root as a create target does not authorize creating in
    // another project below it, even for an otherwise Space-wide owner.
    let denied = call(
        fixture,
        owner,
        8,
        "create_note",
        json!({
            "project":slug, "path":"Team/Docs/API", "title":"Wrong scope", "body":"Denied."
        }),
    )
    .await;
    assert!(matches!(
        denied,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    // Choosing a create project limits placement, while a Space-wide owner
    // can still approve an explicit link to another readable project.
    let cross_target = call(
        fixture,
        owner,
        92,
        "create_note",
        json!({
            "project":format!("{slug}/other"), "title":"Reference target", "body":"Target."
        }),
    )
    .await
    .unwrap()
    .structured_content["noteId"]
        .clone();
    let (cross_project, _) = pending_note_action(
        fixture,
        ctx,
        provider,
        model,
        110,
        "create_note",
        json!({"project":docs, "title":"Cross project reference", "body":"Approved reference.",
            "links":[{"relation":"related", "to":cross_target}]}),
    )
    .await;
    let preview = fixture
        .registry
        .preview_proposed_diff(owner.clone(), cross_project.clone())
        .await
        .unwrap();
    let approved = preview.change.unwrap()["notes"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let created = fixture
        .registry
        .apply_proposed_diff(owner.clone(), cross_project.clone())
        .await
        .unwrap();
    call(
        fixture,
        owner,
        93,
        "delete_note",
        json!({"ref":cross_target}),
    )
    .await
    .unwrap();
    let replayed = fixture
        .registry
        .apply_proposed_diff(owner.clone(), cross_project)
        .await
        .unwrap();
    assert_eq!(created.result, replayed.result);
    let current = get(90, created.result["noteId"].clone()).await.unwrap();
    assert_eq!(current.structured_content["content"], approved);

    let (source_changed, _) = pending_note_action(
        fixture,
        ctx,
        provider,
        model,
        114,
        "link",
        json!({"from":created.result["noteId"], "to":tree.notes[3], "relation":"related"}),
    )
    .await;
    fixture
        .registry
        .preview_proposed_diff(owner.clone(), source_changed.clone())
        .await
        .unwrap();
    let mut stale = vec![source_changed];
    for (tag, tool, args) in [
        (
            118,
            "rename_note",
            json!({"ref":created.result["noteId"],"title":"Stale rename"}),
        ),
        (
            122,
            "edit_note",
            json!({"ref":created.result["noteId"],"operation":"append","content":"Stale edit."}),
        ),
    ] {
        stale.push(
            pending_note_action(fixture, ctx, provider, model, tag, tool, args)
                .await
                .0,
        );
    }
    call(
        fixture,
        owner,
        91,
        "edit_note",
        json!({"ref":created.result["noteId"],
        "operation":"append", "content":"Later author edit."}),
    )
    .await
    .unwrap();
    for proposal in stale {
        assert_eq!(
            fixture
                .registry
                .preview_proposed_diff(owner.clone(), proposal)
                .await
                .unwrap_err()
                .code(),
            "revision_conflict"
        );
    }
}

async fn stale_assignments(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    local: &LoopbackProvider,
    slug: &str,
) {
    let store = &fixture.canonical;
    let owner = &fixture.human;
    let loose = &tree.notes[5];
    let other = &tree.notes[3];
    let metadata = |note: &NoteId| {
        store.get_note_metadata(
            ctx.clone(),
            GetNote {
                note: note.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
    };
    let before = metadata(loose).await.unwrap().metadata;
    let other_before = metadata(other).await.unwrap().metadata;
    assert_eq!(before.current_project().as_ref(), Some(&tree.team));
    store
        .ensure_folder_path(
            ctx.clone(),
            mutation(
                ctx,
                EnsureFolderPath {
                    base: Some(tree.loose.folder_id.clone()),
                    path: "Shelf".into(),
                },
            ),
        )
        .await
        .unwrap();
    let cases = [
        (
            "edit_note",
            json!({"ref":loose, "operation":"append", "content":"Unconfirmed."}),
        ),
        ("delete_note", json!({"ref":loose})),
        ("rename_note", json!({"ref":loose, "title":"Unconfirmed"})),
        ("move_note", json!({"ref":loose, "toFolder":"Other/New"})),
        (
            "move_note",
            json!({"ref":other, "toFolder":"Team/Loose/Shelf/New"}),
        ),
        (
            "link",
            json!({"from":loose, "to":other, "relation":"related"}),
        ),
        (
            "link",
            json!({"from":other, "to":loose, "relation":"related"}),
        ),
        (
            "create_note",
            json!({"project":format!("{slug}/team"), "title":"Explicit target",
                "body":"Keep the approved link target.", "path":"StableLinkFuture",
                "links":[{"relation":"related", "to":loose}]}),
        ),
    ];
    let mut pending = Vec::new();
    let mut source_move = None;
    for (i, (name, args)) in cases.into_iter().enumerate() {
        let target_changed = name == "link" && args["to"] == json!(loose);
        let (confirm, _) = pending_note_action(
            fixture,
            ctx,
            &local.resource.id,
            &local.model,
            30 + 4 * i as u8,
            name,
            args,
        )
        .await;
        let preview = fixture
            .registry
            .preview_proposed_diff(owner.clone(), confirm.clone())
            .await
            .unwrap();
        let change = preview.change.unwrap();
        let target = match name {
            "link" => {
                let edge = &change["links"][0];
                // These links have no cross-project title alias whose separate
                // class/label checks could incidentally reject a stale link.
                assert!(edge["target"]["label"].is_null());
                if target_changed {
                    &edge["target"]
                } else {
                    &edge["source"]
                }
            }
            "move_note" if change["noteId"] == json!(other) => &change["destination"],
            "create_note" => &change["notes"][0]["linkTargets"][0],
            _ => &change,
        };
        assert_eq!(target["projectFolder"], json!(tree.team.folder_id));
        if name == "move_note" && change["noteId"] == json!(loose) {
            source_move = Some(confirm);
            continue;
        }
        let expected = if target_changed || name == "create_note" {
            "resource_not_found"
        } else {
            "revision_conflict"
        };
        pending.push((confirm, expected, name));
    }

    // A replay can lose the right to see the first target. The later
    // receipt still belongs to the same approved step on the same source.
    let (mixed, _) = pending_note_action_in(
        fixture,
        (ctx, Some(&tree.team)),
        &local.resource.id,
        &local.model,
        107,
        "link_many",
        json!({"links":[
            {"from":tree.notes[1], "to":loose, "relation":"related"},
            {"from":tree.notes[1], "toTitle":"Other caption", "relation":"related"},
        ]}),
    )
    .await;
    let restricted = || {
        AccountContext::new(
            owner.auth().restrict_to_project(&tree.team).unwrap(),
            budget(),
        )
    };
    let original = fixture
        .registry
        .apply_proposed_diff(restricted(), mixed.clone())
        .await
        .unwrap();
    assert_eq!(original.result["results"][0]["ok"], true);
    assert_eq!(original.result["results"][1]["ok"], true);

    let (link_batch, _) = pending_note_action(
        fixture,
        ctx,
        &local.resource.id,
        &local.model,
        96,
        "link_many",
        json!({"links":[
            {"from":other, "to":other, "relation":"related"},
            {"from":other, "to":loose, "relation":"related"},
        ]}),
    )
    .await;
    let batch_preview = fixture
        .registry
        .preview_proposed_diff(owner.clone(), link_batch.clone())
        .await
        .unwrap();
    let links = &batch_preview.change.as_ref().unwrap()["links"];
    assert_eq!(links[0]["ok"], false);
    assert_eq!(links[1]["ok"], true);

    // Lose the first acknowledgement of a batch. Later steps depend on the
    // future boundary through their destination or an explicit link target.
    let (batch, _) = pending_note_action_in(
        fixture,
        (ctx, Some(&tree.team)),
        &local.resource.id,
        &local.model,
        72,
        "create_notes",
        json!({"project":format!("{slug}/team"), "notes":[
            {"title":"Committed in Team", "body":"First.",
                "links":[{"relation":"related", "to":loose}]},
            {"title":"Pending in Loose", "body":"Second.", "path":"Loose/Shelf/Batch"},
            {"title":"Pending link in Team", "body":"Third.", "path":"LinkDrafts",
                "links":[{"relation":"related", "to":loose}]},
        ]}),
    )
    .await;
    let preview = fixture
        .registry
        .preview_proposed_diff(owner.clone(), batch.clone())
        .await
        .unwrap();
    let drafts = &preview.change.as_ref().unwrap()["notes"];
    let first = NoteId::parse(drafts[0]["noteId"].as_str().unwrap()).unwrap();
    let second = NoteId::parse(drafts[1]["noteId"].as_str().unwrap()).unwrap();
    let third = NoteId::parse(drafts[2]["noteId"].as_str().unwrap()).unwrap();
    assert_eq!(
        drafts[1]["destination"]["projectFolder"],
        json!(tree.team.folder_id)
    );
    fixture.projections.lose_note_create_acks(1);
    let lost = fixture
        .registry
        .apply_proposed_diff(owner.clone(), batch.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(lost, PortError::Unavailable(e) if e.effect() == notarium_core::error::CommitEffect::Unknown
        && e.retry() == notarium_core::error::RetryAdvice::RetrySameCommand)
    );
    let committed = metadata(&first).await.unwrap().metadata;

    // These notes will be visible in Loose without any change to their
    // revisions. The next write makes the original revision historical in Team.
    let mut ids = Vec::new();
    for key in (220..228).chain(232..235).chain(243..245) {
        let created = call(
            fixture,
            owner,
            key,
            "create_note",
            json!({
                "project": format!("{slug}/team"), "path":"Loose",
                "title":format!("Receipt {key}"),"body":"Initial"
            }),
        )
        .await
        .unwrap();
        ids.push(created.structured_content["noteId"].clone());
    }

    let mut receipts = Vec::new();
    for (key, tool, args) in [
        (
            241,
            "link",
            json!({"from":ids[8],"to":ids[10],"relation":"related"}),
        ),
        (
            242,
            "link_many",
            json!({"links":[{"from":ids[9],"to":ids[10],"relation":"related"}]}),
        ),
    ] {
        let first = call(fixture, owner, key, tool, args.clone())
            .await
            .unwrap()
            .structured_content;
        let item = if tool == "link" {
            &first
        } else {
            &first["results"][0]
        };
        assert_eq!(item["ok"], true);
        assert!(item["versionToken"].is_string());
        receipts.push((key, tool, args, first));
    }

    for (key, grant, note) in [
        (245, owner.clone(), &ids[11]),
        (246, restricted(), &ids[12]),
    ] {
        let args = json!({"ref":note,"toFolder":"Team/Loose/Shelf"});
        let first = call(fixture, &grant, key, "move_note", args.clone())
            .await
            .unwrap()
            .structured_content;
        receipts.push((key, "move_note", args, first));
    }

    // Change the boundary after the move has passed interactive checks
    // and reached the writer port. Only the ancestor gets a new revision.
    let mark = MarkProject {
        folder: tree.loose.folder_id.clone(),
        project_slug: "loose".into(),
        display_name: None,
    };
    let (entered, resume) = fixture.projections.pause_note_move();
    let moving = fixture
        .registry
        .apply_proposed_diff(owner.clone(), source_move.unwrap());
    let (result, ()) = tokio::join!(moving, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        store
            .mark_project(ctx.clone(), change(store, ctx, &tree.loose, mark).await)
            .await
            .unwrap();
        resume.send(()).unwrap();
    });
    assert_eq!(result.unwrap_err().code(), "revision_conflict");
    let replayed = fixture
        .registry
        .apply_proposed_diff(restricted(), mixed)
        .await
        .unwrap();
    assert_eq!(replayed.result["results"][0]["ok"], false);
    assert_eq!(replayed.result["results"][1], original.result["results"][1]);
    let live = metadata(loose).await.unwrap().metadata;
    assert_eq!(live.revision(), before.revision());
    assert_eq!(live.current_project().as_ref(), Some(&tree.loose));
    let batch_preview_err = fixture
        .registry
        .preview_proposed_diff(owner.clone(), link_batch)
        .await
        .expect_err("a changed ready batch item must stop preview");
    assert_eq!(
        batch_preview_err.code(),
        "validation_failed",
        "stale ready link_batch preview must fail with validation_failed (ScopeMismatch)"
    );
    for (confirm, expected, name) in pending {
        if matches!(name, "link" | "create_note") {
            let preview_err = fixture
                .registry
                .preview_proposed_diff(owner.clone(), confirm.clone())
                .await
                .expect_err("a changed ready item must stop preview");
            let expected_preview = if name == "link" {
                "validation_failed"
            } else {
                expected
            };
            assert_eq!(preview_err.code(), expected_preview, "stale preview {name}");
        }
        let error = fixture
            .registry
            .apply_proposed_diff(owner.clone(), confirm)
            .await
            .unwrap_err();
        assert_eq!(error.code(), expected, "stale {name}");
    }
    assert_eq!(
        metadata(loose).await.unwrap().metadata.revision(),
        before.revision()
    );
    assert_eq!(
        metadata(other).await.unwrap().metadata.revision(),
        other_before.revision()
    );
    // Resume exactly the same proposal. The committed step replays,
    // and the uncommitted step may no longer create folders in Loose.
    let resumed = fixture
        .registry
        .apply_proposed_diff(owner.clone(), batch)
        .await
        .unwrap();
    let steps = resumed.result["results"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0]["ok"], true);
    assert_eq!(steps[0]["noteId"], json!(first));
    assert_eq!(
        metadata(&first).await.unwrap().metadata.revision(),
        committed.revision()
    );
    assert_eq!(steps[1]["ok"], false);
    assert_eq!(steps[1]["error"], "resource_not_found");
    assert_eq!(steps[2]["ok"], false);
    assert_eq!(steps[2]["error"], "resource_not_found");
    assert!(matches!(
        metadata(&second).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        metadata(&third).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    // The new grant covers the live notes, but not the old Team log events or
    // ancestor paths outside Loose. ID-only receipts replay under Loose, while
    // Team-prefixed move receipts require Space-wide access (including replay
    // of the previously Team-pinned move under a widened Space-wide grant).
    let scoped = AccountContext::new(
        ctx.auth().restrict_to_project(&tree.loose).unwrap(),
        budget(),
    );
    for (key, tool, args, first) in receipts {
        if tool == "move_note" {
            let Err(err) = call(fixture, &scoped, key, tool, args.clone()).await else {
                panic!("expected resource_not_found for {tool} key {key}");
            };
            assert_eq!(err.code(), "resource_not_found");
            assert_eq!(
                first,
                call(fixture, owner, key, tool, args)
                    .await
                    .unwrap()
                    .structured_content
            );
        } else {
            assert_eq!(
                first,
                call(fixture, &scoped, key, tool, args)
                    .await
                    .unwrap()
                    .structured_content
            );
        }
    }
    Box::pin(retry_in_new_project(fixture, ctx, tree, local, &ids)).await;
    for path in [
        "Other/New",
        "Team/Loose/Shelf/New",
        "Team/Loose/Shelf/Batch",
        "Team/StableLinkFuture",
        "Team/LinkDrafts",
    ] {
        assert!(
            store
                .resolve_folder_path(ctx.clone(), None, path.into())
                .await
                .unwrap()
                .is_none()
        );
    }
}

async fn retry_in_new_project(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    local: &LoopbackProvider,
    ids: &[Value],
) {
    let owner = AccountContext::new(
        ctx.auth().restrict_to_project(&tree.loose).unwrap(),
        budget(),
    );
    for (key, tool, args) in [
        (
            228,
            "edit_note",
            json!({"ref":ids[0],"operation":"append","content":"More."}),
        ),
        (229, "rename_note", json!({"ref":ids[1],"title":"New name"})),
        (
            230,
            "move_note",
            json!({"ref":ids[2],"toFolder":"Loose/Shelf"}),
        ),
        (
            231,
            "link_many",
            json!({"links":[
                {"from":ids[3],"to":ids[4],"relation":"related"},
                {"from":ids[4],"to":ids[5],"relation":"related"}
            ]}),
        ),
    ] {
        let run = || call(fixture, &owner, key, tool, args.clone());
        let first = run()
            .await
            .unwrap_or_else(|e| panic!("{tool}: {e:?}"))
            .structured_content;
        if tool == "link_many" {
            assert_eq!(first["results"][0]["ok"], true, "{first}");
            assert_eq!(first["results"][1]["ok"], true, "{first}");
        }
        let seq = fixture
            .canonical
            .read_space(&ctx.scope().space_id)
            .await
            .unwrap()
            .last_seq;
        let second = run()
            .await
            .unwrap_or_else(|e| panic!("retry {tool}: {e:?}"))
            .structured_content;
        assert_eq!(first, second, "{tool}");
        assert_eq!(
            fixture
                .canonical
                .read_space(&ctx.scope().space_id)
                .await
                .unwrap()
                .last_seq,
            seq
        );
    }
    // A body-only edit hides the recorded Team revision from this grant.
    // Preview and confirmation can both verify the label against the live note.
    let (link, _) = pending_note_action_in(
        fixture,
        (ctx, Some(&tree.loose)),
        &local.resource.id,
        &local.model,
        247,
        "link",
        json!({"from":ids[11],"to":ids[10],"relation":"related"}),
    )
    .await;
    call(
        fixture,
        &owner,
        250,
        "edit_note",
        json!({"ref":ids[10],"operation":"append","content":"Same title."}),
    )
    .await
    .unwrap();
    fixture
        .registry
        .preview_proposed_diff(owner.clone(), link.clone())
        .await
        .unwrap();
    fixture
        .registry
        .apply_proposed_diff(owner.clone(), link)
        .await
        .unwrap();
    for (key, tool, args) in [
        (
            236,
            "edit_note",
            json!({"ref":ids[6],"operation":"append","content":"Confirmed."}),
        ),
        (
            240,
            "link_many",
            json!({"links":[
                {"from":ids[7],"to":ids[5],"relation":"related"},
                {"from":ids[5],"to":ids[4],"relation":"related"},
                {"from":ids[4],"to":ids[7],"relation":"related"}
            ]}),
        ),
    ] {
        let (confirm, _) = pending_note_action_in(
            fixture,
            (ctx, Some(&tree.loose)),
            &local.resource.id,
            &local.model,
            key,
            tool,
            args,
        )
        .await;
        let run = || {
            fixture
                .registry
                .apply_proposed_diff(owner.clone(), confirm.clone())
        };
        let first = run().await.unwrap().result;
        if tool == "link_many" {
            assert_eq!(first["results"][0]["ok"], true, "{first}");
            assert_eq!(first["results"][1]["ok"], true, "{first}");
            // The first step made the last target's approved label historical in Team.
            assert_eq!(first["results"][2]["ok"], true, "{first}");
        }
        assert_eq!(run().await.unwrap().result, first, "{tool}");
    }
}

async fn folder_receipts(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    slug: &str,
) {
    let owner = &fixture.human;
    for (key, tool, args) in [
        (
            80,
            "rename_folder",
            json!({"project":slug,"folder":"/","name":"Folder"}),
        ),
        (
            81,
            "move_folder",
            json!({"project":slug,"folder":"/","toFolder":"Team"}),
        ),
    ] {
        assert!(matches!(
            call(fixture, owner, key, tool, args).await,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState
        ));
    }
    for (key, expected) in [(82, "applied"), (83, "unchanged")] {
        let rename = || {
            call(
                fixture,
                owner,
                key,
                "rename_project",
                json!({
                    "project":slug, "slug":"main", "displayName":"Workspace"
                }),
            )
        };
        let result = rename().await.unwrap().structured_content;
        assert_eq!(result["outcome"], expected);
        assert_eq!(result["handle"], slug);
        assert_eq!(result["path"], "");
        assert_eq!(result["displayName"], "Workspace");
        assert_eq!(rename().await.unwrap().structured_content, result);
    }
    let loose = format!("{slug}/loose");
    let collision = call(
        fixture,
        owner,
        84,
        "rename_project",
        json!({
            "project":loose, "slug":"Docs"
        }),
    )
    .await;
    assert!(
        matches!(collision, Err(PortError::Domain(DomainError::PathConflict { target }))
        if target.parent.as_ref() == Some(&tree.team.folder_id))
    );
    fixture
        .canonical
        .ensure_folder_path(
            ctx.clone(),
            mutation(
                ctx,
                EnsureFolderPath {
                    base: None,
                    path: "Archive".into(),
                },
            ),
        )
        .await
        .unwrap();
    let renamed = call(
        fixture,
        owner,
        85,
        "rename_project",
        json!({
            "project":loose, "slug":"Archive"
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(renamed["path"], "Team/Archive");
    let team = format!("{slug}/team");
    let args = json!({"project":team,"folder":"Docs","toFolder":"Archive"});
    let pinned = AccountContext::new(
        owner.auth().restrict_to_project(&tree.team).unwrap(),
        budget(),
    );
    let denied = call(fixture, &pinned, 86, "move_folder", args.clone()).await;
    assert!(matches!(
        denied,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    // With a Space-wide grant, the explicit project is an address base.
    let move_docs = || call(fixture, owner, 87, "move_folder", args.clone());
    let moved = move_docs().await.unwrap().structured_content;
    assert_eq!(moved["path"], "Team/Archive/Docs");
    assert_eq!(moved["folderId"], json!(tree.docs.folder_id));
    assert_eq!(move_docs().await.unwrap().structured_content, moved);

    // A settled no-op cannot bypass a nested project's current boundary,
    // even after its containing folder has been trashed.
    let other = AccountContext::new(
        owner.auth().restrict_to_project(&tree.other).unwrap(),
        budget(),
    );
    let noop = |account: &AccountContext| {
        call(
            fixture,
            account,
            88,
            "rename_folder",
            json!({"project":format!("{slug}/other"),"folder":"Box","name":"Box"}),
        )
    };
    let original = noop(&other).await.unwrap().structured_content;
    assert_eq!(original["outcome"], "unchanged");
    tree.move_docs(&fixture.canonical, ctx).await;
    let space = fixture
        .canonical
        .read_space(&tree.root.space_id)
        .await
        .unwrap();
    fixture
        .canonical
        .set_folder_lifecycle(
            ctx.scope(),
            space.active_epoch,
            &tree.box_folder.folder_id,
            &RevisionId::parse(original["versionToken"].as_str().unwrap()).unwrap(),
            notarium_core::model::Lifecycle::Trashed,
            ctx.auth().principal(),
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        noop(&other).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let authorized = noop(owner).await.unwrap().structured_content;
    assert_eq!(authorized["versionToken"], original["versionToken"]);
    assert!(authorized.get("path").is_none());

    // Display-only MCP `rename_project` works without `slug` and preserves `project_slug`.
    let display_only = call(
        fixture,
        owner,
        89,
        "rename_project",
        json!({"project": format!("{slug}/team"), "displayName": "Team Display"}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(display_only["outcome"], "applied");
    assert_eq!(display_only["handle"], format!("{slug}/team"));
    assert_eq!(display_only["displayName"], "Team Display");

    // Spelling-only `rename_folder` on a non-root project rejects key-changing names
    // for Space-wide callers and requires space-wide authority on idempotent replay.
    let owner_key_change = call(
        fixture,
        owner,
        177,
        "rename_folder",
        json!({"project": format!("{slug}/other"), "folder": "Other", "name": "different-key"}),
    )
    .await;
    assert!(
        matches!(
            owner_key_change,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "key-changing rename_folder on project must fail InvalidState, got {:?}",
        owner_key_change.err()
    );
    let owner_spelling = call(
        fixture,
        owner,
        178,
        "rename_folder",
        json!({"project": format!("{slug}/other"), "folder": "Other", "name": "other"}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(owner_spelling["outcome"], "applied");
    let pinned_replay = call(
        fixture,
        &other,
        178,
        "rename_folder",
        json!({"project": format!("{slug}/other"), "folder": "Other", "name": "other"}),
    )
    .await;
    assert!(
        matches!(
            pinned_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "project-pinned replay of rename_folder on project must fail ResourceNotFound, got {:?}",
        pinned_replay.err()
    );
    let owner_replay = call(
        fixture,
        owner,
        178,
        "rename_folder",
        json!({"project": format!("{slug}/other"), "folder": "Other", "name": "other"}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(owner_replay["versionToken"], owner_spelling["versionToken"]);

    // No-op `move_folder` on a non-root project must also require space-wide authority
    // on both live plan and idempotent replay (never leaking parent path or bypassing
    // destination re-authorization).
    let noop_project_move = call(
        fixture,
        owner,
        180,
        "move_folder",
        json!({"project": slug, "folder": "other", "toFolder": ""}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(noop_project_move["outcome"], "unchanged");
    let pinned_project_move_replay = call(
        fixture,
        &other,
        180,
        "move_folder",
        json!({"project": slug, "folder": "other", "toFolder": ""}),
    )
    .await;
    assert!(
        matches!(
            pinned_project_move_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "project-pinned replay of no-op move_folder on project must fail ResourceNotFound, got {:?}",
        pinned_project_move_replay.err()
    );
    // Settled no-op `move_folder(A/sub -> A)` must re-authorize destination `A` on replay
    // even after `sub` is later moved inside `other` and the caller is pinned to `other`.
    let outside_dir = fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: fixture
                .canonical
                .read_space(&ctx.scope().space_id)
                .await
                .unwrap()
                .active_epoch,
            folder_id: FolderId::from_bytes([181; 16]),
            parent: None,
            slug: "outside-parent".into(),
            display_name: "outside-parent".into(),
            is_project: false,
            project_slug: None,
            actor: owner.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap()
        .0;
    let moved_child = fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: fixture
                .canonical
                .read_space(&ctx.scope().space_id)
                .await
                .unwrap()
                .active_epoch,
            folder_id: FolderId::from_bytes([182; 16]),
            parent: Some(outside_dir.folder_id.clone()),
            slug: "traveling-child".into(),
            display_name: "traveling-child".into(),
            is_project: false,
            project_slug: None,
            actor: owner.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap()
        .0;
    let settled_noop = call(
        fixture,
        owner,
        181,
        "move_folder",
        json!({
            "project": slug,
            "folder": "outside-parent/traveling-child",
            "toFolder": "outside-parent"
        }),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(settled_noop["outcome"], "unchanged");
    let owner_space =
        SpaceContext::new(owner.auth().clone(), ctx.scope().clone(), budget()).unwrap();
    fixture
        .canonical
        .move_folder(
            owner_space,
            Mutation {
                identity: CommandIdentity {
                    scope: ctx.scope().clone(),
                    actor: owner.auth().principal().clone(),
                    key: CommandKey::from_bytes([182; 16]),
                    hash: ContentDigest::from_bytes([182; 32]),
                },
                preconditions: Preconditions::default(),
                input: MoveFolder {
                    folder: moved_child.folder_id,
                    new_parent: Some(tree.other.folder_id.clone()),
                },
            },
        )
        .await
        .unwrap();
    let pinned_noop_replay = call(
        fixture,
        &other,
        181,
        "move_folder",
        json!({
            "project": slug,
            "folder": "outside-parent/traveling-child",
            "toFolder": "outside-parent"
        }),
    )
    .await;
    assert!(
        matches!(
            pinned_noop_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "replaying settled no-op move_folder when original destination parent is outside pinned project must fail ResourceNotFound, got {:?}",
        pinned_noop_replay.err()
    );

    // Oversized or malformed displayName fails validation before lookup (no existence oracle).
    let oversized_err = call(
        fixture,
        owner,
        90,
        "rename_project",
        json!({"project": format!("{slug}/does-not-exist"), "displayName": "x".repeat(4097)}),
    )
    .await;
    assert!(
        matches!(
            oversized_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if matches!(
                    diagnostic.reason,
                    ValidationReason::InvalidQuery | ValidationReason::InvalidRange
                )
        ),
        "oversized displayName must fail validation before lookup, got {:?}",
        oversized_err.err()
    );
    let control_err = call(
        fixture,
        owner,
        93,
        "rename_project",
        json!({"project": format!("{slug}/does-not-exist"), "displayName": "bad\nname"}),
    )
    .await;
    assert!(
        matches!(
            control_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidPathComponent
        ),
        "control-char displayName must fail InvalidPathComponent before lookup, got {:?}",
        control_err.err()
    );

    // Root-project-scoped rename_folder/move_folder cannot reach Space-level R/.abilities.
    let space_rec = fixture
        .canonical
        .read_space(&tree.root.space_id)
        .await
        .unwrap();
    let ab_dir = FolderId::from_bytes([0x91; 16]);
    let ab_sub = FolderId::from_bytes([0x92; 16]);
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: space_rec.active_epoch,
            folder_id: ab_dir.clone(),
            parent: None,
            slug: ".abilities".into(),
            display_name: ".abilities".into(),
            is_project: false,
            project_slug: None,
            actor: ctx.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: space_rec.active_epoch,
            folder_id: ab_sub,
            parent: Some(ab_dir),
            slug: "sub".into(),
            display_name: "sub".into(),
            is_project: false,
            project_slug: None,
            actor: ctx.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        call(
            fixture,
            owner,
            91,
            "rename_folder",
            json!({"project": slug, "folder": ".abilities/sub", "name": "renamed-sub"}),
        )
        .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        call(
            fixture,
            owner,
            92,
            "move_folder",
            json!({"project": slug, "folder": ".abilities/sub", "toFolder": "/"}),
        )
        .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
}

async fn memory_targets(
    fixture: &RuntimeFixture,
    ctx: &SpaceContext,
    tree: &ProjectTree,
    local: &LoopbackProvider,
    slug: &str,
) {
    let owner = &fixture.human;
    let pin =
        |project| AccountContext::new(owner.auth().restrict_to_project(project).unwrap(), budget());
    let root = pin(&tree.root);
    let team = pin(&tree.team);
    let docs = pin(&tree.docs);
    let user = json!({"category":"daily", "observation":"User only."});
    let project =
        |handle: String| json!({"project":handle,"category":"daily","observation":"Project only."});
    let team_handle = format!("{slug}/team");
    let docs_handle = format!("{slug}/team-docs");
    let mut ids = BTreeSet::new();
    let mut root_slot = Value::Null;
    for (key, reader, tool, args, folder, path) in [
        (
            60,
            owner,
            "remember_about_user",
            user.clone(),
            None,
            "memory-daily.md",
        ),
        (
            61,
            &root,
            "remember_about_project",
            project(slug.to_owned()),
            Some(&tree.root),
            "project-memory-daily.md",
        ),
        (
            62,
            &team,
            "remember_about_project",
            project(team_handle),
            Some(&tree.team),
            "Team/memory-daily.md",
        ),
        (
            63,
            &docs,
            "remember_about_project",
            project(docs_handle.clone()),
            Some(&tree.docs),
            "Team/Docs/memory-daily.md",
        ),
    ] {
        let remember = || call(fixture, reader, key, tool, args.clone());
        let response = remember().await.unwrap().structured_content;
        let replay = remember().await.unwrap().structured_content;
        assert_eq!(response["outcome"], "created");
        assert_eq!(replay["outcome"], "skipped");
        assert_eq!(replay["noteId"], response["noteId"]);
        assert_eq!(replay["versionToken"], response["versionToken"]);
        let note = NoteId::parse(response["noteId"].as_str().unwrap()).unwrap();
        assert!(ids.insert(note.clone()));
        let snapshot = fixture
            .canonical
            .get_note_metadata(
                ctx.clone(),
                GetNote {
                    note,
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .unwrap();
        assert_eq!(snapshot.metadata.current_project().as_ref(), folder);
        assert_eq!(snapshot.provenance.unwrap().path, path);
        if folder == Some(&tree.root) {
            root_slot = response;
        }
    }
    assert!(matches!(
        call(fixture, &root, 64, "remember_about_user", user).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        call(
            fixture,
            &team,
            65,
            "remember_about_project",
            project(docs_handle)
        )
        .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let (confirm, _) = pending_note_action_in(
        fixture,
        (ctx, Some(&tree.root)),
        &local.resource.id,
        &local.model,
        66,
        "remember_about_project",
        json!({"project":format!("{slug}/home"), "category":"daily", "observation":"Confirmed.",
            "versionToken":root_slot["versionToken"]}),
    )
    .await;
    let preview = fixture
        .registry
        .preview_proposed_diff(owner.clone(), confirm.clone())
        .await
        .unwrap();
    assert_eq!(
        preview.memory.unwrap()["projectFolder"],
        json!(tree.root.folder_id)
    );
    let applied = fixture
        .registry
        .apply_proposed_diff(owner.clone(), confirm)
        .await
        .unwrap();
    assert_eq!(applied.result["noteId"], root_slot["noteId"]);
    for (tag, destination) in [(160, "Child"), (164, ""), (179, "does-not-exist-anywhere")] {
        let result = super::proposal_note_cases::try_pending_note_action_in(
            fixture,
            (ctx, None),
            &local.resource.id,
            &local.model,
            tag,
            "move_note",
            json!({"ref":root_slot["noteId"], "toFolder":destination}),
        )
        .await;
        assert!(
            matches!(result, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic })) if diagnostic.reason == ValidationReason::InvalidState)
        );
    }
    // Direct MCP `move_note` on fixed memory must reject with InvalidState too.
    let direct_move = call(
        fixture,
        owner,
        165,
        "move_note",
        json!({"ref": root_slot["noteId"], "toFolder": "Child"}),
    )
    .await;
    assert!(
        matches!(
            direct_move,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "direct move_note on fixed memory must fail InvalidState, got {:?}",
        direct_move.err()
    );
}
