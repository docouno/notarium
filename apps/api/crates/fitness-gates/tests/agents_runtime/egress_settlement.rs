//! Error settlement and receipt provenance on both canonical backends.
use super::{
    boundary_invariants::SettlementFault,
    project_tree::{ProjectTree, change, mutation, owner, shared_history},
    runtime_ability_cases::{LoopbackProvider, approve_disclosure, identity, loopback_provider},
    *,
};
use notarium_agents::mcp::PersonalToolInvocation;
use notarium_core::{
    auth::{ChatAudience, EngineAuthContext, SpaceRole},
    classes::DocClass,
    error::{CommitEffect, RetryAdvice, ValidationReason},
    model::{FolderRef, Lifecycle},
};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_egress_settlement() {
    Box::pin(exercise(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_egress_settlement() {
    Box::pin(exercise(true)).await;
}

struct Case<'a> {
    fixture: &'a RuntimeFixture,
    scope: SpaceContext,
    slug: String,
    local: LoopbackProvider,
    blind: LoopbackProvider,
}

impl Case<'_> {
    fn registry_with_fault(
        &self,
        local: &LoopbackProvider,
        fault: SettlementFault,
    ) -> ToolRegistry {
        self.registry_with_catalog(
            local,
            super::boundary_invariants::settlement_catalog(self.fixture, fault),
        )
    }

    fn registry_with_catalog(
        &self,
        local: &LoopbackProvider,
        catalog: Arc<dyn ControlCatalogPort>,
    ) -> ToolRegistry {
        ToolRegistry::new(
            Arc::new(ControlPlane::new(local.provider.clone())),
            catalog,
            Arc::new(TestEngine(
                self.fixture.canonical.clone(),
                self.fixture.projections.clone(),
            )),
            self.fixture.control.clone(),
        )
    }

    fn run(&self, tag: u8) -> EngineAuthContext {
        let auth = self.scope.auth();
        auth.for_agent_run(
            AgentRunId::from_bytes([tag; 16]),
            self.scope.scope().space_id.clone(),
            ChatAudience::Personal,
            auth.spaces().clone(),
        )
        .unwrap()
    }

    fn ctx(&self, tag: u8, project: Option<&FolderRef>) -> McpInvocationContext {
        invocation(&self.local, self.run(tag), tag, project)
    }

    fn doc_reader(&self, tag: u8, pin: Option<&FolderRef>) -> McpInvocationContext {
        let auth = self.scope.auth();
        let id = &self.scope.scope().space_id;
        let mut grants = auth.spaces().clone();
        let grant = grants.get_mut(id).unwrap();
        grant.role = SpaceRole::Editor;
        grant.read_classes = [DocClass::UserDoc, DocClass::AgentMemory].into();
        grant.write_classes = [DocClass::AgentMemory].into();
        let reader = auth
            .for_agent_run(
                AgentRunId::from_bytes([tag; 16]),
                id.clone(),
                ChatAudience::Personal,
                grants,
            )
            .unwrap();
        invocation(&self.local, reader, tag, pin)
    }

    fn viewer(&self, tag: u8) -> McpInvocationContext {
        invocation(&self.local, self.viewer_auth(tag), tag, None)
    }

    fn viewer_auth(&self, tag: u8) -> EngineAuthContext {
        let auth = self.scope.auth();
        let id = &self.scope.scope().space_id;
        let mut grants = auth.spaces().clone();
        let grant = grants.get_mut(id).unwrap();
        grant.role = SpaceRole::Viewer;
        grant.write_classes.clear();
        auth.for_agent_run(
            AgentRunId::from_bytes([tag; 16]),
            id.clone(),
            ChatAudience::Personal,
            grants,
        )
        .unwrap()
    }

    async fn folder(&self, path: &str) -> FolderRef {
        self.fixture
            .canonical
            .ensure_folder_path(
                self.scope.clone(),
                mutation(
                    &self.scope,
                    EnsureFolderPath {
                        base: None,
                        path: path.into(),
                    },
                ),
            )
            .await
            .unwrap()
            .folder
    }

    async fn mark(&self, folder: &FolderRef, slug: &str) {
        let store = &self.fixture.canonical;
        let is_root = folder.folder_id
            == store
                .read_space(&folder.space_id)
                .await
                .unwrap()
                .root_folder_id;
        let command = change(
            store,
            &self.scope,
            folder,
            MarkProject {
                folder: folder.folder_id.clone(),
                project_slug: slug.into(),
                display_name: is_root.then(|| slug.into()),
            },
        )
        .await;
        store
            .mark_project(self.scope.clone(), command)
            .await
            .unwrap();
    }

    async fn note(&self, folder: &FolderRef, id: NoteId, slug: &str, class: DocClass) {
        let carrier = if class == DocClass::EncryptedNote {
            super::review_regressions::AGE_ARMOR.into()
        } else {
            format!("# {slug}\n\nBody.\n")
        };
        self.note_with_carrier(folder, id, slug, class, carrier)
            .await;
    }

    async fn note_with_carrier(
        &self,
        folder: &FolderRef,
        id: NoteId,
        slug: &str,
        class: DocClass,
        carrier: String,
    ) {
        self.fixture
            .canonical
            .create_note(
                self.scope.clone(),
                mutation(
                    &self.scope,
                    CreateNote {
                        note: id,
                        slug: slug.into(),
                        class,
                        carrier,
                        folder_page: false,
                        parent: Some(folder.folder_id.clone()),
                    },
                ),
            )
            .await
            .unwrap();
    }

    async fn move_to(&self, note: &NoteId, parent: &FolderRef, slug: &str) {
        self.fixture
            .canonical
            .move_note(
                self.scope.clone(),
                mutation(
                    &self.scope,
                    MoveNote {
                        note: note.clone(),
                        parent: Some(parent.folder_id.clone()),
                        slug: slug.into(),
                    },
                ),
            )
            .await
            .unwrap();
    }

    async fn relocate(&self, folder: &FolderRef, parent: &FolderRef) {
        let store = &self.fixture.canonical;
        let command = change(
            store,
            &self.scope,
            folder,
            MoveFolder {
                folder: folder.folder_id.clone(),
                new_parent: Some(parent.folder_id.clone()),
            },
        )
        .await;
        store
            .move_folder(self.scope.clone(), command)
            .await
            .unwrap();
    }

    async fn set_lock(&self, folder: &FolderRef, locked: bool) {
        self.fixture
            .canonical
            .set_folder_write_lock(self.scope.clone(), folder.folder_id.clone(), locked)
            .await
            .unwrap();
    }

    async fn trash(&self, folder: &FolderRef) {
        let store = &self.fixture.canonical;
        let space = store.read_space(&folder.space_id).await.unwrap();
        let current = store
            .resolve_folder_path(
                self.scope.clone(),
                Some(folder.folder_id.clone()),
                String::new(),
            )
            .await
            .unwrap()
            .unwrap();
        store
            .set_folder_lifecycle(
                self.scope.scope(),
                space.active_epoch,
                &folder.folder_id,
                &current.revision,
                Lifecycle::Trashed,
                self.scope.auth().principal(),
                None,
            )
            .await
            .unwrap();
    }

    async fn binding(&self, tag: u8, project: Option<&FolderRef>) -> PersonalToolInvocation {
        let thread = ChatThreadId::from_bytes([tag; 16]);
        let store = &self.fixture.canonical;
        store
            .create_chat(
                self.scope.clone(),
                mutation(
                    &self.scope,
                    CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: self.scope.auth().principal().clone(),
                        project_folder: project.map(|folder| folder.folder_id.clone()),
                        title: "Settlement".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let outcome = store
            .claim_active_run(
                SpaceContext::new(self.run(tag), self.scope.scope().clone(), budget()).unwrap(),
                ClaimChatRun {
                    thread: thread.clone(),
                    run: AgentRunId::from_bytes([tag; 16]),
                    expected_leaf: ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome, ClaimChatRunOutcome::Claimed);
        PersonalToolInvocation {
            owner: self.fixture.human.clone(),
            source: self.scope.scope().clone(),
            thread,
            leaf: ThreadEntrySeq::ZERO,
        }
    }

    fn proposal(&self, tag: u8, pin: Option<&FolderRef>) -> McpInvocationContext {
        let auth = self.run(if pin.is_some() {
            PINNED_PROPOSAL
        } else {
            PROPOSAL
        });
        auth.taint().mark_external_read();
        invocation(&self.blind, auth, tag, pin)
    }
}

const PROPOSAL: u8 = 190;
const PINNED_PROPOSAL: u8 = 191;

fn invocation(
    local: &LoopbackProvider,
    auth: EngineAuthContext,
    tag: u8,
    pin: Option<&FolderRef>,
) -> McpInvocationContext {
    let auth = match pin {
        Some(project) => auth.restrict_to_project(project).unwrap(),
        None => auth,
    };
    McpInvocationContext {
        account: AccountContext::new(auth, budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project: pin.cloned(),
        },
        request_key: CommandKey::from_bytes([tag; 16]),
    }
}

fn consent_request(
    local: &LoopbackProvider,
    auth: EngineAuthContext,
    tag: u8,
    pin: Option<&FolderRef>,
) -> McpInvocationContext {
    let mut request = invocation(local, auth, tag, pin);
    request.request_key =
        CommandKey::from_bytes([0xb6, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    request
}

async fn exercise(pg: bool) {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    let mut fixture = RuntimeFixture::open_named(pg, "egress_settlement").await;
    let shared = owner(&fixture.control, shared_history(&fixture).await).await;
    // The Personal proposal owner needs the new Shared Space grant.
    fixture.human = AccountContext::new(shared.auth().clone(), budget());
    let scope = fixture.personal_scope().await;
    let space = fixture
        .canonical
        .read_space(&scope.scope().space_id)
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &fixture.human, &listener, 210, true).await;
    let blind = loopback_provider(&fixture, &fixture.human, &listener, 220, true).await;
    for (provider, tag, classes) in [
        (
            &local,
            214,
            BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]),
        ),
        (&blind, 224, BTreeSet::from([DocClass::UserDoc])),
    ] {
        approve_disclosure(
            &fixture,
            &fixture.human,
            provider,
            tag,
            ProviderAttachmentTarget::Personal {
                owner: scope.auth().principal().clone(),
                space: space.scope.space_id.clone(),
            },
            classes,
        )
        .await;
    }
    let case = Case {
        fixture: &fixture,
        scope,
        slug: space.slug,
        local,
        blind,
    };
    let root = case.folder("").await;
    let cursor = Box::pin(unmarked_root_cursor(&case, &root)).await;
    Box::pin(delete_receipts(&case, &root)).await;
    Box::pin(root_link_receipts(&case, &root)).await;
    Box::pin(root_folder_writes(&case, &root)).await;
    let project = case.folder("work").await;
    case.mark(&project, "work").await;
    Box::pin(marked_cursor_rejections(&case, &root, &project, &cursor)).await;
    let nested = case.folder("team/docs").await;
    case.mark(&nested, "docs").await;
    let binding = case.binding(PROPOSAL, None).await;
    Box::pin(memory_move_proposals(&case, &root, &binding)).await;
    Box::pin(collisions(&case, &project, &binding)).await;
    Box::pin(path_probes(&case, &nested, &binding)).await;
    Box::pin(folder_replay_paths(&case, &root, &project)).await;
    Box::pin(nested_writes(&case, &nested)).await;
    let peer = case.folder("peer").await;
    case.mark(&peer, "peer").await;
    Box::pin(primary_project_reads(&case, &project, &peer, &binding)).await;
    Box::pin(stale_child_disclosure(&case, &project)).await;
    Box::pin(stale_project_cursors(&case, &listener, &project, &peer)).await;
    Box::pin(link_replay_authority(&case, &project, &peer)).await;
    Box::pin(link_after_source_move(&case, &project, &peer)).await;
    Box::pin(cross_project_stable_target_narrowing(
        &case, &listener, &project, &peer,
    ))
    .await;
    Box::pin(conflict_after_project_mark(&case)).await;
    Box::pin(create_after_project_mark(&case)).await;
    Box::pin(readonly_note_replays(&case, &project, &peer)).await;
    Box::pin(readonly_folder_replays(&case, &project)).await;
    Box::pin(move_project_drift(&case, &project, &peer)).await;
    Box::pin(revoked_readonly_witnesses(&case, &listener)).await;
    Box::pin(revoked_batch_class(&case, &listener, &project)).await;
    Box::pin(trashed_project_links(&case, &project)).await;
    Box::pin(rejected_title_links(&case, &project)).await;
    Box::pin(trashed_nested_destination(&case, &project)).await;
    Box::pin(rename_during_project_move(&case, &peer)).await;
    Box::pin(trashed_link_targets(&case, &project, &peer)).await;
    Box::pin(moved_destinations(&case, &root, &project, &peer)).await;
    Box::pin(locked_create_replay(&case, &project, &peer)).await;
    Box::pin(fresh_note_destination(&case, &project)).await;
    Box::pin(fresh_folder_destinations(&case, &root)).await;
    Box::pin(nested_prefix_probe(&case, &project, &peer)).await;
    Box::pin(viewer_writes(&case, &project)).await;
    Box::pin(viewer_memory(&case, &peer)).await;
    Box::pin(external_memory_replay(&case, &peer)).await;
    Box::pin(locked_folder(&case, &nested, &binding)).await;
    Box::pin(folder_conflicts(&case, &project)).await;
    Box::pin(depth_limit(&case, &binding)).await;
    Box::pin(link_settlement(&case, &project, &root)).await;
    Box::pin(catalog_failures(&case, &binding)).await;
    Box::pin(full_memory(&case, &project, &nested)).await;
    Box::pin(revoked_memory_class(&case, &listener, &project)).await;
    Box::pin(blind_memory(&case, &root, &project, &nested)).await;
    Box::pin(shared_root_delete(&case, &shared)).await;
    Box::pin(cover_cursors(&case)).await;
    // Keep this project independent of the ability used in the collision cases.
    let skills = case.folder("skill-links").await;
    case.mark(&skills, "skill-links").await;
    Box::pin(trashed_skill_link(&case, &skills)).await;
    Box::pin(revoked_receipts(&case, &project)).await;
    Box::pin(link_replay_after_restore(&case, &project)).await;
    drop(case);
    fixture.close().await;
}

fn has_folder(egress: &BranchEgressScope, folder: &FolderRef, project: &FolderRef) -> bool {
    egress
        .folders
        .iter()
        .any(|w| w.reference == *folder && w.matches_project(project))
}

fn assert_unknown_commit(error: PortError) {
    assert!(
        matches!(error, PortError::Unavailable(ref failure)
        if failure.effect() == CommitEffect::Unknown
            && failure.retry() == RetryAdvice::RetrySameCommand),
        "{error:?}"
    );
}

async fn unmarked_root_cursor(case: &Case<'_>, root: &FolderRef) -> String {
    let registry = &case.local.registry;
    case.folder("inbox").await;
    let outbox = case.folder("outbox").await;
    let notes = [NoteId::from_bytes([201; 16]), NoteId::from_bytes([202; 16])];
    for (index, note) in notes.iter().enumerate() {
        case.note(
            &outbox,
            note.clone(),
            &format!("letter-{index}"),
            DocClass::UserDoc,
        )
        .await;
    }
    case.fixture.projections.install(engine::ProjectionFixture {
        view_owner: notarium_core::model::NoteRef {
            space_id: root.space_id.clone(),
            note_id: notes[0].clone(),
        },
        notes: notes.into(),
    });
    let first = registry
        .call_tool_with_egress_for_test(
            case.ctx(201, None),
            "list_notes",
            json!({"path":"outbox","limit":1}),
        )
        .await
        .unwrap();
    let cursor = first.structured_content["nextCursor"].as_str().unwrap();
    for (tag, path, reason) in [
        (202, "inbox", ValidationReason::CursorScopeMismatch),
        (203, "missing", ValidationReason::CursorStale),
    ] {
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(
                invocation(&case.local, case.run(201), tag, None),
                "list_notes",
                json!({"path":path,"cursor":cursor,"limit":1}),
            )
            .await
            .err()
            .expect("the cursor belongs to outbox");
        assert_eq!(error, PortError::Domain(DomainError::validation(reason)));
        assert!(egress.space_metadata.contains(&root.space_id));
    }
    let pin = case.folder("cursor-pin").await;
    case.mark(&pin, "cursor-pin").await;
    for (tag, args) in [
        (83, json!({"path":"","cursor":cursor,"limit":1})),
        (84, json!({"cursor":cursor,"limit":1})),
    ] {
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(
                invocation(&case.local, case.run(201), tag, None),
                "list_notes",
                args,
            )
            .await
            .err()
            .expect("the cursor belongs to outbox");
        assert_eq!(
            error,
            PortError::Domain(DomainError::validation(
                ValidationReason::CursorScopeMismatch
            ))
        );
        assert!(egress.folders.iter().any(|w| w.reference == *root));
        assert!(egress.space_metadata.contains(&root.space_id));
        verify_narrowing(case, tag, &pin, egress, false).await;
    }
    cursor.to_owned()
}

async fn marked_cursor_rejections(
    case: &Case<'_>,
    root: &FolderRef,
    work: &FolderRef,
    cursor: &str,
) {
    let inbox = case.folder("work/inbox").await;
    let outbox = case.folder("outbox").await;
    let handle = format!("{}/work", case.slug);
    let mismatch = ValidationReason::CursorScopeMismatch;
    let stale = ValidationReason::CursorStale;
    // The cursor predates the root mark, which also changed outbox's ancestry.
    for (tag, mut args, reason, folder, project, wide) in [
        (
            85,
            json!({"project":handle,"path":"inbox"}),
            mismatch,
            &inbox,
            work,
            false,
        ),
        (
            86,
            json!({"project":handle,"path":"missing"}),
            stale,
            work,
            work,
            true,
        ),
        (87, json!({}), mismatch, root, root, false),
        (88, json!({"path":"outbox"}), stale, &outbox, root, false),
    ] {
        args["cursor"] = json!(cursor);
        args["limit"] = json!(1);
        let (error, egress) = *case
            .local
            .registry
            .call_tool_with_egress_for_test(
                invocation(&case.local, case.run(201), tag, None),
                "list_notes",
                args,
            )
            .await
            .err()
            .expect("the folder or its placement changed");
        assert_eq!(error, PortError::Domain(DomainError::validation(reason)));
        assert!(has_folder(&egress, folder, project));
        assert_eq!(egress.space_metadata.contains(&root.space_id), wide);
        verify_narrowing(case, tag, project, egress, !wide).await;
    }
}

async fn stale_child_disclosure(case: &Case<'_>, work: &FolderRef) {
    let child = case.folder("work/stale-parent/child").await;
    let (entered, resume) = case.fixture.projections.pause_after_child_folders();
    let pending = case.local.registry.call_tool_with_egress_for_test(
        case.ctx(57, None),
        "list_notes",
        json!({"project":format!("{}/work",case.slug),"path":"stale-parent"}),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.mark(&child, "stale-child").await;
        resume.send(()).unwrap();
    });
    let (error, egress) = *result.err().expect("project changed before disclosure");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );
    assert!(has_folder(&egress, &child, &child));
    assert!(egress.space_metadata.contains(&work.space_id));
    verify_narrowing(case, 57, work, egress, false).await;
}

async fn stale_project_cursors(
    case: &Case<'_>,
    listener: &TcpListener,
    work: &FolderRef,
    peer: &FolderRef,
) {
    let store = &case.fixture.canonical;
    let parent = case.folder("work/parent").await;
    let space = store.read_space(&work.space_id).await.unwrap();
    // The first page and its lookahead both stop before the nested project.
    for (tag, name) in [(1, "a"), (2, "b"), (3, "z")] {
        store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: space.scope.clone(),
                active_epoch: space.active_epoch,
                folder_id: FolderId::from_bytes([tag; 16]),
                parent: Some(parent.folder_id.clone()),
                slug: name.into(),
                display_name: name.into(),
                is_project: name == "z",
                project_slug: (name == "z").then(|| name.into()),
                actor: case.scope.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let handle = format!("{}/work", case.slug);
    let list = |tag, key, cursor: Option<&Value>| {
        let mut args = json!({"project":handle,"path":"parent","limit":1});
        if let Some(cursor) = cursor {
            args["cursor"] = json!(cursor.as_str().unwrap());
        }
        case.local.registry.call_tool_with_egress_for_test(
            invocation(&case.local, case.run(tag), key, None),
            "list_notes",
            args,
        )
    };
    let nested = case.folder("work/parent/z").await;
    // Mutating the Space root project between pages must neither leak root mutations across
    // project narrowing without `space_metadata` nor spuriously invalidate notes-only cursors.
    let root = case.folder("").await;
    let notes_only = case.folder("work/notes-only").await;
    let n1 = NoteId::from_bytes([54; 16]);
    let n2 = NoteId::from_bytes([55; 16]);
    case.note(&notes_only, n1.clone(), "n1", DocClass::UserDoc)
        .await;
    case.note(&notes_only, n2.clone(), "n2", DocClass::UserDoc)
        .await;
    case.fixture.projections.install(engine::ProjectionFixture {
        view_owner: notarium_core::model::NoteRef {
            space_id: root.space_id.clone(),
            note_id: n1.clone(),
        },
        notes: vec![n1, n2],
    });
    let before_root_notes = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            invocation(&case.local, case.run(54), 54, None),
            "list_notes",
            json!({"project":handle,"path":"notes-only","limit":1}),
        )
        .await
        .unwrap();
    let notes_cursor = before_root_notes.structured_content["nextCursor"]
        .as_str()
        .expect("notes-only page 1 must emit nextCursor")
        .to_owned();
    let before_root_folders = list(151, 151, None).await.unwrap();
    let root_rename = RenameProject {
        folder: root.folder_id.clone(),
        project_slug: None,
        display_name: Some("Root Renamed".into()),
    };
    store
        .rename_project(
            case.scope.clone(),
            change(store, &case.scope, &root, root_rename).await,
        )
        .await
        .unwrap();
    let (root_notes_err, root_notes_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            invocation(&case.local, case.run(54), 55, None),
            "list_notes",
            json!({
                "project": handle,
                "path": "notes-only",
                "limit": 1,
                "cursor": notes_cursor,
            }),
        )
        .await
        .err()
        .expect("notes continuation observes Space-wide cut advance after root rename");
    assert_eq!(
        root_notes_err,
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );
    assert!(root_notes_egress.space_metadata.contains(&work.space_id));
    verify_narrowing(case, 26, work, root_notes_egress, false).await;
    let (root_folder_err, root_folder_egress) = *list(
        151,
        152,
        Some(&before_root_folders.structured_content["nextCursor"]),
    )
    .await
    .err()
    .expect("child-folder continuation observes Space-wide project update");
    assert_eq!(
        root_folder_err,
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );
    assert!(root_folder_egress.space_metadata.contains(&work.space_id));
    verify_narrowing(case, 27, work, root_folder_egress, false).await;

    let first = list(137, 137, None).await.unwrap();
    assert!(!has_folder(&first.egress, &nested, &nested));
    let rename = RenameProject {
        folder: nested.folder_id.clone(),
        project_slug: Some("renamed-z".into()),
        display_name: None,
    };
    store
        .rename_project(
            case.scope.clone(),
            change(store, &case.scope, &nested, rename).await,
        )
        .await
        .unwrap();
    let (error, egress) = *list(137, 138, Some(&first.structured_content["nextCursor"]))
        .await
        .err()
        .expect("a nested project changed between pages");
    let stale = PortError::Domain(DomainError::validation(ValidationReason::CursorStale));
    assert_eq!(error, stale);
    assert!(egress.space_metadata.contains(&work.space_id));
    verify_narrowing(case, 138, work, egress, false).await;

    let cover = call(
        case.fixture,
        &case.fixture.human,
        139,
        "create_note",
        json!({"project":handle,"path":"parent","body":"# Cover\n","folderPage":true}),
    )
    .await
    .unwrap();
    let id = NoteId::parse(cover.structured_content["noteId"].as_str().unwrap()).unwrap();
    let first = list(189, 189, None).await.unwrap();
    assert_eq!(first.structured_content["folderPage"]["noteId"], json!(id));
    // Move the cover after the continuation has passed its child cursor check.
    let (entered, resume) = case.fixture.projections.pause_note_metadata();
    let pending = list(189, 223, Some(&first.structured_content["nextCursor"]));
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.move_to(&id, peer, "index").await;
        resume.send(()).unwrap();
    });
    let (error, egress) = *result.err().expect("the cover left the directory");
    assert_eq!(error, stale);
    assert!(
        egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == id && w.matches_project(peer))
    );
    verify_narrowing(case, 223, work, egress, false).await;

    // Moving the directory itself during folder_page must roll back stale page_checkpoint
    // folder witnesses so the owner's branch stays live-verifiable.
    let moving = case.folder("work/moving-parent").await;
    for sub in ["a", "b"] {
        let _ = case.folder(&format!("work/moving-parent/{sub}")).await;
    }
    let moving_cover = call(
        case.fixture,
        &case.fixture.human,
        153,
        "create_note",
        json!({"project":handle,"path":"moving-parent","body":"# Moving Cover\n","folderPage":true}),
    )
    .await
    .unwrap();
    let moving_cover_id =
        NoteId::parse(moving_cover.structured_content["noteId"].as_str().unwrap()).unwrap();
    let list_moving = |key, cursor: Option<&Value>| {
        let mut args = json!({"project":handle,"path":"moving-parent","limit":1});
        if let Some(cursor) = cursor {
            args["cursor"] = json!(cursor.as_str().unwrap());
        }
        case.local.registry.call_tool_with_egress_for_test(
            invocation(&case.local, case.run(151), key, None),
            "list_notes",
            args,
        )
    };
    let page1 = list_moving(154, None).await.unwrap();
    let (entered, resume) = case.fixture.projections.pause_note_metadata();
    let pending = list_moving(155, Some(&page1.structured_content["nextCursor"]));
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.relocate(&moving, peer).await;
        resume.send(()).unwrap();
    });
    let (error, egress) = *result.err().expect("the directory itself moved to peer");
    assert_eq!(error, stale);
    assert!(
        egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == moving_cover_id && w.matches_project(peer))
    );
    assert!(!has_folder(&egress, &moving, work));
    assert!(has_folder(&egress, &moving, peer));
    verify_narrowing(case, 41, work, egress, false).await;

    // Revoking provider consent mid-page on a continuation must roll back err_checkpoint.
    let revoked_local = document_memory_provider(case, listener, 152).await;
    let first_rev = revoked_local
        .registry
        .call_tool_with_egress_for_test(
            consent_request(&revoked_local, case.run(152), 152, None),
            "list_notes",
            json!({"project":handle,"path":"parent","limit":1}),
        )
        .await
        .unwrap();
    let attachment = personal_attachment(case, &revoked_local).await;
    let (entered, resume) = case.fixture.projections.pause_child_folders();
    let pending = revoked_local.registry.call_tool_with_egress_for_test(
        consent_request(&revoked_local, case.run(152), 153, None),
        "list_notes",
        json!({
            "project": handle,
            "path": "parent",
            "limit": 1,
            "cursor": first_rev.structured_content["nextCursor"],
        }),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        store
            .rename_project(
                case.scope.clone(),
                change(
                    store,
                    &case.scope,
                    &nested,
                    RenameProject {
                        folder: nested.folder_id.clone(),
                        project_slug: Some("renamed-z-2".into()),
                        display_name: None,
                    },
                )
                .await,
            )
            .await
            .unwrap();
        revoked_local
            .provider
            .revoke_attachment(
                case.fixture.human.clone(),
                AccountMutation {
                    identity: identity(case.fixture, &case.fixture.human, 158).await,
                    input: RevokeProviderAttachment {
                        id: attachment.id,
                        expected: attachment.revision,
                    },
                },
            )
            .await
            .unwrap();
        resume.send(()).unwrap();
    });
    let (error, egress) = *result
        .err()
        .expect("revoked consent during continuation must collapse to ResourceNotFound");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    assert!(egress.is_empty());
}

async fn delete_receipts(case: &Case<'_>, root: &FolderRef) {
    let registry = &case.local.registry;
    let delete = |tag, id: &NoteId, project: Option<&FolderRef>| {
        registry.call_tool_with_egress_for_test(
            case.ctx(tag, project),
            "delete_note",
            json!({"ref": id}),
        )
    };
    let memory = NoteId::from_bytes([1; 16]);
    let doc = NoteId::from_bytes([2; 16]);
    case.note(root, memory.clone(), "unbound", DocClass::AgentMemory)
        .await;
    case.note(root, doc.clone(), "before-mark", DocClass::UserDoc)
        .await;
    for (tag, id) in [(1, &memory), (2, &doc)] {
        let result = delete(tag, id, None).await.unwrap();
        assert_eq!(result.structured_content, json!({"outcome":"trashed"}));
        assert!(result.egress.space_metadata.contains(&root.space_id));
    }
    case.mark(root, "home").await;
    let replay = delete(1, &memory, None).await.unwrap();
    assert!(replay.egress.space_metadata.contains(&root.space_id));
    let replay = delete(2, &doc, None).await.unwrap();
    assert!(has_folder(&replay.egress, root, root));
    assert!(replay.egress.space_metadata.is_empty());

    let pinned = NoteId::from_bytes([3; 16]);
    case.note(root, pinned.clone(), "pinned", DocClass::UserDoc)
        .await;
    for _ in 0..2 {
        let result = delete(3, &pinned, Some(root)).await.unwrap();
        assert!(has_folder(&result.egress, root, root));
        assert!(result.egress.space_metadata.is_empty() && result.egress.notes.is_empty());
    }
    let project = case.folder("receipts").await;
    let folder = case.folder("receipts/sub").await;
    case.mark(&project, "receipts").await;
    let id = NoteId::from_bytes([4; 16]);
    case.note(&folder, id.clone(), "receipt", DocClass::UserDoc)
        .await;
    let edit = || {
        registry.call_tool_with_egress_for_test(
            case.ctx(5, None),
            "edit_note",
            json!({"ref":id,"operation":"append","content":"More."}),
        )
    };
    edit().await.unwrap();
    let fresh = delete(4, &id, None).await.unwrap();
    let replay = edit().await.unwrap();
    assert_eq!(replay.structured_content, json!({"outcome":"edited"}));
    assert!(has_folder(&replay.egress, &folder, &project));
    assert!(has_folder(&fresh.egress, &folder, &project));
    assert!(fresh.egress.space_metadata.is_empty());
    case.trash(&folder).await;
    let replay = delete(4, &id, None).await.unwrap();
    assert!(has_folder(&replay.egress, &project, &project));
    assert!(!has_folder(&replay.egress, &folder, &project));
    assert!(replay.egress.space_metadata.is_empty());
    case.folder("receipts/source").await;
    case.folder("receipts/target").await;
    let move_folder = || {
        registry.call_tool_with_egress_for_test(
            case.ctx(176, Some(&project)),
            "move_folder",
            json!({
                "project": format!("{}/receipts", case.slug),
                "folder": "source",
                "toFolder": "target",
            }),
        )
    };
    move_folder().await.unwrap();
    case.trash(&project).await;
    for result in [move_folder().await, delete(4, &id, Some(&project)).await] {
        let (error, _) = *result
            .err()
            .expect("a trashed project has no visible pinned container");
        assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    }
    let replay = delete(4, &id, None).await.unwrap();
    assert!(replay.egress.space_metadata.contains(&root.space_id));
    assert!(replay.egress.notes.is_empty() && replay.egress.folders.is_empty());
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

async fn memory_move_proposals(
    case: &Case<'_>,
    root: &FolderRef,
    binding: &PersonalToolInvocation,
) {
    let source = case.folder("loose-memory").await;
    let note = NoteId::from_bytes([98; 16]);
    case.note(&source, note.clone(), "loose", DocClass::AgentMemory)
        .await;
    for (tag, path) in [(98, ""), (99, ".abilities")] {
        let auth = case.run(PROPOSAL);
        auth.taint().mark_external_read();
        let result = case
            .local
            .registry
            .call_personal_tool_with_egress_for_test(
                invocation(&case.local, auth, tag, None),
                binding.clone(),
                "move_note",
                json!({"ref":note,"toFolder":path}),
            )
            .await;
        let egress = if path.is_empty() {
            let proposal = result.unwrap();
            assert_eq!(proposal.structured_content["outcome"], "approvalRequired");
            proposal.egress
        } else {
            let (error, egress) = *result.err().expect("a new Space ability boundary");
            assert_eq!(
                error,
                PortError::Domain(DomainError::validation(ValidationReason::InvalidAuthority))
            );
            egress
        };
        assert!(has_folder(&egress, root, root));
        assert!(egress.space_metadata.contains(&root.space_id));
        verify_narrowing(case, tag, root, egress, false).await;
    }
}

async fn collisions(case: &Case<'_>, project: &FolderRef, binding: &PersonalToolInvocation) {
    let args = json!({"project":format!("{}/work", case.slug), "title":"Candidate","body":"Text"});
    for (tag, class) in [
        (10, DocClass::EncryptedNote),
        (11, DocClass::AgentMemory),
        (12, DocClass::Skill),
        (13, DocClass::UserDoc),
    ] {
        let ctx = case.proposal(tag, None);
        let id = derive_created_note_id(
            &AgentRunId::from_bytes([PROPOSAL; 16]),
            &ctx.request_key,
            project,
        );
        if class == DocClass::Skill {
            let mut request = mutation(
                &case.scope,
                CreateNoteAt {
                    note: id.clone(),
                    destination: NoteDestination::EnsureSuffix {
                        base: Some(project.folder_id.clone()),
                        suffix: ".abilities".into(),
                    },
                    slug: "hidden-skill".into(),
                    class,
                    folder_page: false,
                    carrier: "---\nkind: skill\nname: hidden-skill\n---\nInstructions\n".into(),
                },
            );
            request.preconditions.ability_scope = Some(AbilityScope::Project(project.clone()));
            case.fixture
                .canonical
                .create_note_at(case.scope.clone(), request)
                .await
                .unwrap();
        } else {
            case.note(project, id.clone(), &format!("collision-{tag}"), class)
                .await;
        }
        let result = case
            .blind
            .registry
            .call_personal_tool_with_egress_for_test(
                ctx,
                binding.clone(),
                "create_note",
                args.clone(),
            )
            .await;
        if class == DocClass::UserDoc {
            let (error, egress) = *result.err().expect("visible collision");
            assert!(matches!(
                error,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ));
            assert!(egress.notes.iter().any(|w| w.reference.note_id == id));
        } else {
            let result = result.unwrap();
            assert_eq!(result.structured_content["outcome"], "approvalRequired");
            assert!(result.egress.notes.is_empty());
        }
    }
    let ctx = case.ctx(14, None);
    let id = derive_created_note_id(&AgentRunId::from_bytes([14; 16]), &ctx.request_key, project);
    case.note(project, id.clone(), "visible", DocClass::UserDoc)
        .await;
    *case.fixture.projections.fail_create_at.lock().unwrap() =
        Some((id.clone(), DomainError::AbilityWriteForbidden));
    let (error, egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(ctx, "create_note", args)
        .await
        .err()
        .expect("commit fence");
    assert!(
        case.fixture
            .projections
            .fail_create_at
            .lock()
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        error,
        PortError::Domain(DomainError::AbilityWriteForbidden)
    ));
    assert!(egress.notes.iter().any(|w| w.reference.note_id == id));
}

async fn rejected_creates(
    case: &Case<'_>,
    binding: &PersonalToolInvocation,
    first_tag: u8,
    pin: Option<&FolderRef>,
    handle: &str,
    draft: Value,
    expected: DomainError,
) -> Vec<BranchEgressScope> {
    let mut scopes = Vec::new();
    for (offset, batch, proposal) in [
        (0, false, false),
        (1, true, false),
        (2, false, true),
        (3, true, true),
    ] {
        let tag = first_tag + offset;
        let (tool, args) = if batch {
            ("create_notes", json!({"project":handle,"notes":[draft]}))
        } else {
            let mut args = draft.clone();
            args["project"] = json!(handle);
            ("create_note", args)
        };
        let result = if proposal {
            case.blind
                .registry
                .call_personal_tool_with_egress_for_test(
                    case.proposal(tag, pin),
                    binding.clone(),
                    tool,
                    args,
                )
                .await
        } else {
            case.local
                .registry
                .call_tool_with_egress_for_test(case.ctx(tag, pin), tool, args)
                .await
        };
        if batch && !proposal {
            let result = result.unwrap();
            let item = &result.structured_content["results"][0];
            assert_eq!(item["ok"], false);
            assert_eq!(item["error"], expected.code());
            scopes.push(result.egress);
            continue;
        }
        let (error, egress) = *result.err().expect("rejected create");
        if batch {
            // All rejected proposals report an invalid batch.
            assert!(
                matches!(error, PortError::Domain(DomainError::ValidationFailed {diagnostic}) if diagnostic.reason == ValidationReason::InvalidQuery)
            );
        } else {
            assert_eq!(error, PortError::Domain(expected.clone()));
        }
        scopes.push(egress);
    }
    scopes
}

async fn path_probes(case: &Case<'_>, project: &FolderRef, binding: &PersonalToolInvocation) {
    let registry = &case.local.registry;
    let handle = format!("{}/docs", case.slug);
    for (tag, path) in [
        (20, "team/docs/missing"),
        (21, "wrong/docs"),
        (22, "missing"),
    ] {
        let response = registry
            .call_tool_with_egress_for_test(
                case.ctx(tag, None),
                "list_notes",
                json!({
                    "project":handle,"path":path
                }),
            )
            .await
            .unwrap();
        assert_eq!(response.structured_content["items"], json!([]));
        assert!(response.egress.space_metadata.contains(&project.space_id));
    }
    let narrow = registry
        .call_tool_with_egress_for_test(
            case.ctx(23, Some(project)),
            "list_notes",
            json!({"project":handle,"path":"missing"}),
        )
        .await
        .unwrap();
    assert!(narrow.egress.space_metadata.is_empty());

    for (tag, path) in [(24, "team/docs"), (100, "wrong/docs")] {
        for egress in rejected_creates(
            case,
            binding,
            tag,
            None,
            &handle,
            json!({"path":path,"title":"Missing link","body":"Text",
                    "links":[{"relation":"references","to":NoteId::from_bytes([254;16])}]}),
            DomainError::ResourceNotFound,
        )
        .await
        {
            assert!(egress.space_metadata.contains(&project.space_id));
            assert!(egress.notes.is_empty());
        }
    }
    case.folder("team/docs/first").await;
    case.folder("team/docs/external").await;
    for (tag, tool, args) in [
        (
            104,
            "create_note",
            json!({"project":handle,"path":"team/docs/sub","title":"Pasted","body":"Text"}),
        ),
        (
            105,
            "rename_folder",
            json!({"folder":"team/docs/first","name":"unscoped"}),
        ),
    ] {
        let wide = registry
            .call_tool_with_egress_for_test(case.ctx(tag, None), tool, args.clone())
            .await
            .unwrap();
        assert!(wide.egress.space_metadata.contains(&project.space_id));
        let no_docs = case
            .run(tag)
            .restrict_read_classes(
                &project.space_id,
                &[DocClass::Skill, DocClass::AgentMemory].into(),
            )
            .unwrap();
        for key in [tag, tag + 50] {
            let (error, egress) = *registry
                .call_tool_with_egress_for_test(
                    invocation(&case.local, no_docs.clone(), key, None),
                    tool,
                    args.clone(),
                )
                .await
                .err()
                .expect("class admission must precede fresh and replayed path probes");
            let expected = if tool == "rename_folder" {
                DomainError::SpaceReadOnly
            } else {
                DomainError::ResourceNotFound
            };
            assert_eq!(error, PortError::Domain(expected));
            assert!(egress.is_empty());
        }
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.viewer(tag), tool, args.clone())
            .await
            .err()
            .expect("demotion must precede replay of the Space probe");
        assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
        assert!(egress.is_empty());
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.ctx(tag, Some(project)), tool, args)
            .await
            .err()
            .expect("Space-relative route under a project pin");
        assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
        assert!(egress.space_metadata.is_empty());
    }
    let args = json!({"project":handle,"folder":"team/docs/external","name":"external-new"});
    call(
        case.fixture,
        &case.fixture.human,
        106,
        "rename_folder",
        args.clone(),
    )
    .await
    .unwrap();
    let narrowed = AccountContext::new(
        case.scope.auth().restrict_to_project(project).unwrap(),
        budget(),
    );
    let error = call(case.fixture, &narrowed, 106, "rename_folder", args)
        .await
        .err()
        .expect("external replay must reauthorize the probe");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));

    case.folder("team/docs/second").await;
    case.folder("team/docs/dest").await;
    for (tag, tool, mut args, path) in [
        (
            28,
            "rename_folder",
            json!({"project":handle,"name":"renamed"}),
            "team/docs/unscoped",
        ),
        (
            29,
            "move_folder",
            json!({"project":handle,"toFolder":"team/docs/dest"}),
            "second",
        ),
    ] {
        args["folder"] = json!("wrong/docs/missing");
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.ctx(tag, None), tool, args.clone())
            .await
            .err()
            .expect("missing source");
        assert!(matches!(
            error,
            PortError::Domain(DomainError::ResourceNotFound)
        ));
        assert!(egress.space_metadata.contains(&project.space_id));
        args["folder"] = json!(path);
        for _ in 0..2 {
            let response = registry
                .call_tool_with_egress_for_test(case.ctx(tag + 2, None), tool, args.clone())
                .await
                .unwrap();
            assert!(response.egress.space_metadata.contains(&project.space_id));
        }
        // The folder itself remains visible under the pin, but the original
        // Space-relative probe must prevent replay without that authority.
        let (error, _) = *registry
            .call_tool_with_egress_for_test(case.ctx(tag + 2, Some(project)), tool, args)
            .await
            .err()
            .expect("replay must reauthorize the probe");
        assert!(matches!(
            error,
            PortError::Domain(DomainError::ResourceNotFound)
        ));
    }
}

async fn folder_replay_paths(case: &Case<'_>, root: &FolderRef, work: &FolderRef) {
    let registry = &case.local.registry;
    let handle = format!("{}/work", case.slug);
    let folder = case.folder("work/old").await;
    let rename = |tag, pin, args| {
        registry.call_tool_with_egress_for_test(case.ctx(tag, pin), "rename_folder", args)
    };
    let args = json!({"project":handle,"folder":"old","name":"new"});
    rename(120, None, args.clone()).await.unwrap();
    rename(121, None, args.clone()).await.unwrap();
    let local = rename(121, Some(work), args.clone()).await.unwrap();
    assert_eq!(local.structured_content["outcome"], "unchanged");
    assert!(has_folder(&local.egress, &folder, work));
    assert!(local.egress.space_metadata.is_empty());

    case.relocate(&folder, root).await;

    // The old route addressed Work. The new one reaches the same folder
    // through Work's historical alias from the marked root.
    for (tag, args) in [
        (121, args),
        (
            122,
            json!({"project":case.slug,"folder":"work/new","name":"new"}),
        ),
    ] {
        let wide = rename(tag, None, args.clone()).await.unwrap();
        assert_eq!(wide.structured_content["outcome"], "unchanged");
        assert!(wide.egress.space_metadata.contains(&root.space_id));
        let (error, _) = *rename(tag, Some(root), args)
            .await
            .err()
            .expect("the root pin excludes Work");
        assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    }
    let missing = registry
        .call_tool_with_egress_for_test(
            case.ctx(123, None),
            "list_notes",
            json!({"project":case.slug,"path":"missing"}),
        )
        .await
        .unwrap();
    assert_eq!(missing.structured_content["items"], json!([]));
    assert!(missing.egress.space_metadata.contains(&root.space_id));
}

async fn root_folder_writes(case: &Case<'_>, root: &FolderRef) {
    let registry = &case.local.registry;
    case.folder("unscoped-root").await;
    let rename = || {
        registry.call_tool_with_egress_for_test(
            case.ctx(140, None),
            "rename_folder",
            json!({"folder":"unscoped-root","name":"renamed-root"}),
        )
    };
    rename().await.unwrap();
    let replay = rename().await.unwrap();
    assert!(replay.egress.space_metadata.contains(&root.space_id));
    for _ in 0..2 {
        let result = registry
            .call_tool_with_egress_for_test(
                case.ctx(141, None),
                "rename_project",
                json!({"project":case.slug,"slug":"renamed-home"}),
            )
            .await
            .unwrap();
        assert_eq!(result.structured_content["outcome"], "applied");
        assert!(result.egress.space_projects.contains(&root.space_id));
    }
}

async fn readonly_note_replays(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let registry = &case.local.registry;
    let note = NoteId::from_bytes([204; 16]);
    case.note(work, note.clone(), "reader", DocClass::UserDoc)
        .await;
    let dest = case.folder("work/reader-dest").await;
    let writes = [
        (
            204,
            "move_note",
            json!({"ref":note,"toFolder":"work/reader-dest"}),
        ),
        (
            205,
            "edit_note",
            json!({"ref":note,"operation":"append","content":"More."}),
        ),
    ];
    for (tag, tool, args) in &writes {
        registry
            .call_tool_with_egress_for_test(case.ctx(*tag, None), tool, args.clone())
            .await
            .unwrap();
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.doc_reader(*tag, None), tool, args.clone())
            .await
            .err()
            .expect("the editor can read but cannot write documents");
        assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
        assert!(egress.notes.iter().any(|w| {
            w.reference.note_id == note && w.class == DocClass::UserDoc && w.matches_project(work)
        }));
        assert!(egress.space_metadata.is_empty());
        verify_narrowing(case, *tag + 20, peer, egress, false).await;
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.doc_reader(*tag, Some(peer)), tool, args.clone())
            .await
            .err()
            .expect("the pin excludes the source");
        assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
        assert!(egress.is_empty());
    }
    for disposition in [DeleteDisposition::Trash, DeleteDisposition::Purge] {
        case.fixture
            .canonical
            .delete_note(
                case.scope.clone(),
                mutation(
                    &case.scope,
                    DeleteNote {
                        note: note.clone(),
                        disposition,
                    },
                ),
            )
            .await
            .unwrap();
        for (tag, tool, args) in &writes {
            let (error, egress) = *registry
                .call_tool_with_egress_for_test(case.doc_reader(*tag, None), tool, args.clone())
                .await
                .err()
                .expect("the replay must recheck the current lifecycle");
            if disposition == DeleteDisposition::Trash {
                assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
                assert!(has_folder(&egress, &dest, work));
            } else {
                assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
                assert!(egress.is_empty());
            }
        }
    }
}

async fn readonly_folder_replays(case: &Case<'_>, work: &FolderRef) {
    let parent = case.folder("work/replay-lock").await;
    let renamed = case.folder("work/replay-lock/old").await;
    let dest = case.folder("work/replay-lock/dest").await;
    let moved = case.folder("work/parcel").await;
    let project = case.folder("work/replay-lock/project").await;
    case.mark(&project, "replay-project").await;
    let handle = format!("{}/work", case.slug);
    let writes = [
        (
            89,
            "rename_folder",
            json!({"project":handle,"folder":"replay-lock/old","name":"renamed"}),
        ),
        (
            90,
            "move_folder",
            json!({"project":handle,"folder":"parcel","toFolder":"replay-lock/dest"}),
        ),
        (
            91,
            "create_note",
            json!({"project":format!("{}/replay-project",case.slug),"title":"Draft","body":"Text"}),
        ),
    ];
    let registry = &case.local.registry;
    for (tag, tool, args) in &writes {
        registry
            .call_tool_with_egress_for_test(case.ctx(*tag, None), tool, args.clone())
            .await
            .unwrap();
    }
    // Leave the moved source visible so only its original destination is locked.
    case.relocate(&moved, work).await;
    for folder in [&renamed, &dest, &project] {
        case.trash(folder).await;
    }
    case.set_lock(&parent, true).await;
    for (tag, tool, args) in writes {
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.ctx(tag, None), tool, args)
            .await
            .err()
            .expect("a locked ancestor above the trashed target");
        assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
        assert!(has_folder(&egress, &parent, work));
        assert!(egress.space_projects.contains(&work.space_id));
        if tool == "move_folder" {
            assert!(has_folder(&egress, &moved, work));
        }
        if tool == "create_note" {
            assert!(egress.space_metadata.contains(&work.space_id));
        }
        verify_narrowing(case, tag, work, egress, false).await;
    }
    case.set_lock(&parent, false).await;
}

async fn conflict_after_project_mark(case: &Case<'_>) {
    for (tag, tool) in [(38, "move_note"), (45, "create_note")] {
        let path = format!("group-{tag}");
        let group = case.folder(&path).await;
        let dest = format!("{path}/dest");
        let folder = case.folder(&dest).await;
        case.note(
            &folder,
            NoteId::from_bytes([tag; 16]),
            "occupied",
            DocClass::UserDoc,
        )
        .await;
        let args = if tool == "move_note" {
            let source = NoteId::from_bytes([39; 16]);
            case.note(&group, source.clone(), "occupied", DocClass::UserDoc)
                .await;
            json!({"ref":source,"toFolder":dest})
        } else {
            json!({"project":case.slug,"path":dest,"fileName":"occupied","title":"Conflict","body":"Text"})
        };
        let (entered, resume) = case.fixture.projections.pause_after_note_write();
        let request =
            case.local
                .registry
                .call_tool_with_egress_for_test(case.ctx(tag, None), tool, args);
        let (result, ()) = tokio::join!(request, async {
            tokio::time::timeout(budget().remaining, entered)
                .await
                .unwrap()
                .unwrap();
            // Both the source and destination now belong to a new project under the marked root.
            case.mark(&group, &path).await;
            resume.send(()).unwrap();
        });
        let (error, egress) = *result.err().expect("occupied destination");
        assert!(matches!(
            error,
            PortError::Domain(DomainError::PathConflict { .. })
        ));
        assert!(has_folder(&egress, &folder, &group));
        assert!(egress.space_metadata.contains(&group.space_id), "{tool}");
        verify_narrowing(case, tag, &group, egress, false).await;
    }
}

async fn create_after_project_mark(case: &Case<'_>) {
    let group = case.folder("group").await;
    let (entered, resume) = case.fixture.projections.pause_after_note_write();
    let pending = case.local.registry.call_tool_with_egress_for_test(
        case.ctx(15, None),
        "create_note",
        json!({"project":case.slug,"path":"group/dest","title":"Drifted","body":"Text"}),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.mark(&group, "group").await;
        resume.send(()).unwrap();
    });
    let result = result.unwrap();
    assert_eq!(result.structured_content["outcome"], "created");
    assert!(result.egress.space_metadata.contains(&group.space_id));
    assert!(result.egress.space_projects.contains(&group.space_id));
    verify_narrowing(case, 15, &group, result.egress, false).await;
}

async fn move_project_drift(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let registry = &case.local.registry;
    let dest = "work/drift-dest";
    case.folder(dest).await;
    for (tag, replay, locked) in [(94, true, false), (96, false, false), (97, false, true)] {
        let id = NoteId::from_bytes([tag; 16]);
        let slug = format!("drift-{tag}");
        case.note(work, id.clone(), &slug, DocClass::UserDoc).await;
        let args = json!({"ref":id,"toFolder":dest});
        let pending =
            registry.call_tool_with_egress_for_test(case.ctx(tag, None), "move_note", args.clone());
        if replay {
            assert!(pending.await.unwrap().egress.space_metadata.is_empty());
            case.move_to(&id, peer, &slug).await;
            for trashed in [false, true] {
                if trashed {
                    call(
                        case.fixture,
                        &case.fixture.human,
                        95,
                        "delete_note",
                        json!({"ref":id}),
                    )
                    .await
                    .unwrap();
                }
                let (error, egress) = *registry
                    .call_tool_with_egress_for_test(
                        case.doc_reader(tag, None),
                        "move_note",
                        args.clone(),
                    )
                    .await
                    .err()
                    .expect("read-only replay after a project change");
                assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
                assert!(egress.space_metadata.contains(&peer.space_id));
                if trashed {
                    assert!(has_folder(&egress, peer, peer));
                } else {
                    assert!(egress.notes.iter().any(|w| w.reference.note_id == id));
                }
                verify_narrowing(case, tag + u8::from(trashed), peer, egress, false).await;
            }
            continue;
        }
        let (entered, resume) = case.fixture.projections.pause_note_move();
        let (result, ()) = tokio::join!(pending, async {
            tokio::time::timeout(budget().remaining, entered)
                .await
                .unwrap()
                .unwrap();
            case.move_to(&id, peer, &slug).await;
            if locked {
                case.set_lock(peer, true).await;
            }
            resume.send(()).unwrap();
        });
        let (error, egress) = *result.err().expect("concurrent change of source project");
        if locked {
            case.set_lock(peer, false).await;
            assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
        } else {
            assert!(matches!(
                error,
                PortError::Domain(DomainError::RevisionConflict { .. })
            ));
        }
        assert!(egress.notes.iter().any(|w| w.reference.note_id == id));
        assert!(egress.space_metadata.contains(&peer.space_id));
        verify_narrowing(case, tag, peer, egress, false).await;
    }
}

async fn trashed_nested_destination(case: &Case<'_>, work: &FolderRef) {
    let store = &case.fixture.canonical;
    let parent = case.folder("work/locked-parent").await;
    let nested = case.folder("work/locked-parent/nested").await;
    case.mark(&nested, "nested").await;
    let dest = case.folder("work/nested-dest").await;
    let id = NoteId::from_bytes([206; 16]);
    case.note(work, id.clone(), "nested-move", DocClass::UserDoc)
        .await;
    let move_note = || {
        case.local.registry.call_tool_with_egress_for_test(
            case.ctx(206, None),
            "move_note",
            json!({"ref":id,"toFolder":"work/nested-dest"}),
        )
    };
    let fresh = move_note().await.unwrap();
    assert!(fresh.egress.space_metadata.is_empty());
    call(
        case.fixture,
        &case.fixture.human,
        207,
        "move_note",
        json!({"ref":id,"toFolder":"work"}),
    )
    .await
    .unwrap();
    case.relocate(&dest, &nested).await;
    case.trash(&nested).await;
    store
        .set_folder_write_lock(case.scope.clone(), parent.folder_id.clone(), true)
        .await
        .unwrap();
    let replay = move_note().await;
    store
        .set_folder_write_lock(case.scope.clone(), parent.folder_id.clone(), false)
        .await
        .unwrap();
    let (error, egress) = *replay
        .err()
        .expect("a locked ancestor above the trashed project");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(has_folder(&egress, &parent, work));
    assert!(egress.space_metadata.contains(&work.space_id));
    assert!(egress.space_projects.contains(&work.space_id));
    verify_narrowing(case, 206, work, egress, false).await;
}

async fn rename_during_project_move(case: &Case<'_>, peer: &FolderRef) {
    let sub = case.folder("work/sub").await;
    let (entered, resume) = case.fixture.projections.pause_folder_write();
    let pending = case.local.registry.call_tool_with_egress_for_test(
        case.ctx(208, None),
        "rename_folder",
        json!({"project":format!("{}/work", case.slug),"folder":"sub","name":"renamed-sub"}),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.relocate(&sub, peer).await;
        resume.send(()).unwrap();
    });
    let (error, egress) = *result.err().expect("the source moved before commit");
    assert!(matches!(
        error,
        PortError::Domain(DomainError::RevisionConflict { .. })
    ));
    assert!(has_folder(&egress, &sub, peer));
    assert!(egress.space_metadata.contains(&peer.space_id));
    verify_narrowing(case, 208, peer, egress, false).await;
}

async fn moved_destinations(case: &Case<'_>, root: &FolderRef, work: &FolderRef, peer: &FolderRef) {
    let registry = &case.local.registry;
    // A root destination has no parent ID in the historical note snapshot.
    let traveller = NoteId::from_bytes([199; 16]);
    case.note(work, traveller.clone(), "via-root", DocClass::UserDoc)
        .await;
    let to_root = || {
        registry.call_tool_with_egress_for_test(
            case.ctx(199, None),
            "move_note",
            json!({"ref":traveller,"toFolder":""}),
        )
    };
    to_root().await.unwrap();
    call(
        case.fixture,
        &case.fixture.human,
        200,
        "move_note",
        json!({"ref":traveller,"toFolder":"work"}),
    )
    .await
    .unwrap();
    let returned = to_root().await.unwrap();
    assert!(has_folder(&returned.egress, root, root));
    assert!(returned.egress.space_metadata.contains(&root.space_id));

    let dest = case.folder("work/dest").await;
    let id = NoteId::from_bytes([144; 16]);
    case.note(work, id.clone(), "traveller", DocClass::UserDoc)
        .await;
    let args = json!({"ref":id,"toFolder":"work/dest"});
    let move_note = |pin| {
        registry.call_tool_with_egress_for_test(case.ctx(144, pin), "move_note", args.clone())
    };
    let fresh = move_note(None).await.unwrap();
    assert!(fresh.egress.space_metadata.is_empty());
    let (error, _) = *case
        .registry_with_fault(
            &case.local,
            SettlementFault::HiddenFolderOrigin(dest.clone()),
        )
        .call_tool_with_egress_for_test(case.ctx(144, None), "move_note", args.clone())
        .await
        .err()
        .expect("a replay cannot disclose the hidden destination");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    case.relocate(&dest, root).await;
    let (error, egress) = *move_note(Some(root))
        .await
        .err()
        .expect("the root pin excludes the original project");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    assert!(egress.is_empty());
    let replay = move_note(None).await.unwrap();
    assert!(replay.egress.space_metadata.contains(&root.space_id));

    call(
        case.fixture,
        &case.fixture.human,
        145,
        "move_note",
        json!({"ref":id,"toFolder":"work"}),
    )
    .await
    .unwrap();

    // A folder card inside the root project exposes no project parents.
    let folder = case.folder("parcel").await;
    let move_folder = |tag, pin, path: &str| {
        registry.call_tool_with_egress_for_test(
            case.ctx(tag, pin),
            "move_folder",
            json!({"project":case.slug,"folder":path,"toFolder":"dest"}),
        )
    };
    let moves = [
        (142, "parcel", "applied"),
        (143, "dest/parcel", "unchanged"),
    ];
    for (tag, path, outcome) in moves {
        let fresh = move_folder(tag, None, path).await.unwrap();
        assert_eq!(fresh.structured_content["outcome"], outcome);
        assert!(fresh.egress.space_metadata.is_empty());
    }
    case.relocate(&folder, root).await;

    // Both sources are back in their original projects. Only dest moves to Peer.
    case.relocate(&dest, peer).await;
    let replay = move_note(None).await.unwrap();
    assert!(has_folder(&replay.egress, &dest, peer));
    assert!(replay.egress.space_metadata.contains(&work.space_id));
    for (tag, path, outcome) in moves {
        let replay = move_folder(tag, None, path).await.unwrap();
        assert_eq!(replay.structured_content["outcome"], outcome);
        assert!(has_folder(&replay.egress, &dest, peer));
        assert!(replay.egress.space_metadata.contains(&work.space_id));
        let (error, _) = *move_folder(tag, Some(root), path)
            .await
            .err()
            .expect("the root pin excludes the destination");
        assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    }

    let shadow = case.folder("work/dest").await;
    assert_ne!(shadow, dest);
    for folder in [&shadow, &dest] {
        case.fixture
            .canonical
            .set_folder_write_lock(case.scope.clone(), folder.folder_id.clone(), true)
            .await
            .unwrap();
    }
    let (error, egress) = *move_note(None)
        .await
        .err()
        .expect("the original destination is locked");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(has_folder(&egress, &dest, peer));
    assert!(egress.space_metadata.contains(&work.space_id));
    assert!(egress.space_projects.contains(&work.space_id));
    assert!(!has_folder(&egress, &shadow, work));
    assert!(egress.folder_buckets.is_empty());
    verify_narrowing(case, 151, work, egress, false).await;
    call(
        case.fixture,
        &case.fixture.human,
        209,
        "delete_note",
        json!({"ref":id}),
    )
    .await
    .unwrap();
    let (error, egress) = *move_note(None)
        .await
        .err()
        .expect("the destination remains locked after the source was trashed");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(has_folder(&egress, work, work));
    assert!(has_folder(&egress, &dest, peer));
    assert!(egress.space_metadata.contains(&work.space_id));
    assert!(egress.space_projects.contains(&work.space_id));
    for folder in [&shadow, &dest] {
        case.fixture
            .canonical
            .set_folder_write_lock(case.scope.clone(), folder.folder_id.clone(), false)
            .await
            .unwrap();
    }

    case.fixture
        .canonical
        .delete_note(
            case.scope.clone(),
            mutation(
                &case.scope,
                DeleteNote {
                    note: id.clone(),
                    disposition: DeleteDisposition::Restore,
                },
            ),
        )
        .await
        .unwrap();
    let ancestor = case.folder("peer/locked-ancestor").await;
    case.relocate(&dest, &ancestor).await;
    case.trash(&dest).await;
    case.fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), ancestor.folder_id.clone(), true)
        .await
        .unwrap();
    let (error, egress) = *move_note(None)
        .await
        .err()
        .expect("locked ancestor of a trashed destination");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(has_folder(&egress, &ancestor, peer));
    assert!(egress.space_metadata.contains(&work.space_id));
    assert!(egress.space_projects.contains(&work.space_id));
    assert!(egress.folder_buckets.is_empty());
    case.fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), ancestor.folder_id, false)
        .await
        .unwrap();
}

async fn locked_create_replay(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let store = &case.fixture.canonical;
    let sub = case.folder("work/locked-sub").await;
    let handle = format!("{}/work", case.slug);
    let create = |pin| {
        case.local.registry.call_tool_with_egress_for_test(
            case.ctx(152, pin),
            "create_note",
            json!({"project":handle,"path":"locked-sub","title":"Returned","body":"Text"}),
        )
    };
    let created = create(None).await.unwrap();
    call(
        case.fixture,
        &case.fixture.human,
        153,
        "move_note",
        json!({"ref":created.structured_content["noteId"],"toFolder":"work"}),
    )
    .await
    .unwrap();

    store
        .set_folder_write_lock(case.scope.clone(), sub.folder_id.clone(), true)
        .await
        .unwrap();
    let (error, egress) = *create(None).await.err().expect("locked destination");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(has_folder(&egress, &sub, work));
    store
        .set_folder_write_lock(case.scope.clone(), sub.folder_id.clone(), false)
        .await
        .unwrap();
    call(
        case.fixture,
        &case.fixture.human,
        154,
        "rename_folder",
        json!({"project":handle,"folder":"locked-sub","name":"renamed-sub"}),
    )
    .await
    .unwrap();
    store
        .set_folder_write_lock(case.scope.clone(), sub.folder_id.clone(), true)
        .await
        .unwrap();
    let shadow = case.folder("work/locked-sub").await;
    assert_ne!(shadow, sub);
    for (pin, check_tag) in [(None, 174), (Some(work), 175)] {
        let (error, egress) = *create(pin).await.err().expect("renamed locked destination");
        assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
        assert!(has_folder(&egress, &sub, work));
        assert!(!has_folder(&egress, &shadow, work));
        assert!(egress.folder_buckets.is_empty());
        verify_narrowing(case, check_tag, work, egress, true).await;
    }
    call(
        case.fixture,
        &case.fixture.human,
        222,
        "delete_note",
        json!({"ref":created.structured_content["noteId"]}),
    )
    .await
    .unwrap();
    let (error, egress) = *create(Some(work))
        .await
        .err()
        .expect("locked destination after trash");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(has_folder(&egress, work, work));
    assert!(has_folder(&egress, &sub, work));
    store
        .set_folder_write_lock(case.scope.clone(), sub.folder_id.clone(), false)
        .await
        .unwrap();
    verify_narrowing_with_move(case, 177, work, egress, false, Some((&sub, peer))).await;
}

async fn fresh_note_destination(case: &Case<'_>, work: &FolderRef) {
    let dest = case.folder("work/new-boundary").await;
    let id = NoteId::from_bytes([155; 16]);
    case.note(work, id.clone(), "crossing", DocClass::UserDoc)
        .await;
    let projections = &case.fixture.projections;
    let (entered, resume) = projections.pause_note_metadata();
    let moving = case.local.registry.call_tool_with_egress_for_test(
        case.ctx(155, None),
        "move_note",
        json!({"ref":id,"toFolder":"work/new-boundary"}),
    );
    let (result, ()) = tokio::join!(moving, async {
        // The first read plans the route. The second runs after the journal is sealed.
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        let (routed, proceed) = projections.pause_note_metadata();
        resume.send(()).unwrap();
        tokio::time::timeout(budget().remaining, routed)
            .await
            .unwrap()
            .unwrap();
        case.mark(&dest, "new-boundary").await;
        proceed.send(()).unwrap();
    });
    let result = result.unwrap();
    assert_eq!(result.structured_content["outcome"], "moved");
    assert!(result.egress.space_metadata.contains(&work.space_id));
}

async fn fresh_folder_destinations(case: &Case<'_>, root: &FolderRef) {
    let registry = &case.local.registry;
    let handle = format!("{}/work", case.slug);
    case.folder("work/box").await;
    case.folder("work/ancestor/child").await;
    for (tag, tool, parent, args) in [
        (
            156,
            "move_folder",
            "work/drop",
            json!({"project":handle,"folder":"box","toFolder":"drop"}),
        ),
        (
            157,
            "rename_folder",
            "work/ancestor",
            json!({"project":handle,"folder":"ancestor/child","name":"renamed"}),
        ),
    ] {
        let parent = case.folder(parent).await;
        let (entered, resume) = case.fixture.projections.pause_folder_write();
        let pending = registry.call_tool_with_egress_for_test(case.ctx(tag, None), tool, args);
        let (result, ()) = tokio::join!(pending, async {
            tokio::time::timeout(budget().remaining, entered)
                .await
                .unwrap()
                .unwrap();
            case.relocate(&parent, root).await;
            resume.send(()).unwrap();
        });
        let result = result.unwrap();
        assert_eq!(result.structured_content["outcome"], "applied");
        assert!(result.egress.space_metadata.contains(&root.space_id));
    }

    let (entered, resume) = case.fixture.projections.pause_folder_lookup();
    let pending = registry.call_tool_with_egress_for_test(
        case.ctx(158, None),
        "rename_project",
        json!({"project":case.slug,"displayName":"Proposed home"}),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        call(
            case.fixture,
            &case.fixture.human,
            159,
            "rename_project",
            json!({"project":case.slug,"displayName":"Current home"}),
        )
        .await
        .unwrap();
        resume.send(()).unwrap();
    });
    let (error, egress) = *result
        .err()
        .expect("the root revision changed during planning");
    assert!(matches!(
        error,
        PortError::Domain(DomainError::RevisionConflict { .. })
    ));
    assert!(egress.space_projects.contains(&root.space_id));
}

async fn nested_prefix_probe(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let nested = case.folder("work/work").await;
    case.mark(&nested, "nested-work").await;
    let create = |pin| {
        case.local.registry.call_tool_with_egress_for_test(
            case.ctx(146, pin),
            "create_note",
            json!({
                "project":format!("{}/work",case.slug),"path":"work/work/sub",
                "title":"Ambiguous prefix","body":"Text"
            }),
        )
    };
    // Move the nested project after path selection so the write stays in Work.
    // Only the journal can reveal that the original probe crossed a boundary.
    let (entered, resume) = case.fixture.projections.pause_note_metadata();
    let (fresh, ()) = tokio::join!(create(None), async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.relocate(&nested, peer).await;
        resume.send(()).unwrap();
    });
    let fresh = fresh.unwrap();
    assert!(fresh.egress.space_metadata.contains(&work.space_id));
    let replay = create(None).await.unwrap();
    assert_eq!(replay.structured_content, fresh.structured_content);
    assert!(replay.egress.space_metadata.contains(&work.space_id));
    let (error, _) = *create(Some(work))
        .await
        .err()
        .expect("the Work pin excludes the original prefix probe");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
}

async fn nested_writes(case: &Case<'_>, project: &FolderRef) {
    let registry = &case.local.registry;
    let id = NoteId::from_bytes([124; 16]);
    case.note(project, id.clone(), "movable", DocClass::UserDoc)
        .await;
    let args = json!({"ref":id,"toFolder":"team/docs/dest"});
    let moved = registry
        .call_tool_with_egress_for_test(case.ctx(124, None), "move_note", args.clone())
        .await
        .unwrap();
    assert_eq!(moved.structured_content["outcome"], "moved");
    assert!(moved.egress.space_metadata.contains(&project.space_id));
    let (error, egress) = *registry
        .call_tool_with_egress_for_test(case.doc_reader(124, None), "move_note", args.clone())
        .await
        .err()
        .expect("a readable note and its saved Space probe must both be witnessed");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(
        egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == id && w.matches_project(project))
    );
    assert!(egress.space_metadata.contains(&project.space_id));
    let auth = case.scope.auth();
    let mut grants = auth.spaces().clone();
    let grant = grants.get_mut(&project.space_id).unwrap();
    grant.read_classes = [DocClass::Skill, DocClass::AgentMemory].into();
    grant.write_classes = [DocClass::AgentMemory].into();
    let no_docs = auth
        .for_agent_run(
            AgentRunId::from_bytes([124; 16]),
            project.space_id.clone(),
            ChatAudience::Personal,
            grants,
        )
        .unwrap();
    let (error, egress) = *registry
        .call_tool_with_egress_for_test(
            invocation(&case.local, no_docs, 124, None),
            "move_note",
            args.clone(),
        )
        .await
        .err()
        .expect("class admission precedes the saved Space probe");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    assert!(egress.is_empty());
    let (error, _) = *registry
        .call_tool_with_egress_for_test(case.ctx(124, Some(project)), "move_note", args)
        .await
        .err()
        .expect("the destination used ancestors above the project");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));

    let batch = json!({
        "project":format!("{}/docs", case.slug),
        "notes":[
            {"idempotencyKey":"stripped","title":"Stripped","body":"One","path":"team/docs"},
            {"idempotencyKey":"compared","title":"Compared","body":"Two","path":"local/sub",
             "links":[{"relation":"references","to":id}]},
            {"idempotencyKey":"local","title":"Local","body":"Three","path":"dest"}
        ]
    });
    let pinned = AccountContext::new(
        case.scope.auth().restrict_to_project(project).unwrap(),
        budget(),
    );
    let first = call(
        case.fixture,
        &case.fixture.human,
        125,
        "create_notes",
        batch.clone(),
    )
    .await
    .unwrap();
    let replay = call(case.fixture, &pinned, 126, "create_notes", batch)
        .await
        .unwrap();
    let first = &first.structured_content["results"];
    let replay = &replay.structured_content["results"];
    for index in 0..2 {
        assert_eq!(first[index]["ok"], true);
        assert_eq!(replay[index]["error"], DomainError::ResourceNotFound.code());
    }
    assert_eq!(replay[2]["ok"], true);
    assert_eq!(replay[2]["noteId"], first[2]["noteId"]);
}

async fn link_replay_after_restore(case: &Case<'_>, work: &FolderRef) {
    let source = NoteId::from_bytes([35; 16]);
    case.note(work, source.clone(), "restore-source", DocClass::UserDoc)
        .await;
    // An authored target needs no historical label read before batch execution.
    let args = json!({"links":[{"from":source,"relation":"references","toTitle":"Later"}]});
    let run = || {
        call(
            case.fixture,
            &case.fixture.human,
            35,
            "link_many",
            args.clone(),
        )
    };
    assert_eq!(
        run().await.unwrap().structured_content["results"][0]["ok"],
        true
    );
    restore_space(case, &work.space_id, 35).await;
    assert_eq!(
        run().await.err().expect("the route predates the restore"),
        PortError::Domain(DomainError::validation(
            ValidationReason::HistoryIncarnationMismatch
        ))
    );
}

async fn restore_space(case: &Case<'_>, id: &SpaceId, tag: u8) {
    let store = &case.fixture.canonical;
    let mut space = store.read_space(id).await.unwrap();
    space.scope.incarnation = HistoryIncarnation::from_bytes([tag; 16]);
    store
        .restore_cursors(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: budget(),
            },
            vec![notarium_core::receipt::ChangeCursor {
                scope: space.scope,
                after: space.last_seq,
            }],
        )
        .await
        .unwrap();
}

async fn link_replay_authority(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let source = NoteId::from_bytes([30; 16]);
    let target = NoteId::from_bytes([31; 16]);
    case.note(work, source.clone(), "alias-source", DocClass::UserDoc)
        .await;
    case.note(work, target.clone(), "alias-target", DocClass::UserDoc)
        .await;
    let registry = &case.local.registry;
    let link = || {
        registry.call_tool_with_egress_for_test(
            case.ctx(30, None),
            "link",
            json!({"from":source,"relation":"references","to":target}),
        )
    };
    let create = || {
        registry.call_tool_with_egress_for_test(
            case.ctx(31, None),
            "create_note",
            json!({
                "project":format!("{}/work",case.slug),"title":"Alias draft","body":"Text",
                "links":[{"relation":"references","to":target}]
            }),
        )
    };
    link().await.unwrap();
    let draft = create().await.unwrap().structured_content;
    for (tag, id) in [(33, json!(target)), (34, draft["noteId"].clone())] {
        call(
            case.fixture,
            &case.fixture.human,
            tag,
            "move_note",
            json!({"ref":id,"toFolder":"peer"}),
        )
        .await
        .unwrap();
    }
    case.set_lock(work, true).await;
    let reads = &case.fixture.projections.note_metadata_calls;
    reads.store(0, Ordering::SeqCst);
    let (error, egress) = *link().await.err().expect("locked source");
    case.set_lock(work, false).await;
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "only the locked source may be read"
    );
    assert!(
        egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == source && w.matches_project(work))
    );
    verify_narrowing(case, 30, work, egress, true).await;

    call(
        case.fixture,
        &case.fixture.human,
        37,
        "delete_note",
        json!({"ref":target}),
    )
    .await
    .unwrap();
    case.set_lock(peer, true).await;
    let (error, egress) = *create().await.err().expect("draft left its write project");
    case.set_lock(peer, false).await;
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    assert!(!egress.notes.iter().any(|w| w.matches_project(peer)));
}

async fn link_after_source_move(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let source = NoteId::from_bytes([69; 16]);
    case.note(work, source.clone(), "moving-link", DocClass::UserDoc)
        .await;
    let (entered, resume) = case.fixture.projections.pause_note_metadata();
    let pending = case.local.registry.call_tool_with_egress_for_test(
        case.ctx(69, None),
        "link",
        json!({"from":source,"relation":"references","toTitle":"Later"}),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.move_to(&source, peer, "moving-link").await;
        resume.send(()).unwrap();
    });
    let (error, egress) = *result.err().expect("the link source changed projects");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::ScopeMismatch))
    );
    assert!(egress.space_metadata.contains(&work.space_id));
    assert!(
        egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == source && w.matches_project(peer))
    );
    verify_narrowing(case, 69, work, egress, false).await;

    // Symmetric check for authorize_target: moving target between plan_link and hydrate_journaled.
    let src_t = NoteId::from_bytes([159; 16]);
    let dst_t = NoteId::from_bytes([160; 16]);
    case.note(work, src_t.clone(), "target-move-src", DocClass::UserDoc)
        .await;
    case.note(work, dst_t.clone(), "target-move-dst", DocClass::UserDoc)
        .await;
    let (entered_1, resume_1) = case.fixture.projections.pause_note_metadata();
    let pending = case.local.registry.call_tool_with_egress_for_test(
        case.ctx(159, None),
        "link",
        json!({"from":src_t,"relation":"references","to":dst_t}),
    );
    let (result, ()) = tokio::join!(pending, async {
        // Call #1 reads dst_t in resolve(); let it record project=work, then pause on Call #2 (src_t).
        tokio::time::timeout(budget().remaining, entered_1)
            .await
            .unwrap()
            .unwrap();
        let (entered_2, resume_2) = case.fixture.projections.pause_note_metadata();
        resume_1.send(()).unwrap();
        tokio::time::timeout(budget().remaining, entered_2)
            .await
            .unwrap()
            .unwrap();
        case.move_to(&dst_t, peer, "target-move-dst").await;
        resume_2.send(()).unwrap();
    });
    let (error, egress) = *result.err().expect("the link target changed projects");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::ScopeMismatch))
    );
    assert!(egress.space_metadata.contains(&work.space_id));
    assert!(
        egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == dst_t && w.matches_project(peer))
    );
    verify_narrowing(case, 159, work, egress, false).await;

    // Stable link target against a source with an unclosed fence must still witness the source.
    let fence_src = NoteId::from_bytes([161; 16]);
    let fence_dst = NoteId::from_bytes([162; 16]);
    case.note_with_carrier(
        peer,
        fence_src.clone(),
        "stable-unclosed-src",
        DocClass::UserDoc,
        "```rust\nunclosed".into(),
    )
    .await;
    case.note(
        work,
        fence_dst.clone(),
        "stable-unclosed-dst",
        DocClass::UserDoc,
    )
    .await;
    let (error, egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            case.ctx(160, None),
            "link",
            json!({"from":fence_src,"relation":"references","to":fence_dst}),
        )
        .await
        .err()
        .expect("unclosed fence rejects stable link");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::InvalidQuery))
    );
    assert!(
        egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == fence_src && w.matches_project(peer))
    );
    verify_narrowing(case, 160, work, egress, false).await;
}

async fn cross_project_stable_target_narrowing(
    case: &Case<'_>,
    listener: &TcpListener,
    work: &FolderRef,
    peer: &FolderRef,
) {
    let local = document_memory_provider(case, listener, 161).await;
    let peer_target = NoteId::from_bytes([163; 16]);
    let work_src = NoteId::from_bytes([164; 16]);
    let work_batch_src = NoteId::from_bytes([165; 16]);
    case.note(
        peer,
        peer_target.clone(),
        "cross-proj-target",
        DocClass::UserDoc,
    )
    .await;
    case.note(work, work_src.clone(), "cross-proj-src", DocClass::UserDoc)
        .await;
    case.note(
        work,
        work_batch_src.clone(),
        "cross-proj-batch-src",
        DocClass::UserDoc,
    )
    .await;

    // Seed pure-replay commands under Space-wide consent first.
    let link_replay_req = || {
        local.registry.call_tool_with_egress_for_test(
            consent_request(&local, case.run(161), 161, None),
            "link",
            json!({"from":work_src,"relation":"references","to":peer_target}),
        )
    };
    let batch_replay_req = || {
        local.registry.call_tool_with_egress_for_test(
            consent_request(&local, case.run(162), 162, None),
            "link_many",
            json!({"links":[{"from":work_batch_src,"relation":"references","to":peer_target}]}),
        )
    };
    let create_replay_req = || {
        local.registry.call_tool_with_egress_for_test(
            consent_request(&local, case.run(163), 163, None),
            "create_note",
            json!({
                "project": format!("{}/work", case.slug),
                "title": "Cross Proj Replay",
                "body": "Body",
                "links": [{"relation":"references","to":peer_target}]
            }),
        )
    };
    link_replay_req().await.unwrap();
    batch_replay_req().await.unwrap();
    create_replay_req().await.unwrap();

    let reads = &case.fixture.projections;
    let mut paused = Vec::new();
    for (label, committed, pending) in [
        (
            "link_replay",
            false,
            Box::pin(link_replay_req()) as std::pin::Pin<Box<dyn std::future::Future<Output = _>>>,
        ),
        ("link_many_replay", false, Box::pin(batch_replay_req())),
        ("create_note_replay", false, Box::pin(create_replay_req())),
        (
            "create_note_fresh",
            true,
            Box::pin(local.registry.call_tool_with_egress_for_test(
                consent_request(&local, case.run(164), 164, None),
                "create_note",
                json!({
                    "project": format!("{}/work", case.slug),
                    "title": "Cross Proj Fresh",
                    "body": "Body",
                    "links": [{"relation":"references","to":peer_target}]
                }),
            )),
        ),
    ] {
        let mut pending = pending;
        let (entered, resume) = reads.pause_after_note_write();
        tokio::select! {
            result = &mut pending => panic!("{label} completed before pause: {:?}", result.err()),
            ready = tokio::time::timeout(budget().remaining, entered) => {
                ready.unwrap().unwrap();
            }
        }
        paused.push((label, committed, resume, pending));
    }

    let attachment = personal_attachment(case, &local).await;
    local
        .provider
        .revoke_attachment(
            case.fixture.human.clone(),
            AccountMutation {
                identity: identity(case.fixture, &case.fixture.human, 167).await,
                input: RevokeProviderAttachment {
                    id: attachment.id,
                    expected: attachment.revision,
                },
            },
        )
        .await
        .unwrap();
    approve_disclosure(
        case.fixture,
        &case.fixture.human,
        &local,
        168,
        ProviderAttachmentTarget::Project(work.clone()),
        [DocClass::UserDoc].into(),
    )
    .await;

    for (label, committed, resume, pending) in paused {
        resume.send(()).unwrap();
        let (error, egress) = *pending
            .await
            .err()
            .unwrap_or_else(|| panic!("{label} must fail closed after narrowing to work"));
        assert!(egress.is_empty(), "{label} leaked egress: {egress:?}");
        if committed {
            assert_unknown_commit(error);
        } else {
            assert_eq!(
                error,
                PortError::Domain(DomainError::ResourceNotFound),
                "{label}"
            );
        }
    }
}

async fn trashed_project_links(case: &Case<'_>, work: &FolderRef) {
    let project = case.folder("hidden-links").await;
    case.mark(&project, "hidden-links").await;
    let mut links = Vec::new();
    let mut batch = Vec::new();
    let mut parents = Vec::new();
    for tag in 241..=243 {
        let target = NoteId::from_bytes([tag; 16]);
        let source = NoteId::from_bytes([tag + 3; 16]);
        let slug = format!("hidden-link-{tag}");
        case.note(&project, target.clone(), &slug, DocClass::UserDoc)
            .await;
        let parent = case.folder(&format!("work/sub{}", tag - 240)).await;
        case.note(&parent, source.clone(), &slug, DocClass::UserDoc)
            .await;
        parents.push(parent);
        links.push(json!({"relation":"references","to":target}));
        batch.push(json!({"from":source,"relation":"references","to":target}));
    }
    let requests = [
        (
            241,
            "create_note",
            json!({
                "project":format!("{}/work",case.slug),"title":"Linked draft",
                "body":"Text","links":links
            }),
        ),
        (242, "link_many", json!({"links":batch})),
    ];
    for (tag, tool, args) in &requests {
        case.local
            .registry
            .call_tool_with_egress_for_test(case.ctx(*tag, None), tool, args.clone())
            .await
            .unwrap();
    }
    // Hide the targets between replay authorization and receipt rendering.
    let catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        case.fixture,
        parents.clone(),
    ));
    let registry = case.registry_with_catalog(&case.local, catalog.clone());
    let reads = &case.fixture.projections;
    let (entered, resume) = reads.pause_after_note_write();
    let (tag, tool, args) = &requests[1];
    let pending = registry.call_tool_with_egress_for_test(case.ctx(*tag, None), tool, args.clone());
    let (replay, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.trash(&project).await;
        // Count only rendering. Authorization reads each target's origin before the write.
        reads.note_metadata_calls.store(0, Ordering::SeqCst);
        reads.note_metadata_batch_calls.store(0, Ordering::SeqCst);
        catalog.single_reads.store(0, Ordering::SeqCst);
        catalog.batch_reads.store(0, Ordering::SeqCst);
        resume.send(()).unwrap();
    });
    let replay = replay.unwrap();
    let results = replay.structured_content["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert!(
        results
            .iter()
            .all(|item| item["ok"] == true && item.get("noteId").is_none())
    );
    assert_eq!(reads.note_metadata_batch_calls.load(Ordering::SeqCst), 2);
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    assert_eq!(catalog.single_reads.load(Ordering::SeqCst), 0);
    assert_eq!(catalog.batch_reads.load(Ordering::SeqCst), 1);
    for parent in &parents {
        assert!(has_folder(&replay.egress, parent, work));
    }
    let folders = Arc::new(AtomicUsize::new(0));
    let registry = case.registry_with_fault(
        &case.local,
        SettlementFault::CountSkillContainers {
            container: project,
            abilities: Arc::new(AtomicUsize::new(0)),
            folders: folders.clone(),
        },
    );
    for (tag, tool, args) in requests {
        let replay = registry
            .call_tool_with_egress_for_test(case.ctx(tag, None), tool, args)
            .await
            .unwrap();
        if tool == "link_many" {
            let results = replay.structured_content["results"].as_array().unwrap();
            assert_eq!(results.len(), 3);
            assert!(results.iter().all(|item| item["ok"] == true));
        }
        assert_eq!(folders.swap(0, Ordering::SeqCst), 1, "{tool}");
        assert!(replay.egress.space_metadata.contains(&work.space_id));
        verify_narrowing(case, tag, work, replay.egress, false).await;
    }
}

async fn rejected_title_links(case: &Case<'_>, work: &FolderRef) {
    let mut links = Vec::new();
    for tag in 170..=172 {
        let source = NoteId::from_bytes([tag; 16]);
        case.note_with_carrier(
            work,
            source.clone(),
            &format!("unclosed-{tag}"),
            DocClass::UserDoc,
            "```rust\nunclosed".into(),
        )
        .await;
        links.push(json!({"from":source,"relation":"references","toTitle":"Other"}));
    }
    let reads = &case.fixture.projections;
    let (entered, resume) = reads.pause_after_note_write();
    let pending = case.local.registry.call_tool_with_egress_for_test(
        case.ctx(92, None),
        "link_many",
        json!({"links":links}),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        // Exclude the source revisions read while planning authored links.
        reads.note_metadata_calls.store(0, Ordering::SeqCst);
        reads.note_metadata_batch_calls.store(0, Ordering::SeqCst);
        resume.send(()).unwrap();
    });
    let result = result.unwrap();
    let items = result.structured_content["results"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    for item in items {
        assert_eq!(item["ok"], false);
        assert_eq!(item["error"], "validation_failed");
    }
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    assert_eq!(reads.note_metadata_batch_calls.load(Ordering::SeqCst), 1);
}

async fn trashed_link_targets(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let registry = &case.local.registry;
    let source = NoteId::from_bytes([130; 16]);
    let target = NoteId::from_bytes([131; 16]);
    case.note(work, source.clone(), "link-source", DocClass::UserDoc)
        .await;
    case.note(peer, target.clone(), "link-target", DocClass::UserDoc)
        .await;
    let requests = [
        (
            130,
            "link",
            json!({"from":source,"relation":"references","to":target}),
        ),
        (
            131,
            "create_note",
            json!({
                "project":format!("{}/work",case.slug),"title":"Linked","body":"Text",
                "links":[{"relation":"references","to":target}]
            }),
        ),
    ];
    for (tag, tool, args) in &requests {
        registry
            .call_tool_with_egress_for_test(case.ctx(*tag, None), tool, args.clone())
            .await
            .unwrap();
    }
    call(
        case.fixture,
        &case.fixture.human,
        132,
        "delete_note",
        json!({"ref":target}),
    )
    .await
    .unwrap();
    for (tag, tool, args) in requests {
        let replay = registry
            .call_tool_with_egress_for_test(case.ctx(tag, None), tool, args)
            .await
            .unwrap();
        assert!(has_folder(&replay.egress, peer, peer));
        assert!(replay.egress.space_metadata.is_empty());
        verify_narrowing(case, tag + 3, work, replay.egress, false).await;
    }
}

async fn viewer_writes(case: &Case<'_>, work: &FolderRef) {
    let existing = NoteId::from_bytes([135; 16]);
    case.note(work, existing.clone(), "viewer", DocClass::UserDoc)
        .await;
    for (tag, id) in [(135, existing), (136, NoteId::from_bytes([136; 16]))] {
        for (tool, args) in [
            (
                "edit_note",
                json!({"ref":id,"operation":"append","content":"More."}),
            ),
            (
                "link_many",
                json!({"links":[{"from":id,"relation":"references","toTitle":"Other"}]}),
            ),
        ] {
            let (error, egress) = *case
                .local
                .registry
                .call_tool_with_egress_for_test(case.viewer(tag), tool, args)
                .await
                .err()
                .expect("Viewer must be rejected before locating the source");
            assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
            assert!(egress.is_empty());
        }
    }
}

async fn external_memory_replay(case: &Case<'_>, peer: &FolderRef) {
    let fixture = case.fixture;
    let args = json!({
        "project": format!("{}/work", case.slug),
        "category": "external-replay", "observation": "One"
    });
    let tool = "remember_about_project";
    let pat = fixture.pat(BearerScope::Write, false).await;
    call(fixture, &pat, 211, tool, args.clone()).await.unwrap();
    let auth = pat.auth();
    let mut grants = auth.spaces().clone();
    let grant = grants.get_mut(&peer.space_id).unwrap();
    grant.role = SpaceRole::Editor;
    grant.read_classes = [DocClass::UserDoc, DocClass::AgentMemory].into();
    grant.write_classes = [DocClass::UserDoc].into();
    grant.project_root = Some(peer.folder_id.clone());
    let editor = AccountContext::new(auth.for_pat(grants).unwrap(), budget());
    assert_eq!(editor.auth().grant(), auth.grant());
    for (tag, project) in [(211, "work"), (212, "work"), (213, "peer")] {
        let mut request = args.clone();
        request["project"] = json!(format!("{}/{project}", case.slug));
        let error = call(fixture, &editor, tag, tool, request)
            .await
            .err()
            .expect("memory write admission must precede project pin checks");
        assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    }
}

async fn viewer_memory(case: &Case<'_>, peer: &FolderRef) {
    let registry = &case.local.registry;
    let args = json!({
        "project": format!("{}/work", case.slug),
        "category": "viewer-replay", "observation": "One"
    });
    registry
        .call_tool_with_egress_for_test(case.ctx(160, None), "remember_about_project", args.clone())
        .await
        .unwrap();
    let auth = case.scope.auth();
    let mut grants = auth.spaces().clone();
    let grant = grants.get_mut(&peer.space_id).unwrap();
    grant.role = SpaceRole::Editor;
    grant.write_classes = [DocClass::UserDoc].into();
    for (tag, project, pin) in [
        (178, "work", None),
        (179, "missing", None),
        (160, "work", Some(peer)),
    ] {
        let editor = auth
            .for_agent_run(
                AgentRunId::from_bytes([tag; 16]),
                peer.space_id.clone(),
                ChatAudience::Personal,
                grants.clone(),
            )
            .unwrap();
        let mut request = args.clone();
        request["project"] = json!(format!("{}/{project}", case.slug));
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(
                invocation(&case.local, editor, tag, pin),
                "remember_about_project",
                request,
            )
            .await
            .err()
            .expect("memory write admission precedes project resolution");
        assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
        assert!(egress.is_empty());
    }
    for (tag, slug) in [(180, case.slug.as_str()), (181, "wrong-space")] {
        let mut request = args.clone();
        request["project"] = json!(format!("{slug}/work"));
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.viewer(tag), "remember_about_project", request)
            .await
            .err()
            .expect("demotion precedes pinned Space slug matching");
        assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
        assert!(egress.is_empty());
    }
    let (error, egress) = *registry
        .call_tool_with_egress_for_test(
            invocation(&case.local, case.viewer_auth(160), 160, Some(peer)),
            "remember_about_project",
            args,
        )
        .await
        .err()
        .expect("demotion precedes the saved project check");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(egress.is_empty());

    let (error, egress) = *case
        .blind
        .registry
        .call_tool_with_egress_for_test(
            invocation(&case.blind, case.viewer_auth(161), 161, None),
            "remember_about_user",
            json!({"observation":"One","versionToken":RevisionId::from_bytes([161;16])}),
        )
        .await
        .err()
        .expect("demotion precedes conditional memory read consent");
    assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(egress.is_empty());
}

async fn locked_folder(case: &Case<'_>, project: &FolderRef, binding: &PersonalToolInvocation) {
    let store = &case.fixture.canonical;
    let locked = case.folder("team/docs/locked").await;
    store
        .set_folder_write_lock(case.scope.clone(), locked.folder_id.clone(), true)
        .await
        .unwrap();
    let handle = format!("{}/docs", case.slug);
    for egress in rejected_creates(
        case,
        binding,
        107,
        None,
        &handle,
        json!({"path":"locked","title":"Blocked","body":"Text"}),
        DomainError::SpaceReadOnly,
    )
    .await
    {
        assert!(has_folder(&egress, &locked, project));
        assert!(egress.space_metadata.contains(&project.space_id));
    }
    for (ctx, wide, viewer) in [
        (case.ctx(111, None), true, false),
        (case.ctx(112, Some(project)), false, false),
        (case.viewer(113), false, true),
    ] {
        let (error, egress) = *case
            .local
            .registry
            .call_tool_with_egress_for_test(
                ctx,
                "rename_folder",
                json!({"project":handle,"folder":"locked","name":"blocked"}),
            )
            .await
            .err()
            .expect("locked source");
        assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
        assert_eq!(egress.space_projects.contains(&project.space_id), wide);
        assert_eq!(egress.space_metadata.contains(&project.space_id), wide);
        assert_eq!(has_folder(&egress, &locked, project), !viewer);
        if viewer {
            assert!(egress.is_empty());
        }
    }
    store
        .set_folder_write_lock(case.scope.clone(), locked.folder_id, false)
        .await
        .unwrap();
    for (tag, slug) in [(114, "docs"), (115, "absent")] {
        let address = format!("{}/{slug}", case.slug);
        for (tool, args) in [
            (
                "create_note",
                json!({"project":address,"title":"Test","body":"Text"}),
            ),
            (
                "rename_project",
                json!({"project":address,"slug":"blocked"}),
            ),
        ] {
            let (error, egress) = *case
                .local
                .registry
                .call_tool_with_egress_for_test(case.viewer(tag), tool, args)
                .await
                .err()
                .expect("viewer must fail before project lookup");
            assert_eq!(error, PortError::Domain(DomainError::SpaceReadOnly));
            assert!(egress.is_empty());
        }
    }
}

async fn depth_limit(case: &Case<'_>, binding: &PersonalToolInvocation) {
    let path = vec!["d"; notarium_core::model::MAX_FOLDER_DEPTH].join("/");
    let deep = case.folder(&path).await;
    case.mark(&deep, "deep").await;
    let handle = format!("{}/deep", case.slug);
    let pinned = case.binding(PINNED_PROPOSAL, Some(&deep)).await;
    for (tag, binding, pin) in [(32, binding, None), (36, &pinned, Some(&deep))] {
        for egress in rejected_creates(
            case,
            binding,
            tag,
            pin,
            &handle,
            json!({"path":"x","title":"Overflow","body":"Depth"}),
            DomainError::validation(ValidationReason::InvalidPathComponent),
        )
        .await
        {
            assert!(has_folder(&egress, &deep, &deep), "{egress:?}");
            assert_eq!(
                egress.space_metadata.contains(&deep.space_id),
                pin.is_none()
            );
        }
    }
}

async fn folder_conflicts(case: &Case<'_>, project: &FolderRef) {
    let registry = &case.local.registry;
    let work = format!("{}/work", case.slug);
    let (error, egress) = *registry
        .call_tool_with_egress_for_test(
            case.ctx(40, None),
            "create_note",
            json!({"project":work, "title":"Conflict","fileName":"visible","body":"Text"}),
        )
        .await
        .err()
        .expect("existing note");
    assert!(matches!(
        error,
        PortError::Domain(DomainError::PathConflict { .. })
    ));
    assert!(has_folder(&egress, project, project) && egress.space_metadata.is_empty());
    case.folder("work/a").await;
    case.folder("work/b").await;
    case.folder("work/b/a").await;
    case.folder("scratch").await;
    case.folder("scratch/work").await;
    for (tag, tool, args) in [
        (
            41,
            "rename_folder",
            json!({"project":work,"folder":"a","name":"b"}),
        ),
        (
            42,
            "move_folder",
            json!({"project":work,"folder":"a","toFolder":"b"}),
        ),
        (
            43,
            "rename_folder",
            json!({"project":case.slug,"folder":"scratch","name":"work"}),
        ),
        (
            44,
            "move_folder",
            json!({"project":case.slug,"folder":"scratch/work","toFolder":""}),
        ),
    ] {
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.ctx(tag, None), tool, args.clone())
            .await
            .err()
            .expect("sibling conflict");
        assert!(
            matches!(error, PortError::Domain(DomainError::PathConflict { .. })),
            "{error:?}"
        );
        assert!(egress.space_metadata.is_empty() && !egress.folders.is_empty());
        assert!(egress.space_projects.contains(&project.space_id));
        let (error, egress) = *registry
            .call_tool_with_egress_for_test(case.viewer(tag + 4), tool, args)
            .await
            .err()
            .expect("viewer");
        assert!(matches!(
            error,
            PortError::Domain(
                DomainError::SpaceReadOnly
                    | DomainError::ResourceNotFound
                    | DomainError::AccessDenied
            )
        ));
        assert!(egress.is_empty());
    }
}

async fn root_link_receipts(case: &Case<'_>, root: &FolderRef) {
    let mut links = Vec::new();
    for tag in 215..=217 {
        let note = NoteId::from_bytes([tag; 16]);
        case.note(
            root,
            note.clone(),
            &format!("root-source-{tag}"),
            DocClass::UserDoc,
        )
        .await;
        links.push(json!({"from":note,"relation":"references","toTitle":"Later"}));
    }
    let args = json!({"links":links});
    let ctx = || case.ctx(215, Some(root));
    // Only the last two writes commit on the first attempt.
    *case
        .fixture
        .projections
        .fail_link_many_item_domain
        .lock()
        .unwrap() = Some((0, DomainError::validation(ValidationReason::BudgetExceeded)));
    let first = case
        .local
        .registry
        .call_tool_with_egress_for_test(ctx(), "link_many", args.clone())
        .await
        .unwrap();
    let results = &first.structured_content["results"];
    assert_eq!(results[0]["ok"], false);
    for (index, tag) in [(1usize, 216), (2, 217)] {
        assert_eq!(results[index]["ok"], true);
        let note = NoteId::from_bytes([tag; 16]);
        call(
            case.fixture,
            &case.fixture.human,
            tag,
            "delete_note",
            json!({"ref":note}),
        )
        .await
        .unwrap();
        let snapshot = case
            .fixture
            .canonical
            .get_note_metadata(
                case.scope.clone(),
                GetNote {
                    note,
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .unwrap();
        assert!(snapshot.parent.is_none());
        assert_eq!(snapshot.metadata.current_project().as_ref(), Some(root));
    }
    let hidden = case.registry_with_fault(
        &case.local,
        SettlementFault::HiddenFolderOrigin(root.clone()),
    );
    let (error, _) = *hidden
        .call_tool_with_egress_for_test(ctx(), "link_many", args.clone())
        .await
        .err()
        .expect("the first write committed before the replayed receipt was hidden");
    let PortError::Unavailable(failure) = error else {
        panic!("unexpected mixed batch error: {error:?}");
    };
    assert_eq!(failure.effect(), CommitEffect::Unknown);
    assert_eq!(failure.retry(), RetryAdvice::RetrySameCommand);

    let (error, _) = *hidden
        .call_tool_with_egress_for_test(ctx(), "link_many", args.clone())
        .await
        .err()
        .expect("a pure replay preserves the hidden container error");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));

    // Every item is now a replay. A swapped source is still a broken receipt.
    case.fixture
        .projections
        .swap_next_note_metadata_batch_for_test
        .store(true, Ordering::SeqCst);
    let (error, _) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(ctx(), "link_many", args.clone())
        .await
        .err()
        .expect("swapped source metadata");
    assert!(matches!(error, PortError::Unavailable(failure)
        if failure.effect() == CommitEffect::Unknown && failure.retry() == RetryAdvice::RetrySameCommand));

    let folders = Arc::new(AtomicUsize::new(0));
    let counted = case.registry_with_fault(
        &case.local,
        SettlementFault::CountSkillContainers {
            container: root.clone(),
            abilities: Arc::new(AtomicUsize::new(0)),
            folders: folders.clone(),
        },
    );
    let replay = counted
        .call_tool_with_egress_for_test(ctx(), "link_many", args)
        .await
        .unwrap();
    let results = replay.structured_content["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|item| item["ok"] == true));
    assert!(results[0].get("noteId").is_some());
    assert!(results[1..].iter().all(|item| item.get("noteId").is_none()));
    assert!(has_folder(&replay.egress, root, root));
    assert_eq!(folders.load(Ordering::SeqCst), 1);
}

async fn link_settlement(case: &Case<'_>, project: &FolderRef, root: &FolderRef) {
    let store = &case.fixture.canonical;
    let faults = &case.fixture.projections;
    let registry = &case.local.registry;
    let dir = case.folder("work/history").await;
    let src = NoteId::from_bytes([50; 16]);
    let target = NoteId::from_bytes([51; 16]);
    case.note(&dir, src.clone(), "source", DocClass::UserDoc)
        .await;
    case.note(&dir, target.clone(), "old-title", DocClass::UserDoc)
        .await;
    let link = json!({"from":src,"relation":"references","to":target});
    let many = json!({"links":[{"from":src,"relation":"mentions","to":target}]});
    let budget_error = || DomainError::validation(ValidationReason::BudgetExceeded);
    let transient = DomainError::validation(ValidationReason::NotReady);
    *faults.fail_link_many_item_domain.lock().unwrap() = Some((0, transient.clone()));
    let (error, egress) = *registry
        .call_tool_with_egress_for_test(case.ctx(58, None), "link_many", many.clone())
        .await
        .err()
        .expect("transient item must abort the batch");
    assert_eq!(error, PortError::Domain(transient));
    assert!(egress.is_empty());
    for historical in [false, true] {
        if historical {
            registry
                .call_tool_with_egress_for_test(case.ctx(52, None), "link", link.clone())
                .await
                .unwrap();
            let batch = registry
                .call_tool_with_egress_for_test(case.ctx(53, None), "link_many", many.clone())
                .await
                .unwrap();
            assert_eq!(batch.structured_content["results"][0]["ok"], true);
            let meta = store
                .get_note_metadata(
                    case.scope.clone(),
                    GetNote {
                        note: target.clone(),
                        revision: None,
                        causal: CausalBasis::Await(Default::default()),
                    },
                )
                .await
                .unwrap();
            call(
                case.fixture,
                &case.fixture.human,
                54,
                "edit_note",
                json!({"ref":target,"operation":"replace",
                "content":"# New title\n\nChanged.\n","versionToken":meta.metadata.revision()}),
            )
            .await
            .unwrap();
            case.relocate(&dir, root).await;
        }
        let offset = if historical { 0 } else { 4 };
        *faults.fail_next_link_domain.lock().unwrap() = Some(budget_error());
        let (err, single) = *registry
            .call_tool_with_egress_for_test(case.ctx(52 + offset, None), "link", link.clone())
            .await
            .err()
            .expect("commit failure");
        assert_eq!(err, PortError::Domain(budget_error()));
        assert!(faults.fail_next_link_domain.lock().unwrap().is_none());
        *faults.fail_link_many_item_domain.lock().unwrap() = Some((0, budget_error()));
        let batch = registry
            .call_tool_with_egress_for_test(case.ctx(53 + offset, None), "link_many", many.clone())
            .await
            .unwrap();
        assert_eq!(
            batch.structured_content["results"][0]["error"],
            budget_error().code()
        );
        assert!(faults.fail_link_many_item_domain.lock().unwrap().is_none());
        for egress in [single, batch.egress] {
            assert!(egress.notes.iter().any(|w| w.reference.note_id == target));
            assert_eq!(
                egress.space_metadata.contains(&project.space_id),
                historical,
                "{egress:?}"
            );
        }
    }
}

async fn primary_project_reads(
    case: &Case<'_>,
    work: &FolderRef,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
) {
    let registry = &case.local.registry;
    let handle = format!("{}/work", case.slug);
    for tag in [46, 47] {
        call(
            case.fixture,
            &case.fixture.human,
            tag,
            "create_ability",
            json!({
                "kind":"skill","scope":{"kind":"project","project":handle},
                "name":format!("page-guide-{tag}"),"instructions":"Review the page."
            }),
        )
        .await
        .unwrap();
    }
    let page = registry
        .call_tool_with_egress_for_test(
            case.ctx(48, None),
            "list_abilities",
            json!({"view":"authoring","scope":"project","project":handle,"limit":1}),
        )
        .await
        .unwrap();
    let cursor = page.structured_content["nextCursor"].as_str().unwrap();
    let handle = format!("{}/peer", case.slug);
    let (error, egress) = *registry.call_tool_with_egress_for_test(
        invocation(&case.local, case.run(48), 49, None), "list_abilities",
        json!({"view":"authoring","scope":"project","project":handle,"limit":1,"cursor":cursor}),
    ).await.err().expect("different project in the same Space");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(
            ValidationReason::CursorScopeMismatch
        ))
    );
    assert!(has_folder(&egress, peer, peer));
    verify_narrowing(case, 49, work, egress, false).await;

    for (tag, tool, field, args) in [
        (
            55,
            "list_abilities",
            "items",
            json!({"view":"authoring","scope":"project","project":handle}),
        ),
        (
            56,
            "search",
            "results",
            json!({"project":handle,"query":"unmatched-search-term"}),
        ),
    ] {
        let result = registry
            .call_tool_with_egress_for_test(case.ctx(tag, None), tool, args)
            .await
            .unwrap();
        assert_eq!(result.structured_content[field], json!([]));
        assert!(has_folder(&result.egress, peer, peer), "{tool}");
        verify_narrowing(case, tag, work, result.egress, false).await;
    }

    let empty = registry
        .call_tool_with_egress_for_test(
            case.ctx(17, None),
            "list_notes",
            json!({"project":handle,"path":"missing-subfolder"}),
        )
        .await
        .unwrap();
    assert_eq!(empty.structured_content, json!({"items":[],"folders":[]}));
    assert!(has_folder(&empty.egress, peer, peer));
    verify_narrowing(case, 17, work, empty.egress, false).await;

    let failed = registry
        .call_tool_with_egress_for_test(
            case.ctx(18, None),
            "create_notes",
            json!({"project":handle,"notes":[{"body":""}]}),
        )
        .await
        .unwrap();
    assert_eq!(failed.structured_content["results"][0]["ok"], false);
    assert!(has_folder(&failed.egress, peer, peer));
    verify_narrowing(case, 18, work, failed.egress, false).await;

    let missing = NoteId::from_bytes([19; 16]);
    let (error, egress) = *case
        .blind
        .registry
        .call_personal_tool_with_egress_for_test(
            case.proposal(19, None),
            binding.clone(),
            "create_notes",
            json!({"project":handle,"notes":[{
                "title":"A","body":"Text","links":[{"relation":"references","to":missing}]
            }]}),
        )
        .await
        .err()
        .expect("no valid drafts remain in the proposal");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::InvalidQuery))
    );
    assert!(has_folder(&egress, peer, peer));
    verify_narrowing(case, 19, work, egress, false).await;
}

async fn catalog_failures(case: &Case<'_>, binding: &PersonalToolInvocation) {
    let registry = |local: &LoopbackProvider, fault| case.registry_with_fault(local, fault);
    let (error, egress) = *registry(
        &case.local,
        SettlementFault::SpaceBudget(case.scope.scope().space_id.clone()),
    )
    .call_tool_with_egress_for_test(case.ctx(62, None), "whoami", json!({}))
    .await
    .err()
    .expect("primary disclosure limit");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(egress.space_metadata.contains(&case.scope.scope().space_id));

    let primary = &case.scope.scope().space_id;
    let (error, egress) = *registry(&case.local, SettlementFault::SpaceBudget(primary.clone()))
        .call_tool_with_egress_for_test(case.ctx(63, None), "get_my_projects", json!({}))
        .await
        .err()
        .expect("primary project disclosure limit");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(egress.space_projects.contains(primary));

    let (error, egress) = *registry(&case.local, SettlementFault::OversizedProjects)
        .call_tool_with_egress_for_test(case.ctx(60, None), "get_my_projects", json!({}))
        .await
        .err()
        .expect("aggregate project limit");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(egress.space_projects.contains(&case.scope.scope().space_id));

    let work = case.folder("work").await;
    let keeper = case
        .scope
        .auth()
        .for_keeper(
            AgentRunId::from_bytes([68; 16]),
            primary.clone(),
            None,
            BTreeSet::new(),
        )
        .unwrap();
    let keeper = invocation(&case.local, keeper, 68, None);
    let pinned = case.ctx(67, Some(&work));
    for (ctx, fault, projects, skills) in [
        (
            case.ctx(65, None),
            SettlementFault::ProjectsBudget,
            true,
            false,
        ),
        (
            case.ctx(66, None),
            SettlementFault::SkillsBudget,
            false,
            true,
        ),
        (pinned, SettlementFault::SkillsBudget, false, false),
        (keeper, SettlementFault::SkillsBudget, false, false),
    ] {
        let (error, egress) = *registry(&case.local, fault)
            .call_tool_with_egress_for_test(
                ctx,
                "list_abilities",
                json!({"view":"authoring","scope":"project"}),
            )
            .await
            .err()
            .expect("ability catalog limit");
        assert_eq!(
            error,
            PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
        );
        assert_eq!(egress.space_projects.contains(primary), projects);
        assert_eq!(egress.skill_spaces.contains(primary), skills);
        assert!(egress.space_metadata.is_empty());
    }

    // A direct draft must stop at its first explicit link target.
    let reads = Arc::new(AtomicUsize::new(0));
    let links = json!([{"relation":"references","to":NoteId::from_bytes([50;16])}]);
    let (error, egress) = *registry(&case.local, SettlementFault::NoteNotReady(reads.clone()))
        .call_tool_with_egress_for_test(
            case.ctx(64, None),
            "create_notes",
            json!({
                "project": format!("{}/work",case.slug),
                "notes":[{"title":"First","body":"One","links":links},
                         {"title":"Second","body":"Two","links":links}]
            }),
        )
        .await
        .err()
        .expect("transient target failure must stop the batch");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::NotReady))
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert!(egress.is_empty());

    // The first lookup of every valid proposal draft checks its generated note ID.
    let reads = Arc::new(AtomicUsize::new(0));
    let (error, egress) = *registry(&case.blind, SettlementFault::NoteNotReady(reads.clone()))
        .call_personal_tool_with_egress_for_test(
            case.proposal(61, None),
            binding.clone(),
            "create_notes",
            json!({
                "project": format!("{}/work",case.slug),
                "notes":[{"title":"First","body":"One"},{"title":"Second","body":"Two"}]
            }),
        )
        .await
        .err()
        .expect("first draft must stop the batch");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::NotReady))
    );
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    assert!(egress.is_empty());
}

async fn full_memory(case: &Case<'_>, project: &FolderRef, other: &FolderRef) {
    use notarium_core::value::YamlValue;

    let fixture = case.fixture;
    let store = &fixture.canonical;
    let args = json!({
        "project":format!("{}/work", case.slug), "category":"full", "observation":"One"
    });
    let slot = call(
        fixture,
        &fixture.human,
        78,
        "remember_about_project",
        args.clone(),
    )
    .await
    .unwrap();
    let note = NoteId::parse(slot.structured_content["noteId"].as_str().unwrap()).unwrap();
    let current = store
        .get_note(
            case.scope.clone(),
            GetNote {
                note: note.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    // The mapping, class, title and sequence field use seven of 8192 nodes.
    let plan = notarium_syntax::frontmatter::set_field(
        current.document.explicit_read(case.scope.auth()).unwrap(),
        DocClass::AgentMemory,
        "items",
        YamlValue::Sequence(vec![YamlValue::Null; 8192 - 7]),
    )
    .unwrap();
    let mut edit = mutation(&case.scope, EditNote { note, plan });
    edit.preconditions.revision = Some(current.document.revision().clone());
    store.edit_note(case.scope.clone(), edit).await.unwrap();

    let mut update = args;
    update["summary"] = json!("One more field");
    let (error, egress) = *case
        .blind
        .registry
        .call_tool_with_egress_for_test(
            invocation(&case.blind, case.run(79), 79, None),
            "remember_about_project",
            update,
        )
        .await
        .err()
        .expect("summary exceeds the slot's field budget");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(egress.notes.is_empty() && has_folder(&egress, project, project));
    verify_narrowing(case, 80, other, egress, false).await;
}

async fn revoked_memory_class(case: &Case<'_>, listener: &TcpListener, work: &FolderRef) {
    let reads = &case.fixture.projections;
    for (tag, key, tool) in [
        (226, 235, "remember_about_user"),
        (231, 255, "remember_about_project"),
    ] {
        let local = document_memory_provider(case, listener, tag).await;
        let mut args = json!({"category":"revoked","observation":"One"});
        if tool == "remember_about_project" {
            args["project"] = json!(format!("{}/work", case.slug));
        }
        let (entered, resume) = reads.pause_after_memory_append();
        let pending = local.registry.call_tool_with_egress_for_test(
            consent_request(&local, case.run(key), key, None),
            tool,
            args,
        );
        let (result, ()) = tokio::join!(pending, async {
            tokio::time::timeout(budget().remaining, entered)
                .await
                .unwrap()
                .unwrap();
            revoke_class(case, &local, tag + 3, DocClass::AgentMemory).await;
            reads.note_metadata_calls.store(0, Ordering::SeqCst);
            resume.send(()).unwrap();
        });
        assert_eq!(
            reads.note_metadata_calls.load(Ordering::SeqCst),
            0,
            "{tool}"
        );
        let result = result.unwrap();
        assert_eq!(result.structured_content["outcome"], "recorded");
        assert!(result.structured_content.get("noteId").is_none());
        assert!(result.egress.notes.is_empty());
    }

    // Conditional memory write (`versionToken`) must NOT degrade to blind "recorded"
    // when `AgentMemory` consent is revoked after write-lease release.
    let cond_local = document_memory_provider(case, listener, 180).await;
    let seed = cond_local
        .registry
        .call_tool_with_egress_for_test(
            consent_request(&cond_local, case.run(180), 180, None),
            "remember_about_project",
            json!({
                "project": format!("{}/work", case.slug),
                "category": "cond-revoked",
                "observation": "Seed",
            }),
        )
        .await
        .unwrap();
    let rev1 = seed.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let cond_replay_req = || {
        cond_local.registry.call_tool_with_egress_for_test(
            consent_request(&cond_local, case.run(181), 181, None),
            "remember_about_project",
            json!({
                "project": format!("{}/work", case.slug),
                "category": "cond-revoked",
                "observation": "ReplayBase",
                "versionToken": rev1,
            }),
        )
    };
    let rev2 = cond_replay_req().await.unwrap().structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut fresh_pending = Box::pin(cond_local.registry.call_tool_with_egress_for_test(
        consent_request(&cond_local, case.run(182), 182, None),
        "remember_about_project",
        json!({
            "project": format!("{}/work", case.slug),
            "category": "cond-revoked",
            "observation": "FreshCond",
            "versionToken": rev2,
        }),
    ));
    let (entered_fresh, resume_fresh) = reads.pause_after_memory_append();
    tokio::select! {
        res = &mut fresh_pending => panic!("fresh conditional memory did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, entered_fresh) => {
            ready.unwrap().unwrap();
        }
    }
    let mut replay_pending = Box::pin(cond_replay_req());
    let (entered_replay, resume_replay) = reads.pause_after_memory_append();
    tokio::select! {
        res = &mut replay_pending => panic!("replay conditional memory did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, entered_replay) => {
            ready.unwrap().unwrap();
        }
    }
    revoke_class(case, &cond_local, 186, DocClass::AgentMemory).await;
    reads.note_metadata_calls.store(0, Ordering::SeqCst);
    resume_fresh.send(()).unwrap();
    let (fresh_err, fresh_egress) = *fresh_pending
        .await
        .err()
        .expect("conditional memory fresh write must fail closed after AgentMemory revocation");
    assert_unknown_commit(fresh_err);
    assert!(fresh_egress.is_empty());
    resume_replay.send(()).unwrap();
    let (replay_err, replay_egress) = *replay_pending
        .await
        .err()
        .expect("conditional memory pure replay must collapse to ResourceNotFound");
    assert_eq!(replay_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(replay_egress.is_empty());
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);

    // Narrowing `remember_about_user` from Space-wide to `Project(work)` while keeping
    // `AgentMemory` must fail closed before reading metadata.
    let narrow_local = document_memory_provider(case, listener, 40).await;
    let attachment = personal_attachment(case, &narrow_local).await;
    let (entered, resume) = reads.pause_after_memory_append();
    let pending = narrow_local.registry.call_tool_with_egress_for_test(
        consent_request(&narrow_local, case.run(40), 40, None),
        "remember_about_user",
        json!({"category":"narrow-user","observation":"One"}),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        narrow_local
            .provider
            .revoke_attachment(
                case.fixture.human.clone(),
                AccountMutation {
                    identity: identity(case.fixture, &case.fixture.human, 46).await,
                    input: RevokeProviderAttachment {
                        id: attachment.id,
                        expected: attachment.revision,
                    },
                },
            )
            .await
            .unwrap();
        approve_disclosure(
            case.fixture,
            &case.fixture.human,
            &narrow_local,
            47,
            ProviderAttachmentTarget::Project(work.clone()),
            [DocClass::UserDoc, DocClass::AgentMemory].into(),
        )
        .await;
        reads.note_metadata_calls.store(0, Ordering::SeqCst);
        resume.send(()).unwrap();
    });
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    let (error, egress) = *result
        .err()
        .expect("remember_about_user narrowed to Project must fail closed");
    assert_unknown_commit(error);
    assert!(egress.is_empty());
}

async fn blind_memory(case: &Case<'_>, root: &FolderRef, project: &FolderRef, other: &FolderRef) {
    let registry = &case.blind.registry;
    for tag in [70, 72] {
        let auth = case.run(tag);
        let user = registry
            .call_tool_with_egress_for_test(
                invocation(&case.blind, auth.clone(), tag, None),
                "remember_about_user",
                json!({"category":"blind-user","observation":"One"}),
            )
            .await
            .unwrap();
        let scoped = registry
            .call_tool_with_egress_for_test(
                invocation(&case.blind, auth.clone(), tag + 1, None),
                "remember_about_project",
                json!({
                    "project": format!("{}/work", case.slug),
                    "category": "blind-project",
                    "observation": "Two",
                }),
            )
            .await
            .unwrap();
        for response in [&user, &scoped] {
            assert_eq!(response.structured_content["outcome"], "recorded");
            assert!(response.structured_content.get("noteId").is_none());
            assert!(response.egress.notes.is_empty());
        }
        assert!(user.egress.space_metadata.contains(&root.space_id));
        assert!(has_folder(&scoped.egress, project, project));
        assert!(scoped.egress.space_metadata.is_empty());
        if tag == 70 {
            verify_narrowing(case, 75, root, user.egress, false).await;
            verify_narrowing(case, 76, other, scoped.egress.clone(), false).await;
            verify_narrowing(case, 77, project, scoped.egress, true).await;
        }
    }

    // Revoke the container grant between canonical append and receipt admission.
    let (entered, release) = case.fixture.projections.pause_after_memory_append();
    let pending = registry.call_tool_with_egress_for_test(
        invocation(&case.blind, case.run(74), 74, None),
        "remember_about_user",
        json!({"category":"blind-revoked","observation":"Three"}),
    );
    let revoke = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), entered)
            .await
            .unwrap()
            .unwrap();
        revoke_personal(case, &case.blind, 230).await;
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(pending, revoke);
    let (error, _) = *result
        .err()
        .expect("receipt without an admissible container");
    assert!(matches!(error, PortError::Unavailable(_)), "{error:?}");
}

async fn cover_cursors(case: &Case<'_>) {
    let fixture = case.fixture;
    let folder = case.folder("directory").await;
    case.mark(&folder, "directory").await;
    case.folder("directory/first").await;
    case.folder("directory/second").await;
    let handle = format!("{}/directory", case.slug);
    let cover = call(
        fixture,
        &fixture.human,
        182,
        "create_note",
        json!({"project":handle,"body":"# A\n","folderPage":true}),
    )
    .await
    .unwrap()
    .structured_content;
    let id = NoteId::parse(cover["noteId"].as_str().unwrap()).unwrap();
    fixture.projections.install(engine::ProjectionFixture {
        view_owner: notarium_core::model::NoteRef {
            space_id: folder.space_id.clone(),
            note_id: id.clone(),
        },
        notes: vec![id.clone()],
    });
    let mut args = json!({"project":handle, "limit":1});
    let first = call(fixture, &fixture.human, 183, "list_notes", args.clone())
        .await
        .unwrap()
        .structured_content;
    assert_eq!(first["total"], 0);
    assert_eq!(first["items"], json!([]));
    assert_eq!(first["folders"].as_array().unwrap().len(), 1);
    assert_eq!(first["folderPage"]["title"], "A");
    args["cursor"] = json!(first["nextCursor"].as_str().unwrap());
    let regular = NoteId::from_bytes([184; 16]);
    case.note(&folder, regular.clone(), "regular", DocClass::UserDoc)
        .await;
    fixture.projections.include_notes([regular]);
    call(
        fixture,
        &fixture.human,
        185,
        "edit_note",
        json!({"ref":id,"fields":{"title":"B"},"versionToken":cover["versionToken"]}),
    )
    .await
    .unwrap();
    let error = call(fixture, &fixture.human, 186, "list_notes", args)
        .await
        .err()
        .expect("folder-only continuation must keep the original cover");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );
    let current = call(
        fixture,
        &fixture.human,
        187,
        "list_notes",
        json!({"project":handle,"limit":1}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(current["total"], 1);
    assert_eq!(current["folderPage"]["title"], "B");

    let second = NoteId::from_bytes([218; 16]);
    case.note(&folder, second.clone(), "second-regular", DocClass::UserDoc)
        .await;
    fixture.projections.include_notes([second]);
    let first = call(
        fixture,
        &fixture.human,
        218,
        "list_notes",
        json!({"project":handle,"limit":1}),
    )
    .await
    .unwrap()
    .structured_content;
    assert_eq!(first["total"], 2);
    assert_eq!(first["items"].as_array().unwrap().len(), 1);
    // Change the cover after the note cursor has passed its sequence check.
    let (entered, resume) = fixture.projections.pause_note_metadata();
    let pending = call(
        fixture,
        &fixture.human,
        219,
        "list_notes",
        json!({"project":handle,"limit":1,"cursor":first["nextCursor"]}),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        call(
            fixture,
            &fixture.human,
            221,
            "edit_note",
            json!({
                "ref":id,"fields":{"title":"C"},
                "versionToken":first["folderPage"]["versionToken"]
            }),
        )
        .await
        .unwrap();
        resume.send(()).unwrap();
    });
    assert_eq!(
        result.err().expect("the cover changed during continuation"),
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );
}

async fn trashed_skill_link(case: &Case<'_>, work: &FolderRef) {
    let owner = &case.fixture.human;
    let handle = format!("{}/skill-links", case.slug);
    let mut skills = Vec::new();
    for tag in 162..=167 {
        let skill = call(
            case.fixture,
            owner,
            tag,
            "create_ability",
            json!({
                "kind":"skill","scope":{"kind":"project","project":handle},
                "name":format!("link-guide-{tag}"),"instructions":"Check the linked note."
            }),
        )
        .await
        .unwrap()
        .structured_content;
        skills.push(skill);
    }
    // Leave one active skill in the project to witness all five trashed links.
    let targets = &skills[..5];
    let skill = case
        .fixture
        .canonical
        .get_note_metadata(
            case.scope.clone(),
            GetNote {
                note: NoteId::parse(targets[0]["noteId"].as_str().unwrap()).unwrap(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let container = FolderRef {
        space_id: work.space_id.clone(),
        folder_id: skill.parent.unwrap(),
    };
    let links: Vec<_> = targets
        .iter()
        .map(|skill| json!({"relation":"references","to":skill["noteId"]}))
        .collect();
    let args = json!({"project":handle,"title":"Skill link","body":"Text","links":links});
    let create = || {
        case.local.registry.call_tool_with_egress_for_test(
            case.ctx(148, None),
            "create_note",
            args.clone(),
        )
    };
    create().await.unwrap();
    let mut batch = Vec::new();
    for (tag, skill) in (192..).zip(targets) {
        let source = NoteId::from_bytes([tag; 16]);
        case.note(
            work,
            source.clone(),
            &format!("skill-source-{tag}"),
            DocClass::UserDoc,
        )
        .await;
        batch.push(json!({"from":source,"relation":"references","to":skill["noteId"]}));
    }
    let batch = json!({"links":batch});
    let initial = case
        .local
        .registry
        .call_tool_with_egress_for_test(case.ctx(197, Some(work)), "link_many", batch.clone())
        .await
        .unwrap();
    assert!(
        initial.structured_content["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["ok"] == true)
    );
    for (tag, skill) in (168..).zip(targets) {
        call(
            case.fixture,
            owner,
            tag,
            "delete_ability",
            json!({"ref":skill["ref"]}),
        )
        .await
        .unwrap();
    }
    let replay = create().await.unwrap();
    assert!(replay.egress.skill_spaces.contains(&work.space_id));
    let reads = Arc::new(AtomicUsize::new(0));
    let folders = Arc::new(AtomicUsize::new(0));
    let registry = case.registry_with_fault(
        &case.local,
        SettlementFault::CountSkillContainers {
            container,
            abilities: reads.clone(),
            folders: folders.clone(),
        },
    );
    for expected in 1..=2 {
        let pinned = registry
            .call_tool_with_egress_for_test(case.ctx(148, Some(work)), "create_note", args.clone())
            .await
            .unwrap();
        assert_eq!(pinned.structured_content, replay.structured_content);
        assert!(pinned.egress.skill_spaces.is_empty());
        assert!(pinned.egress.notes.iter().any(|w| {
            w.class == DocClass::Skill
                && w.project.as_ref() == Some(&work.folder_id)
                && !targets
                    .iter()
                    .any(|target| target["noteId"] == w.reference.note_id.as_str())
        }));
        assert!(
            pinned
                .egress
                .folders
                .iter()
                .any(|w| w.matches_project(work))
        );
        assert_eq!(reads.load(Ordering::SeqCst), expected);
        assert_eq!(folders.load(Ordering::SeqCst), expected);
    }

    for active in [true, false] {
        if !active {
            call(
                case.fixture,
                owner,
                198,
                "delete_ability",
                json!({"ref":skills[5]["ref"]}),
            )
            .await
            .unwrap();
        }
        reads.store(0, Ordering::SeqCst);
        folders.store(0, Ordering::SeqCst);
        let replay = registry
            .call_tool_with_egress_for_test(case.ctx(197, Some(work)), "link_many", batch.clone())
            .await
            .unwrap();
        let results = replay.structured_content["results"].as_array().unwrap();
        assert_eq!(results.len(), targets.len());
        for item in results {
            assert_eq!(item["ok"], active);
            if !active {
                assert_eq!(item["error"], DomainError::ResourceNotFound.code());
            }
        }
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(folders.load(Ordering::SeqCst), usize::from(active));
    }

    revoke_class(case, &case.local, 150, DocClass::Skill).await;
    let (error, egress) = *create().await.err().expect("Skill consent was revoked");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    assert!(egress.skill_spaces.is_empty());
}

async fn personal_attachment(
    case: &Case<'_>,
    provider: &LoopbackProvider,
) -> ProviderAttachmentInfo {
    let owner = &case.fixture.human;
    provider
        .provider
        .list_attachments(
            owner.clone(),
            provider.resource.id.clone(),
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|a| {
            matches!(&a.target, ProviderAttachmentTarget::Personal { space, .. }
                if space == &case.scope.scope().space_id)
        })
        .unwrap()
}

async fn revoke_class(case: &Case<'_>, provider: &LoopbackProvider, tag: u8, class: DocClass) {
    let owner = &case.fixture.human;
    let mut attachment = personal_attachment(case, provider).await;
    assert!(attachment.disclosure.classes.remove(&class));
    provider
        .provider
        .request_attachment(
            owner.clone(),
            AccountMutation {
                identity: identity(case.fixture, owner, tag).await,
                input: RequestProviderAttachment {
                    id: attachment.id,
                    expected: Some(attachment.revision),
                    resource: attachment.resource,
                    resource_consent_epoch: attachment.resource_consent_epoch,
                    credential_consent_epoch: attachment.credential_consent_epoch,
                    target: attachment.target,
                    consent: ProviderDisclosureConsent::attest_checked(attachment.disclosure),
                    expires_at_ms: attachment.expires_at_ms,
                },
            },
        )
        .await
        .unwrap();
}

async fn document_memory_provider(
    case: &Case<'_>,
    listener: &TcpListener,
    tag: u8,
) -> LoopbackProvider {
    let fixture = case.fixture;
    let local = loopback_provider(fixture, &fixture.human, listener, tag, true).await;
    approve_disclosure(
        fixture,
        &fixture.human,
        &local,
        tag + 2,
        ProviderAttachmentTarget::Personal {
            owner: case.scope.auth().principal().clone(),
            space: case.scope.scope().space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::AgentMemory].into(),
    )
    .await;
    local
}

async fn revoked_batch_class(case: &Case<'_>, listener: &TcpListener, work: &FolderRef) {
    let local = document_memory_provider(case, listener, 116).await;
    let source = NoteId::from_bytes([173; 16]);
    case.note(work, source.clone(), "revoked-link", DocClass::UserDoc)
        .await;
    let link = || {
        local.registry.call_tool_with_egress_for_test(
            consent_request(&local, case.run(173), 173, None),
            "link_many",
            json!({"links":[{"from":source,"relation":"references","toTitle":"Later"}]}),
        )
    };
    let reads = &case.fixture.projections;
    let (entered, resume) = reads.pause_after_note_write();
    let (result, ()) = tokio::join!(link(), async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        revoke_class(case, &local, 110, DocClass::UserDoc).await;
        reads.note_metadata_calls.store(0, Ordering::SeqCst);
        reads.note_metadata_batch_calls.store(0, Ordering::SeqCst);
        resume.send(()).unwrap();
    });
    let (error, egress) = *result
        .err()
        .expect("the committed source is no longer visible");
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    assert_eq!(reads.note_metadata_batch_calls.load(Ordering::SeqCst), 0);
    assert_unknown_commit(error);
    assert!(egress.is_empty());
    let replayed = link()
        .await
        .expect("batch hides revoked item as per-item not found");
    assert_eq!(
        replayed.structured_content["results"],
        json!([{"index": 0, "ok": false, "error": "resource_not_found"}])
    );
    assert!(replayed.egress.is_empty());

    // Pure replay with a stable target `to` that loses UserDoc consent after the write lease drops
    // must fail closed AND roll back the pre-write target egress witness.
    let replay_local = document_memory_provider(case, listener, 130).await;
    let replay_source = NoteId::from_bytes([149; 16]);
    let replay_target = NoteId::from_bytes([166; 16]);
    case.note(
        work,
        replay_source.clone(),
        "revoked-link-replay",
        DocClass::UserDoc,
    )
    .await;
    case.note(
        work,
        replay_target.clone(),
        "revoked-link-replay-target",
        DocClass::UserDoc,
    )
    .await;
    let replay_link = || {
        replay_local.registry.call_tool_with_egress_for_test(
            consent_request(&replay_local, case.run(149), 149, None),
            "link_many",
            json!({"links":[{"from":replay_source,"relation":"references","to":replay_target}]}),
        )
    };
    assert_eq!(
        replay_link().await.unwrap().structured_content["results"][0]["ok"],
        true
    );
    let (entered, resume) = reads.pause_after_note_write();
    let (result, ()) = tokio::join!(replay_link(), async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        revoke_class(case, &replay_local, 136, DocClass::UserDoc).await;
        resume.send(()).unwrap();
    });
    let (error, egress) = *result
        .err()
        .expect("replayed batch loses document consent before rendering");
    assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
    assert!(egress.is_empty());

    // Rejected stable-target link_many + rejected create_note (SpaceReadOnly / PathConflict)
    // when UserDoc is revoked (leaving AgentMemory) after write-lease release.
    let fail_local = document_memory_provider(case, listener, 172).await;
    let lock_dir = case.folder("work/revoked-class-lock").await;
    let locked_src = NoteId::from_bytes([167; 16]);
    let locked_dst = NoteId::from_bytes([168; 16]);
    let conflict_note = NoteId::from_bytes([169; 16]);
    case.note(
        &lock_dir,
        locked_src.clone(),
        "locked-src",
        DocClass::UserDoc,
    )
    .await;
    case.note(work, locked_dst.clone(), "locked-dst", DocClass::UserDoc)
        .await;
    case.note(
        work,
        conflict_note.clone(),
        "existing-slug",
        DocClass::UserDoc,
    )
    .await;

    let mut failed_link_pending = Box::pin(fail_local.registry.call_tool_with_egress_for_test(
        consent_request(&fail_local, case.run(172), 172, None),
        "link_many",
        json!({"links":[{"from":locked_src,"relation":"references","to":locked_dst}]}),
    ));
    let (before_ro, proceed_ro) = reads.pause_before_note_write();
    let (after_link, resume_link) = reads.pause_after_note_write();
    tokio::select! {
        res = &mut failed_link_pending => panic!("link_many finished before pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, async {
            before_ro.await.unwrap();
            case.set_lock(&lock_dir, true).await;
            proceed_ro.send(()).unwrap();
            after_link.await.unwrap();
        }) => ready.unwrap(),
    }
    case.set_lock(&lock_dir, false).await;

    let mut create_ro_pending = Box::pin(fail_local.registry.call_tool_with_egress_for_test(
        consent_request(&fail_local, case.run(173), 173, None),
        "create_note",
        json!({
            "project": format!("{}/work", case.slug),
            "path": "revoked-class-lock",
            "title": "Blocked Draft",
            "body": "Body"
        }),
    ));
    let (before_create_ro, proceed_create_ro) = reads.pause_before_note_write();
    let (after_create_ro, resume_create_ro) = reads.pause_after_note_write();
    tokio::select! {
        res = &mut create_ro_pending => panic!("create_note RO finished before pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, async {
            before_create_ro.await.unwrap();
            case.set_lock(&lock_dir, true).await;
            proceed_create_ro.send(()).unwrap();
            after_create_ro.await.unwrap();
        }) => ready.unwrap(),
    }
    case.set_lock(&lock_dir, false).await;

    let mut create_conflict_pending = Box::pin(fail_local.registry.call_tool_with_egress_for_test(
        consent_request(&fail_local, case.run(174), 174, None),
        "create_note",
        json!({
            "project": format!("{}/work", case.slug),
            "fileName": "existing-slug",
            "title": "Conflict Draft",
            "body": "Body"
        }),
    ));
    let (after_create_cf, resume_create_cf) = reads.pause_after_note_write();
    tokio::select! {
        res = &mut create_conflict_pending => panic!("create_note conflict finished before pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, after_create_cf) => {
            ready.unwrap().unwrap();
        }
    }

    revoke_class(case, &fail_local, 178, DocClass::UserDoc).await;
    reads.note_metadata_calls.store(0, Ordering::SeqCst);
    resume_link.send(()).unwrap();
    let failed_link = failed_link_pending.await.unwrap();
    assert_eq!(
        failed_link.structured_content["results"],
        json!([{"index": 0, "ok": false, "error": "resource_not_found"}])
    );
    assert!(
        failed_link.egress.is_empty(),
        "failed stable-target link_many must drop revoked target egress, got {:?}",
        failed_link.egress
    );

    resume_create_ro.send(()).unwrap();
    let (ro_err, ro_egress) = *create_ro_pending.await.err().expect(
        "create_note SpaceReadOnly must collapse to ResourceNotFound after UserDoc revocation",
    );
    assert_eq!(ro_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(ro_egress.is_empty());

    resume_create_cf.send(()).unwrap();
    let (cf_err, cf_egress) = *create_conflict_pending.await.err().expect(
        "create_note PathConflict must collapse to ResourceNotFound after UserDoc revocation",
    );
    assert_eq!(cf_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(cf_egress.is_empty());
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);

    // Batched SpaceReadOnly witnessing in link_many uses 1 metadata batch instead of N single reads.
    let batch_ro_dir = case.folder("work/batch-ro-links").await;
    let mut ro_links = Vec::new();
    for tag in 175u8..=177 {
        let src = NoteId::from_bytes([tag; 16]);
        case.note(
            &batch_ro_dir,
            src.clone(),
            &format!("ro-src-{tag}"),
            DocClass::UserDoc,
        )
        .await;
        ro_links.push(json!({"from": src, "relation": "references", "to": locked_dst}));
    }
    let mut batch_ro_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        case.ctx(179, None),
        "link_many",
        json!({"links": ro_links}),
    ));
    let (before_ro_batch, proceed_ro_batch) = reads.pause_before_note_write();
    let (after_ro_batch, resume_ro_batch) = reads.pause_after_note_write();
    tokio::select! {
        res = &mut batch_ro_pending => panic!("batch RO link_many finished before pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, async {
            before_ro_batch.await.unwrap();
            case.set_lock(&batch_ro_dir, true).await;
            proceed_ro_batch.send(()).unwrap();
            after_ro_batch.await.unwrap();
        }) => ready.unwrap(),
    }
    reads.note_metadata_calls.store(0, Ordering::SeqCst);
    reads.note_metadata_batch_calls.store(0, Ordering::SeqCst);
    resume_ro_batch.send(()).unwrap();
    let res = batch_ro_pending.await.unwrap();
    case.set_lock(&batch_ro_dir, false).await;
    let items = res.structured_content["results"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert!(items.iter().all(|item| item["error"] == "space_read_only"));
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    assert_eq!(reads.note_metadata_batch_calls.load(Ordering::SeqCst), 1);
}

async fn revoked_readonly_witnesses(case: &Case<'_>, listener: &TcpListener) {
    let fixture = case.fixture;
    for (tag, trash) in [(59, false), (247, true)] {
        let local = document_memory_provider(case, listener, tag).await;
        let folder = case.folder(&format!("work/revoke-{tag}")).await;
        let note = NoteId::from_bytes([tag; 16]);
        case.note(&folder, note.clone(), "revoke", DocClass::UserDoc)
            .await;
        let (entered, resume) = fixture.projections.pause_note_delete();
        let pending = local.registry.call_tool_with_egress_for_test(
            invocation(&local, case.run(tag), tag, None),
            "delete_note",
            json!({"ref":note}),
        );
        let (result, ()) = tokio::join!(pending, async {
            tokio::time::timeout(budget().remaining, entered)
                .await
                .unwrap()
                .unwrap();
            case.set_lock(&folder, true).await;
            let (rejected, settle) = fixture.projections.pause_note_metadata();
            resume.send(()).unwrap();
            // The writer has returned SpaceReadOnly and released its lease.
            tokio::time::timeout(budget().remaining, rejected)
                .await
                .unwrap()
                .unwrap();
            case.set_lock(&folder, false).await;
            if trash {
                fixture
                    .canonical
                    .delete_note(
                        case.scope.clone(),
                        mutation(
                            &case.scope,
                            DeleteNote {
                                note: note.clone(),
                                disposition: DeleteDisposition::Trash,
                            },
                        ),
                    )
                    .await
                    .unwrap();
            }
            revoke_class(case, &local, tag + 6, DocClass::UserDoc).await;
            settle.send(()).unwrap();
        });
        let (error, egress) = *result.err().expect("document consent was revoked");
        assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
        assert!(egress.is_empty());
    }
}

async fn revoke_personal(case: &Case<'_>, provider: &LoopbackProvider, tag: u8) {
    let owner = &case.fixture.human;
    let attachment = personal_attachment(case, provider).await;
    provider
        .provider
        .revoke_attachment(
            owner.clone(),
            AccountMutation {
                identity: identity(case.fixture, owner, tag).await,
                input: RevokeProviderAttachment {
                    id: attachment.id,
                    expected: attachment.revision,
                },
            },
        )
        .await
        .unwrap();
}

async fn revoked_receipts(case: &Case<'_>, project: &FolderRef) {
    let folder = case.folder("work/unchanged").await;
    let rename = || {
        case.local.registry.call_tool_with_egress_for_test(
            case.ctx(82, None),
            "rename_folder",
            json!({"project":format!("{}/work",case.slug),"folder":"unchanged","name":"unchanged"}),
        )
    };
    let fresh = rename().await.unwrap();
    assert_eq!(fresh.structured_content["outcome"], "unchanged");
    case.trash(&folder).await;
    let replay = rename().await.unwrap();
    assert_eq!(replay.structured_content, json!({"outcome":"unchanged"}));
    assert!(has_folder(&replay.egress, project, project));
    assert!(replay.egress.space_metadata.is_empty());

    let (entered, release) = case.fixture.projections.pause_rejected_note_edit();
    let pending = case.local.registry.call_tool_with_egress_for_test(
        case.ctx(81, None),
        "create_notes",
        json!({
            "project":format!("{}/work", case.slug),
            "notes":[
                {"title":"Earlier","body":"One"},
                {"title":"Later","body":"Two",
                 "links":[{"relation":"references","toTitle":"Earlier"}]}
            ]
        }),
    );
    let revoke = async {
        tokio::time::timeout(std::time::Duration::from_secs(10), entered)
            .await
            .unwrap()
            .unwrap();
        // Both creates have committed. Revoke after the final link edit fails
        // so only its fallback receipt needs to check live consent.
        revoke_personal(case, &case.local, 240).await;
        release.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(pending, revoke);
    let (error, egress) = *result.err().expect("receipt after revocation");
    assert!(matches!(error, PortError::Unavailable(_)), "{error:?}");
    assert!(egress.is_empty());

    let (error, egress) = *rename().await.err().expect("revoked folder receipt");
    assert_eq!(
        error,
        PortError::Domain(DomainError::validation(
            ValidationReason::ProviderConsentRequired
        ))
    );
    assert!(egress.is_empty());
}

// Only the recorded origin changes the outcome. The chat itself belongs to
// the project retained by the narrower grant in each case.
async fn verify_narrowing(
    case: &Case<'_>,
    tag: u8,
    pin: &FolderRef,
    egress: BranchEgressScope,
    allowed: bool,
) {
    verify_narrowing_with_move(case, tag, pin, egress, allowed, None).await;
}

async fn verify_narrowing_with_move(
    case: &Case<'_>,
    tag: u8,
    pin: &FolderRef,
    egress: BranchEgressScope,
    allowed: bool,
    move_before_pin: Option<(&FolderRef, &FolderRef)>,
) {
    let store = &case.fixture.canonical;
    let thread = case.binding(tag, Some(pin)).await.thread;
    let auth = case.run(tag);
    let primary = case.scope.scope().clone();
    let scope = SpaceContext::new(auth.clone(), primary.clone(), budget()).unwrap();
    let command = mutation(
        &scope,
        AppendChat {
            thread: thread.clone(),
            parent: ThreadEntrySeq::ZERO,
            kind: ChatEntryKind::Model,
            body: ChatInputBody::Text("recorded".into()),
            referenced_notes: Vec::new(),
            tool_calls: Vec::new(),
            compacts_through: None,
            egress_delta: Some(egress),
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
            tainted: false,
        },
    );
    let entry = store.append_chat(scope, command).await.unwrap();
    let request = ProviderEgressRequest {
        origins: vec![notarium_core::classes::ProviderOrigin::Chat {
            space: pin.space_id.clone(),
            thread,
            entry: entry.value.seq,
            digest: ContentDigest::from_bytes(*blake3::hash(b"recorded").as_bytes()),
            project: Some(pin.folder_id.clone()),
        }],
        primary,
        project: Some(pin.clone()),
        extra_spaces: BTreeSet::new(),
        project_folders: BTreeSet::new(),
        approved_abilities: None,
    };
    for (reader, permit) in [
        (auth.clone(), true),
        (auth.restrict_to_project(pin).unwrap(), allowed),
    ] {
        let result = store
            .acquire_egress(
                AccountContext::new(reader, budget()),
                request.clone(),
                Cancellation::default(),
            )
            .await;
        if permit {
            result.unwrap().close().await.unwrap();
            if let Some((folder, parent)) = move_before_pin {
                case.relocate(folder, parent).await;
            }
        } else {
            assert!(matches!(
                result,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ));
        }
    }
}

async fn narrow_after_move(case: &Case<'_>, ctx: &SpaceContext, tree: &ProjectTree, slug: &str) {
    enum Race {
        RevisionConflict,
        SpaceReadOnly,
    }

    let fixture = case.fixture;
    let human = &fixture.human;
    // Both destinations are in the source project. The nested path still probes the Space.
    for (tag, local, project, note, dest, committed) in [
        (
            100,
            &case.local,
            &tree.docs,
            &tree.notes[2],
            "Team/Docs/Received",
            true,
        ),
        (115, &case.blind, &tree.team, &tree.notes[5], "Team", false),
    ] {
        let space = project.space_id.clone();
        let auth = ctx
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([tag; 16]),
                space.clone(),
                ChatAudience::Shared,
                ctx.auth().spaces().clone(),
            )
            .unwrap();
        let wide = local
            .provider
            .list_attachments(
                human.clone(),
                local.resource.id.clone(),
                ControlPageRequest::new(10, None).unwrap(),
            )
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|a| matches!(&a.target, ProviderAttachmentTarget::Space(id) if id == &space))
            .unwrap();
        let rename = |pin: Option<&FolderRef>| {
            local.registry.call_tool_with_egress_for_test(
                consent_request(local, auth.clone(), 1, pin),
                "rename_project",
                json!({"project":format!("{slug}/team-docs"),"slug":"docs"}),
            )
        };
        let mut writes = Vec::new();
        let mut folder_writes = Vec::new();
        let mut batch_mixed_pending = None;
        if project == &tree.docs {
            let renamed = rename(None).await.unwrap();
            assert_eq!(renamed.structured_content["outcome"], "applied");
            // Seed a committed create_note and move_note with Space-wide prefix probes for pure-replay tests.
            let create_replay_args = json!({
                "project": format!("{slug}/docs"),
                "path": "Team/Docs/Sub",
                "fileName": "replay-draft",
                "title": "ReplayDraft",
                "body": "Text",
            });
            let created_replay = local
                .registry
                .call_tool_with_egress_for_test(
                    consent_request(local, auth.clone(), 72, None),
                    "create_note",
                    create_replay_args.clone(),
                )
                .await
                .unwrap();
            let replay_note_id = created_replay.structured_content["noteId"]
                .as_str()
                .unwrap()
                .to_owned();
            let move_replay_args = json!({
                "ref": replay_note_id,
                "toFolder": "Team/Docs/MovedReplay",
            });
            local
                .registry
                .call_tool_with_egress_for_test(
                    consent_request(local, auth.clone(), 73, None),
                    "move_note",
                    move_replay_args.clone(),
                )
                .await
                .unwrap();

            for (key, race) in [(2, Race::RevisionConflict), (3, Race::SpaceReadOnly)] {
                writes.push((
                    key,
                    "move_note",
                    json!({"ref":note,"toFolder":"Team/Docs/Rejected"}),
                    Some(race),
                    false,
                ));
            }
            writes.push((
                4,
                "create_note",
                json!({
                    "project":format!("{slug}/docs"),"path":"Team/Docs/Sub",
                    "title":"Draft","body":"Text"
                }),
                None,
                true,
            ));
            writes.push((72, "create_note", create_replay_args, None, false));
            writes.push((73, "move_note", move_replay_args, None, false));
            // Post-write folder narrowing: pure replay (key 1) and fresh commit (key 71).
            folder_writes.push((
                1,
                "rename_project",
                json!({"project":format!("{slug}/team-docs"),"slug":"docs"}),
                false,
            ));
            folder_writes.push((
                71,
                "rename_project",
                json!({"project":format!("{slug}/docs"),"slug":"docs-live"}),
                true,
            ));
        }
        writes.push((
            tag,
            "move_note",
            json!({"ref":note,"toFolder":dest}),
            None,
            committed,
        ));

        // Each writer releases its lease before the same consent transition.
        let mut paused = Vec::new();
        for (key, tool, args, race, committed) in writes {
            let request = consent_request(local, auth.clone(), key, None);
            let mut pending = Box::pin(
                local
                    .registry
                    .call_tool_with_egress_for_test(request, tool, args),
            );
            let (entered, resume) = fixture.projections.pause_after_note_write();
            let before = race.as_ref().map(|_| fixture.projections.pause_note_move());
            let lock = |locked| {
                fixture.canonical.set_folder_write_lock(
                    ctx.clone(),
                    project.folder_id.clone(),
                    locked,
                )
            };
            let pause = async {
                if let Some((moving, proceed)) = before {
                    moving.await.unwrap();
                    match race {
                        Some(Race::RevisionConflict) => {
                            let change = MoveNote {
                                note: note.clone(),
                                parent: Some(project.folder_id.clone()),
                                slug: "edited".into(),
                            };
                            fixture
                                .canonical
                                .move_note(ctx.clone(), mutation(ctx, change))
                                .await
                                .unwrap();
                        }
                        Some(Race::SpaceReadOnly) => {
                            lock(true).await.unwrap();
                        }
                        None => unreachable!(),
                    }
                    proceed.send(()).unwrap();
                }
                entered.await.unwrap();
            };
            tokio::select! {
                result = &mut pending => panic!("{tool} returned before the writer paused: {:?}", result.err()),
                ready = tokio::time::timeout(budget().remaining, pause) => ready.unwrap(),
            }
            if matches!(race, Some(Race::SpaceReadOnly)) {
                lock(false).await.unwrap();
            }
            paused.push((tool, committed, resume, pending));
        }
        if project == &tree.docs {
            // Item 0 commits cleanly in docs; item 1 probes Space-wide prefix and hits PathConflict.
            let mut batch_pending = Box::pin(local.registry.call_tool_with_egress_for_test(
                consent_request(local, auth.clone(), 74, None),
                "create_notes",
                json!({
                    "project": format!("{slug}/docs"),
                    "notes": [
                        {"title": "BatchSurvives", "body": "Text"},
                        {"path": "Team/Docs/MovedReplay", "fileName": "replay-draft", "title": "ReplayDraft", "body": "Text"}
                    ]
                }),
            ));
            let (entered_0, resume_0) = fixture.projections.pause_after_note_write();
            tokio::select! {
                result = &mut batch_pending => panic!("create_notes item 0 did not pause: {:?}", result.err()),
                ready = tokio::time::timeout(budget().remaining, entered_0) => {
                    ready.unwrap().unwrap();
                }
            }
            let (entered_1, resume_1) = fixture.projections.pause_after_note_write();
            resume_0.send(()).unwrap();
            tokio::select! {
                result = &mut batch_pending => panic!("create_notes item 1 did not pause: {:?}", result.err()),
                ready = tokio::time::timeout(budget().remaining, entered_1) => {
                    ready.unwrap().unwrap();
                }
            }
            batch_mixed_pending = Some((resume_1, batch_pending));
        }
        for (key, tool, args, committed) in folder_writes {
            let request = consent_request(local, auth.clone(), key, None);
            let mut pending = Box::pin(
                local
                    .registry
                    .call_tool_with_egress_for_test(request, tool, args),
            );
            let (entered, resume) = fixture.projections.pause_after_folder_write();
            tokio::select! {
                result = &mut pending => panic!("{tool} returned before folder writer paused: {:?}", result.err()),
                ready = tokio::time::timeout(budget().remaining, entered) => {
                    ready.unwrap().unwrap();
                }
            }
            paused.push((tool, committed, resume, pending));
        }
        local
            .provider
            .revoke_attachment(
                human.clone(),
                AccountMutation {
                    identity: identity(fixture, human, tag + 8).await,
                    input: RevokeProviderAttachment {
                        id: wide.id,
                        expected: wide.revision,
                    },
                },
            )
            .await
            .unwrap();
        approve_disclosure(
            fixture,
            human,
            local,
            tag + 9,
            ProviderAttachmentTarget::Project(project.clone()),
            [DocClass::UserDoc].into(),
        )
        .await;
        let reads = &fixture.projections.note_metadata_calls;
        for (tool, committed, resume, pending) in paused {
            reads.store(0, Ordering::SeqCst);
            resume.send(()).unwrap();
            let (error, egress) = *pending
                .await
                .err()
                .expect("the Space path is no longer authorized");
            assert_eq!(reads.load(Ordering::SeqCst), 0, "{tool}");
            assert!(egress.is_empty(), "{tool} leaked egress: {egress:?}");
            if committed {
                assert_unknown_commit(error);
            } else {
                assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
            }
        }
        if let Some((resume_1, batch_pending)) = batch_mixed_pending {
            resume_1.send(()).unwrap();
            let (error, egress) = *batch_pending.await.err().expect(
                "Space-wide batch with committed item 0 must fail closed after Space revoke",
            );
            assert_unknown_commit(error);
            assert!(
                egress.is_empty(),
                "failed batch after Space revoke must clear egress, got {egress:?}"
            );
        }
        if project == &tree.docs {
            let (error, egress) = *rename(Some(project))
                .await
                .err()
                .expect("project-only replay");
            assert_eq!(error, PortError::Domain(DomainError::ResourceNotFound));
            assert!(egress.is_empty());
        }
    }
}

async fn shared_root_delete(case: &Case<'_>, ctx: &SpaceContext) {
    let fixture = case.fixture;
    let human = AccountContext::new(ctx.auth().clone(), budget());
    let tree = ProjectTree::create(&fixture.canonical, ctx).await;
    let root = &tree.root;
    let space = fixture.canonical.read_space(&root.space_id).await.unwrap();
    for (tag, local) in [(100, &case.local), (115, &case.blind)] {
        for (key, target) in [
            (
                tag,
                ProviderAttachmentTarget::Personal {
                    owner: human.auth().principal().clone(),
                    space: root.space_id.clone(),
                },
            ),
            (
                tag + 4,
                ProviderAttachmentTarget::Space(root.space_id.clone()),
            ),
        ] {
            approve_disclosure(
                fixture,
                &human,
                local,
                key,
                target,
                [DocClass::UserDoc].into(),
            )
            .await;
        }
    }
    let (proposal, _) = Box::pin(super::proposal_note_cases::pending_note_action(
        fixture,
        &case.scope,
        &case.local.resource.id,
        &case.local.model,
        193,
        "create_notes",
        json!({"project":format!("{}/other",space.slug),"notes":[{"title":"Draft","body":"Text"}]}),
    ))
    .await;
    let (link_proposal, _) = Box::pin(super::proposal_note_cases::pending_note_action(
        fixture,
        &case.scope,
        &case.local.resource.id,
        &case.local.model,
        52,
        "link_many",
        json!({"links":[{"from":tree.notes[0],"relation":"references","toTitle":"Later"}]}),
    ))
    .await;
    Box::pin(narrow_after_move(case, ctx, &tree, &space.slug)).await;
    approve_disclosure(
        fixture,
        &human,
        &case.local,
        236,
        ProviderAttachmentTarget::Project(root.clone()),
        [DocClass::UserDoc].into(),
    )
    .await;
    let selection = case
        .local
        .provider
        .select_provider(
            ctx.clone(),
            SelectProvider {
                project: Some(root.clone()),
                kind: PreferenceModelKind::Completion,
                resource: Some(case.local.resource.id.clone()),
                model: Some(case.local.model.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(selection.project_only.as_ref(), Some(root));
    let auth = ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([93; 16]),
            root.space_id.clone(),
            ChatAudience::Shared,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    for _ in 0..2 {
        let response = case
            .local
            .registry
            .call_tool_with_egress_for_test(
                invocation(&case.local, auth.clone(), 93, Some(root)),
                "delete_note",
                json!({"ref":tree.notes[0]}),
            )
            .await
            .unwrap();
        assert_eq!(response.structured_content, json!({"outcome":"trashed"}));
        assert!(has_folder(&response.egress, root, root));
        assert!(response.egress.space_metadata.is_empty());
    }

    // Keep the Personal chat readable so only the batch target has a stale history.
    restore_space(case, &root.space_id, 196).await;
    for (label, prop) in [("create_notes", proposal), ("link_many", link_proposal)] {
        let error = fixture
            .registry
            .apply_proposed_diff(human.clone(), prop)
            .await
            .expect_err(&format!(
                "{label}: a history mismatch must abort the entire batch"
            ));
        assert_eq!(
            error,
            PortError::Domain(DomainError::validation(
                ValidationReason::HistoryIncarnationMismatch
            )),
            "{label}"
        );
    }
}
