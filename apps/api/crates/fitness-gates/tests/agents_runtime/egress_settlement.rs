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

fn scoped_key(ns: u8, id: u8) -> CommandKey {
    CommandKey::from_bytes([0x44, ns, id, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1])
}

fn scoped_note(ns: u8, id: u8) -> NoteId {
    NoteId::from_bytes([0x44, ns, id, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2])
}

fn scoped_run(ns: u8, id: u8) -> AgentRunId {
    AgentRunId::from_bytes([0x44, ns, id, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3])
}

fn scoped_folder(ns: u8, id: u8) -> FolderId {
    FolderId::from_bytes([0x44, ns, id, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4])
}

macro_rules! delegate_control_port_common {
    () => {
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
        fn whoami(&self, ctx: AccountContext) -> PortFuture<'_, PrincipalInfo> {
            self.inner.whoami(ctx)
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
            ctx: AccountContext,
            request: NarrowProviderAuth,
        ) -> PortFuture<'_, EngineAuthContext> {
            self.inner.narrow_auth_for_provider(ctx, request)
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
            now: notarium_core::value::Timestamp,
            page: ControlPageRequest,
        ) -> PortFuture<'_, ControlPage<AgentSchedule>> {
            self.inner.list_due_schedules(ctx, now, page)
        }
        fn list_expired_schedule_runs(
            &self,
            ctx: MaintenanceContext,
            now: notarium_core::value::Timestamp,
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
    };
}

/// Thin `ControlPort` decorator that delegates everything to the real `ControlPlane`
/// and injects `ProviderSelection.project_only = Some(project_only)` once `active` flips,
/// exercising mid-call post-write `project_only` narrowing while keeping `allowed_classes` live.
struct ProjectOnlySelectControl {
    inner: Arc<dyn ControlPort>,
    project_only: FolderRef,
    active: Arc<std::sync::atomic::AtomicBool>,
    flip_after_selects: Option<usize>,
    strip_class_after_selects: Option<(usize, DocClass)>,
    select_calls: AtomicUsize,
    inspect_calls: Arc<AtomicUsize>,
    force_memory_readonly: bool,
    force_readonly_fence: Arc<std::sync::atomic::AtomicBool>,
    restrict_project_on_fence: Arc<std::sync::atomic::AtomicBool>,
}

impl ControlPort for ProjectOnlySelectControl {
    delegate_control_port_common!();
    fn lookup_mcp_dedup(
        &self,
        ctx: AccountContext,
        key: McpDedupKey,
    ) -> PortFuture<'_, Option<McpDedupHit>> {
        self.inner.lookup_mcp_dedup(ctx, key)
    }
    fn list_spaces(
        &self,
        ctx: AccountContext,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<AccessibleSpace>> {
        self.inner.list_spaces(ctx, page)
    }
    fn get_episode(&self, ctx: AccountContext, episode: EpisodeId) -> PortFuture<'_, AgentEpisode> {
        self.inner.get_episode(ctx, episode)
    }
    fn episode_project_hint(
        &self,
        ctx: AccountContext,
        episode: EpisodeId,
    ) -> PortFuture<'_, Option<FolderRef>> {
        self.inner.episode_project_hint(ctx, episode)
    }
    fn fence_canonical_effect(
        &self,
        auth: EngineAuthContext,
        scope: SpaceContext,
        effect: CanonicalEffect,
    ) -> PortFuture<'_, SpaceContext> {
        if self.force_readonly_fence.load(Ordering::SeqCst) {
            self.active.store(true, Ordering::SeqCst);
            return Box::pin(async { Err(DomainError::SpaceReadOnly.into()) });
        }
        if self.restrict_project_on_fence.load(Ordering::SeqCst) {
            let inner = self.inner.clone();
            let project_only = self.project_only.clone();
            return Box::pin(async move {
                let writer = inner.fence_canonical_effect(auth, scope, effect).await?;
                writer
                    .restrict_to_project(&project_only)
                    .map_err(Into::into)
            });
        }
        self.inner.fence_canonical_effect(auth, scope, effect)
    }
    fn revalidate_proposal_human(
        &self,
        ctx: AccountContext,
        access: notarium_core::auth::ProposalHumanAccess,
    ) -> PortFuture<'_, EngineAuthContext> {
        let inner = self.inner.clone();
        let strip_memory_write = self.force_memory_readonly;
        let space_id = self.project_only.space_id.clone();
        Box::pin(async move {
            let auth = inner.revalidate_proposal_human(ctx, access).await?;
            if strip_memory_write {
                let mut grants = auth.spaces().clone();
                if let Some(grant) = grants.get_mut(&space_id) {
                    grant.role = SpaceRole::Viewer;
                    grant.write_classes.clear();
                }
                return Ok(EngineAuthContext::for_human(
                    notarium_core::auth::VerifiedHuman::attest(
                        auth.principal().clone(),
                        auth.grant().clone(),
                        grants,
                        false,
                    )
                    .with_human_management(true),
                ));
            }
            Ok(auth)
        })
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
        self.inspect_calls.fetch_add(1, Ordering::SeqCst);
        if self.force_memory_readonly {
            return Box::pin(async { Err(DomainError::SpaceReadOnly.into()) });
        }
        self.inner.inspect_memory_target(ctx, target, category)
    }
    fn select_provider(
        &self,
        ctx: SpaceContext,
        request: SelectProvider,
    ) -> PortFuture<'_, ProviderSelection> {
        let inner = self.inner.clone();
        let project_only = self.project_only.clone();
        let active = self.active.clone();
        let count = self.select_calls.fetch_add(1, Ordering::SeqCst);
        let flip_after = self.flip_after_selects;
        let strip_class = self.strip_class_after_selects;
        Box::pin(async move {
            let mut sel = inner.select_provider(ctx.clone(), request).await?;
            if active.load(Ordering::SeqCst) || flip_after.is_some_and(|n| count >= n) {
                if project_only.space_id == ctx.scope().space_id {
                    sel.project_only = Some(project_only);
                } else {
                    return Err(DomainError::Provider {
                        error: notarium_core::ports::ProviderErrorCode::Unavailable,
                    }
                    .into());
                }
            }
            if let Some((n, class)) = strip_class
                && count >= n
            {
                sel.policy.allowed_classes.remove(&class);
            }
            Ok(sel)
        })
    }
}

fn registry_with_project_only_flip(
    fixture: &RuntimeFixture,
    local: &LoopbackProvider,
    project_only: FolderRef,
) -> (ToolRegistry, Arc<std::sync::atomic::AtomicBool>) {
    let (registry, active, _, _) = registry_with_fault_flips(fixture, local, project_only);
    (registry, active)
}

fn registry_with_fault_flips(
    fixture: &RuntimeFixture,
    local: &LoopbackProvider,
    project_only: FolderRef,
) -> (
    ToolRegistry,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let force_readonly_fence = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let restrict_project_on_fence = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(local.provider.clone())),
        project_only,
        active: active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: force_readonly_fence.clone(),
        restrict_project_on_fence: restrict_project_on_fence.clone(),
    });
    let registry = ToolRegistry::new(
        control,
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    (
        registry,
        active,
        force_readonly_fence,
        restrict_project_on_fence,
    )
}

fn registry_with_nth_select_project_only_flip(
    fixture: &RuntimeFixture,
    local: &LoopbackProvider,
    project_only: FolderRef,
    flip_after_selects: Option<usize>,
    strip_class_after_selects: Option<(usize, DocClass)>,
    force_memory_readonly: bool,
) -> (ToolRegistry, Arc<AtomicUsize>) {
    let inspect_calls = Arc::new(AtomicUsize::new(0));
    let control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(local.provider.clone())),
        project_only,
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects,
        strip_class_after_selects,
        select_calls: AtomicUsize::new(0),
        inspect_calls: inspect_calls.clone(),
        force_memory_readonly,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let registry = ToolRegistry::new(
        control,
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    (registry, inspect_calls)
}

#[inline(never)]
fn boxed_step<'a, F: std::future::Future<Output = ()> + 'a>(
    make: impl FnOnce() -> F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
    Box::pin(make())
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
    boxed_step(|| unmarked_root_edit_narrowing(&case)).await;
    boxed_step(|| delete_receipts(&case, &root)).await;
    boxed_step(|| root_link_receipts(&case, &root)).await;
    boxed_step(|| root_folder_writes(&case, &root)).await;
    let project = case.folder("work").await;
    case.mark(&project, "work").await;
    boxed_step(|| marked_cursor_rejections(&case, &root, &project, &cursor)).await;
    let nested = case.folder("team/docs").await;
    case.mark(&nested, "docs").await;
    let binding = case.binding(PROPOSAL, None).await;
    boxed_step(|| memory_move_proposals(&case, &root, &binding)).await;
    boxed_step(|| collisions(&case, &project, &binding)).await;
    boxed_step(|| path_probes(&case, &nested, &binding)).await;
    boxed_step(|| folder_replay_paths(&case, &root, &project)).await;
    boxed_step(|| nested_writes(&case, &nested)).await;
    let peer = case.folder("peer").await;
    case.mark(&peer, "peer").await;
    boxed_step(|| primary_project_reads(&case, &project, &peer, &binding)).await;
    boxed_step(|| stale_child_disclosure(&case, &project)).await;
    boxed_step(|| stale_project_cursors(&case, &listener, &project, &peer)).await;
    boxed_step(|| link_replay_authority(&case, &project, &peer)).await;
    boxed_step(|| link_after_source_move(&case, &project, &peer)).await;
    boxed_step(|| cross_project_stable_target_narrowing(&case, &shared, &listener)).await;
    boxed_step(|| conflict_after_project_mark(&case)).await;
    boxed_step(|| create_after_project_mark(&case)).await;
    boxed_step(|| readonly_note_replays(&case, &project, &peer)).await;
    boxed_step(|| readonly_folder_replays(&case, &project)).await;
    boxed_step(|| move_project_drift(&case, &project, &peer)).await;
    boxed_step(|| revoked_readonly_witnesses(&case, &listener)).await;
    boxed_step(|| revoked_batch_class(&case, &listener, &project)).await;
    boxed_step(|| create_notes_batch_and_regressions(&case, &listener, &project, &peer)).await;
    boxed_step(|| post_write_confinement_regressions(&case, &listener, &project, &peer, &nested))
        .await;
    boxed_step(|| edit_dir_memory_confinement_regressions(&case, &project, &nested, &binding))
        .await;
    boxed_step(|| commit_error_and_proposal_regressions(&case, &project, &peer, &binding)).await;
    let foreign_local = Box::pin(writer_fence_and_proposal_settlement_regressions(
        &case, &shared, &listener, &project, &peer, &binding,
    ))
    .await;
    let kp_keeper_auth = Box::pin(batch_link_and_confinement_regressions(
        &case,
        &shared,
        &foreign_local,
        &project,
        &peer,
        &binding,
    ))
    .await;
    let shared_cp_work = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(3, 1),
    };
    boxed_step(|| auth_failed_regressions(&case, &project, &peer)).await;
    boxed_step(|| tree_and_prefix_regressions(&case, &project, &peer)).await;
    boxed_step(|| {
        foreign_skill_and_narrowing_regressions(
            &case,
            &shared,
            &shared_cp_work,
            &foreign_local,
            &project,
            &peer,
        )
    })
    .await;
    boxed_step(|| {
        space_wide_and_proposal_scope_regressions(
            &case,
            &shared,
            &foreign_local,
            &project,
            &peer,
            &binding,
            &kp_keeper_auth,
        )
    })
    .await;
    boxed_step(|| {
        batch_os_and_journal_plan_regressions(
            &case,
            &shared,
            &shared_cp_work,
            &foreign_local,
            &project,
            &peer,
            &binding,
        )
    })
    .await;
    boxed_step(|| {
        journal_plan_and_session_fault_regressions(
            &case,
            &shared,
            &shared_cp_work,
            &foreign_local,
            &project,
            &peer,
            &binding,
        )
    })
    .await;
    let clean_valid_sh = Box::pin(multi_scope_drift_and_proposal_regressions(
        &case,
        &shared,
        &shared_cp_work,
        &foreign_local,
        &project,
        &peer,
        &binding,
    ))
    .await;
    boxed_step(|| multi_scope_links_and_memory_regressions(&case, &project, &peer)).await;
    boxed_step(|| {
        multi_scope_replay_and_abort_regressions(
            &case,
            &shared,
            &shared_cp_work,
            &foreign_local,
            &project,
            &peer,
            &clean_valid_sh,
        )
    })
    .await;
    boxed_step(|| {
        incarnation_destination_and_ability_regressions(
            &case,
            &shared,
            &foreign_local,
            &peer,
            &binding,
        )
    })
    .await;
    boxed_step(|| replay_and_egress_consistency_regressions(&case, &project, &peer)).await;
    boxed_step(|| trashed_project_links(&case, &project)).await;
    boxed_step(|| rejected_title_links(&case, &project)).await;
    boxed_step(|| trashed_nested_destination(&case, &project)).await;
    boxed_step(|| rename_during_project_move(&case, &peer)).await;
    boxed_step(|| trashed_link_targets(&case, &project, &peer)).await;
    boxed_step(|| moved_destinations(&case, &root, &project, &peer)).await;
    boxed_step(|| locked_create_replay(&case, &project, &peer)).await;
    boxed_step(|| fresh_note_destination(&case, &project)).await;
    boxed_step(|| fresh_folder_destinations(&case, &root)).await;
    boxed_step(|| nested_prefix_probe(&case, &project, &peer)).await;
    boxed_step(|| viewer_writes(&case, &project)).await;
    boxed_step(|| viewer_memory(&case, &peer)).await;
    boxed_step(|| external_memory_replay(&case, &peer)).await;
    boxed_step(|| locked_folder(&case, &nested, &binding)).await;
    boxed_step(|| folder_conflicts(&case, &project)).await;
    boxed_step(|| depth_limit(&case, &binding)).await;
    boxed_step(|| link_settlement(&case, &project, &root)).await;
    boxed_step(|| catalog_failures(&case, &binding)).await;
    boxed_step(|| full_memory(&case, &project, &nested)).await;
    boxed_step(|| revoked_memory_class(&case, &shared, &listener, &project)).await;
    boxed_step(|| blind_memory(&case, &root, &project, &nested)).await;
    boxed_step(|| shared_root_delete(&case, &shared)).await;
    boxed_step(|| cover_cursors(&case)).await;
    // Keep this project independent of the ability used in the collision cases.
    let skills = case.folder("skill-links").await;
    case.mark(&skills, "skill-links").await;
    boxed_step(|| trashed_skill_link(&case, &skills)).await;
    boxed_step(|| revoked_receipts(&case, &project)).await;
    boxed_step(|| link_replay_after_restore(&case, &project)).await;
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

    // Moving the directory itself during folder_page must roll back stale err_checkpoint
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

    // Pre-page `rollback_hidden_error`: revoke consent + move `parent` during folder lookup
    // after `record_folder_origin(work)` has already witnessed `work`.
    let pre_page_local = document_memory_provider(case, listener, 1).await;
    let pre_page_dir = case.folder("work/pre-page-dir").await;
    for sub in ["a", "b"] {
        let _ = case.folder(&format!("work/pre-page-dir/{sub}")).await;
    }
    let first_pre = pre_page_local
        .registry
        .call_tool_with_egress_for_test(
            consent_request(&pre_page_local, case.run(159), 159, None),
            "list_notes",
            json!({"project": handle, "path": "pre-page-dir", "limit": 1}),
        )
        .await
        .unwrap();
    let pre_att = personal_attachment(case, &pre_page_local).await;
    let (entered_pre, resume_pre) = case.fixture.projections.pause_folder_lookup();
    let pending_pre = pre_page_local.registry.call_tool_with_egress_for_test(
        consent_request(&pre_page_local, case.run(159), 160, None),
        "list_notes",
        json!({
            "project": handle,
            "path": "pre-page-dir",
            "limit": 1,
            "cursor": first_pre.structured_content["nextCursor"],
        }),
    );
    let (res_pre, ()) = tokio::join!(pending_pre, async {
        tokio::time::timeout(budget().remaining, entered_pre)
            .await
            .unwrap()
            .unwrap();
        case.relocate(&pre_page_dir, peer).await;
        pre_page_local
            .provider
            .revoke_attachment(
                case.fixture.human.clone(),
                AccountMutation {
                    identity: identity(case.fixture, &case.fixture.human, 6).await,
                    input: RevokeProviderAttachment {
                        id: pre_att.id,
                        expected: pre_att.revision,
                    },
                },
            )
            .await
            .unwrap();
        resume_pre.send(()).unwrap();
    });
    let (err_pre, egress_pre) = *res_pre
        .err()
        .expect("pre-page revoked consent after folder move must collapse to ResourceNotFound");
    assert_eq!(err_pre, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        egress_pre.is_empty(),
        "pre-page hidden rollback must wipe FolderEgressWitness(work): {egress_pre:?}"
    );

    // Direct-hidden `page` + `finish_hidden_page`: trash the listed folder mid-page so
    // `list_child_folders` returns `ResourceNotFound` directly from `page` (without `CursorStale`),
    // testing continuation (`has_previous == true`) + consent revoke, fresh + consent revoke,
    // and fresh with live consent (proving `finish_hidden_page` rolls back the trashed folder witness).
    for (idx, has_prev, revoke) in [(0u8, true, true), (1u8, false, true), (2u8, false, false)] {
        let dir_name = format!("direct-hidden-{idx}");
        let dir_ref = case.folder(&format!("work/{dir_name}")).await;
        for sub in ["a", "b"] {
            let _ = case.folder(&format!("work/{dir_name}/{sub}")).await;
        }
        let prov_tag = 10 + idx * 7;
        let dir_local = document_memory_provider(case, listener, prov_tag).await;
        let cursor = if has_prev {
            let p1 = dir_local
                .registry
                .call_tool_with_egress_for_test(
                    McpInvocationContext {
                        account: AccountContext::new(case.run(170 + idx), budget()),
                        target: EgressTarget::InAppProvider {
                            provider: dir_local.resource.id.clone(),
                            model: dir_local.model.clone(),
                            primary_project: None,
                        },
                        request_key: scoped_key(1, idx * 2),
                    },
                    "list_notes",
                    json!({"project": handle, "path": dir_name, "limit": 1}),
                )
                .await
                .unwrap();
            Some(
                p1.structured_content["nextCursor"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            )
        } else {
            None
        };
        let att = personal_attachment(case, &dir_local).await;
        let mut args = json!({"project": handle, "path": dir_name, "limit": 1});
        if let Some(c) = cursor {
            args["cursor"] = json!(c);
        }
        let (entered, resume) = case.fixture.projections.pause_child_folders();
        let pending = dir_local.registry.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(170 + idx), budget()),
                target: EgressTarget::InAppProvider {
                    provider: dir_local.resource.id.clone(),
                    model: dir_local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(1, idx * 2 + 1),
            },
            "list_notes",
            args,
        );
        let (res, ()) = tokio::join!(pending, async {
            tokio::time::timeout(budget().remaining, entered)
                .await
                .unwrap()
                .unwrap();
            case.trash(&dir_ref).await;
            if revoke {
                dir_local
                    .provider
                    .revoke_attachment(
                        case.fixture.human.clone(),
                        AccountMutation {
                            identity: identity(case.fixture, &case.fixture.human, prov_tag + 5)
                                .await,
                            input: RevokeProviderAttachment {
                                id: att.id,
                                expected: att.revision,
                            },
                        },
                    )
                    .await
                    .unwrap();
            }
            resume.send(()).unwrap();
        });
        if has_prev {
            let (err, egress) = *res
                .err()
                .expect("direct-hidden continuation must fail with ResourceNotFound");
            assert_eq!(err, PortError::Domain(DomainError::ResourceNotFound));
            assert!(egress.is_empty(), "leaked egress: {egress:?}");
        } else {
            let ok = res.expect("fresh page hidden folder degrades cleanly to empty");
            assert_eq!(ok.structured_content["items"], json!([]));
            assert_eq!(ok.structured_content["folders"], json!([]));
            assert!(
                !has_folder(&ok.egress, &dir_ref, work),
                "finish_hidden_page must roll back trashed folder witness: {:?}",
                ok.egress
            );
            if revoke {
                assert!(ok.egress.is_empty(), "leaked egress: {:?}", ok.egress);
            } else {
                assert!(has_folder(&ok.egress, work, work));
            }
        }
    }

    // In-place cover edit during continuation must retain `NoteEgressWitness(cover, UserDoc)`
    // across `err_checkpoint` rollback when returning `CursorStale`.
    let edit_cover_dir = case.folder("work/cover-edit-stale").await;
    for sub in ["a", "b"] {
        let _ = case.folder(&format!("work/cover-edit-stale/{sub}")).await;
    }
    let edit_cover = call(
        case.fixture,
        &case.fixture.human,
        177,
        "create_note",
        json!({"project": handle, "path": "cover-edit-stale", "body": "# Cover V1\n", "folderPage": true}),
    )
    .await
    .unwrap();
    let edit_cover_id =
        NoteId::parse(edit_cover.structured_content["noteId"].as_str().unwrap()).unwrap();
    let edit_p1 = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(177), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(1, 10),
            },
            "list_notes",
            json!({"project": handle, "path": "cover-edit-stale", "limit": 1}),
        )
        .await
        .unwrap();
    call(
        case.fixture,
        &case.fixture.human,
        178,
        "edit_note",
        json!({
            "ref": edit_cover_id,
            "fields": {"title": "Cover V2"},
            "versionToken": edit_cover.structured_content["versionToken"],
        }),
    )
    .await
    .unwrap();
    let (cover_err, cover_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(177), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(1, 11),
            },
            "list_notes",
            json!({
                "project": handle,
                "path": "cover-edit-stale",
                "limit": 1,
                "cursor": edit_p1.structured_content["nextCursor"],
            }),
        )
        .await
        .err()
        .expect("in-place cover edit must invalidate continuation with CursorStale");
    assert_eq!(cover_err, stale);
    assert!(
        cover_egress.notes.iter().any(|w| {
            w.reference.note_id == edit_cover_id
                && w.class == DocClass::UserDoc
                && w.matches_project(work)
        }),
        "in-place cover edit CursorStale must witness live cover note: {cover_egress:?}"
    );
    assert!(has_folder(&cover_egress, &edit_cover_dir, work));

    // Mid-page root rename during `pause_child_folders()` must still record `space_metadata`.
    let mid_p1 = list(179, 179, None).await.unwrap();
    let (entered_mid, resume_mid) = case.fixture.projections.pause_child_folders();
    let pending_mid = list(179, 180, Some(&mid_p1.structured_content["nextCursor"]));
    let (res_mid, ()) = tokio::join!(pending_mid, async {
        tokio::time::timeout(budget().remaining, entered_mid)
            .await
            .unwrap()
            .unwrap();
        store
            .rename_project(
                case.scope.clone(),
                change(
                    store,
                    &case.scope,
                    &root,
                    RenameProject {
                        folder: root.folder_id.clone(),
                        project_slug: None,
                        display_name: Some("Root Mid Page".into()),
                    },
                )
                .await,
            )
            .await
            .unwrap();
        resume_mid.send(()).unwrap();
    });
    let (mid_err, mid_egress) = *res_mid
        .err()
        .expect("mid-page root rename must fail continuation with CursorStale");
    assert_eq!(mid_err, stale);
    assert!(mid_egress.space_metadata.contains(&work.space_id));
    verify_narrowing(case, 28, work, mid_egress, false).await;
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

    // Parity for `create_notes` (`render_created_batch` unpinned fallback on project drift).
    let group_batch = case.folder("group-batch").await;
    let (entered, resume) = case.fixture.projections.pause_after_note_write();
    let pending = case.local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(15), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(2, 1),
        },
        "create_notes",
        json!({
            "project": case.slug,
            "notes": [{"path": "group-batch/dest", "title": "DriftedBatch", "body": "Text"}]
        }),
    );
    let (result, ()) = tokio::join!(pending, async {
        tokio::time::timeout(budget().remaining, entered)
            .await
            .unwrap()
            .unwrap();
        case.mark(&group_batch, "group-batch").await;
        resume.send(()).unwrap();
    });
    let result = result.unwrap();
    assert_eq!(result.structured_content["results"][0]["ok"], true);
    assert!(result.egress.space_metadata.contains(&group_batch.space_id));
    assert!(result.egress.space_projects.contains(&group_batch.space_id));
    verify_narrowing(case, 16, &group_batch, result.egress, false).await;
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
        assert!(
            result.egress.space_projects.contains(&root.space_id),
            "{tool} project drift must witness space_projects: {:?}",
            result.egress
        );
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
    shared: &SpaceContext,
    listener: &TcpListener,
) {
    // Run on a Shared Space with `registry_with_project_only_flip` toggling
    // `ProviderSelection { project_only: Some(cp_work) }` mid-call to exercise
    // live cross-project target narrowing across replay and fresh writes.
    let fixture = case.fixture;
    let human = &fixture.human;
    let store = &fixture.canonical;
    let shared_space = store.read_space(&shared.scope().space_id).await.unwrap();
    let shared_slug = shared_space.slug;

    let cp_work = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(3, 1),
    };
    let cp_peer = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(3, 2),
    };
    for (folder, slug) in [(&cp_work, "cp-work"), (&cp_peer, "cp-peer")] {
        store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: shared.scope().clone(),
                active_epoch: shared_space.active_epoch,
                folder_id: folder.folder_id.clone(),
                parent: None,
                slug: slug.into(),
                display_name: slug.into(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: human.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }

    let local = loopback_provider(fixture, human, listener, 70, true).await;
    for (tag, target) in [
        (
            73,
            ProviderAttachmentTarget::Personal {
                owner: human.auth().principal().clone(),
                space: shared.scope().space_id.clone(),
            },
        ),
        (
            74,
            ProviderAttachmentTarget::Space(shared.scope().space_id.clone()),
        ),
    ] {
        approve_disclosure(
            fixture,
            human,
            &local,
            tag,
            target,
            [DocClass::UserDoc, DocClass::AgentMemory].into(),
        )
        .await;
    }

    let peer_target = scoped_note(3, 1);
    let work_target = scoped_note(3, 2);
    let work_src = scoped_note(3, 3);
    let work_batch_src = scoped_note(3, 4);
    let work_pos_src = scoped_note(3, 5);
    for (parent, id, slug) in [
        (&cp_peer, &peer_target, "cp-peer-target"),
        (&cp_work, &work_target, "cp-work-target"),
        (&cp_work, &work_src, "cp-work-src"),
        (&cp_work, &work_batch_src, "cp-work-batch-src"),
        (&cp_work, &work_pos_src, "cp-work-pos-src"),
    ] {
        store
            .create_note(
                shared.clone(),
                mutation(
                    shared,
                    CreateNote {
                        note: id.clone(),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: format!("# {slug}\n\nBody.\n"),
                        folder_page: false,
                        parent: Some(parent.folder_id.clone()),
                    },
                ),
            )
            .await
            .unwrap();
    }

    let shared_run = |id: u8| {
        shared
            .auth()
            .for_agent_run(
                scoped_run(3, id),
                shared.scope().space_id.clone(),
                ChatAudience::Shared,
                shared.auth().spaces().clone(),
            )
            .unwrap()
    };
    let req = |id: u8| McpInvocationContext {
        account: AccountContext::new(shared_run(id), budget()),
        target: EgressTarget::InAppProvider {
            provider: local.resource.id.clone(),
            model: local.model.clone(),
            primary_project: None,
        },
        request_key: scoped_key(3, id),
    };
    let work_handle = format!("{shared_slug}/cp-work");
    let (po_registry, po_flip) = registry_with_project_only_flip(fixture, &local, cp_work.clone());

    let link_replay_req = || {
        po_registry.call_tool_with_egress_for_test(
            req(1),
            "link",
            json!({"from": work_src, "relation": "references", "to": peer_target}),
        )
    };
    let batch_replay_req = || {
        po_registry.call_tool_with_egress_for_test(
            req(2),
            "link_many",
            json!({"links": [{"from": work_batch_src, "relation": "references", "to": peer_target}]}),
        )
    };
    let create_replay_req = || {
        po_registry.call_tool_with_egress_for_test(
            req(3),
            "create_note",
            json!({
                "project": work_handle,
                "title": "Cross Proj Replay",
                "body": "Body",
                "links": [{"relation": "references", "to": peer_target}]
            }),
        )
    };
    let create_notes_replay_req = || {
        po_registry.call_tool_with_egress_for_test(
            req(4),
            "create_notes",
            json!({
                "project": work_handle,
                "notes": [{
                    "title": "Cross Proj Batch Replay",
                    "body": "Body",
                    "links": [{"relation": "references", "to": peer_target}]
                }]
            }),
        )
    };
    link_replay_req().await.unwrap();
    batch_replay_req().await.unwrap();
    create_replay_req().await.unwrap();
    create_notes_replay_req().await.unwrap();

    let reads = &fixture.projections;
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
            Box::pin(po_registry.call_tool_with_egress_for_test(
                req(5),
                "create_note",
                json!({
                    "project": work_handle,
                    "title": "Cross Proj Fresh",
                    "body": "Body",
                    "links": [{"relation": "references", "to": peer_target}]
                }),
            )),
        ),
        (
            "create_notes_replay",
            false,
            Box::pin(create_notes_replay_req()),
        ),
        (
            "create_notes_fresh",
            true,
            Box::pin(po_registry.call_tool_with_egress_for_test(
                req(6),
                "create_notes",
                json!({
                    "project": work_handle,
                    "notes": [{
                        "title": "Cross Proj Batch Fresh",
                        "body": "Body",
                        "links": [{"relation": "references", "to": peer_target}]
                    }]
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
    // Same-project positive control paused alongside cross-project writes.
    let mut pos_pending = Box::pin(po_registry.call_tool_with_egress_for_test(
        req(7),
        "link",
        json!({"from": work_pos_src, "relation": "references", "to": work_target}),
    ));
    let (entered_pos, resume_pos) = reads.pause_after_note_write();
    tokio::select! {
        result = &mut pos_pending => panic!("same_project positive control completed before pause: {:?}", result.err()),
        ready = tokio::time::timeout(budget().remaining, entered_pos) => {
            ready.unwrap().unwrap();
        }
    }

    // Activate mid-call `ProviderSelection { project_only: Some(cp_work) }` narrowing while
    // keeping `[UserDoc, AgentMemory]` consented so only cross-project targets are rejected.
    po_flip.store(true, Ordering::SeqCst);

    // Positive control must succeed under live `project_only == Some(cp_work)`.
    resume_pos.send(()).unwrap();
    pos_pending
        .await
        .expect("same-project link must succeed after narrowing to cp_work");

    for (label, committed, resume, pending) in paused {
        resume.send(()).unwrap();
        let (error, egress) = *pending
            .await
            .err()
            .unwrap_or_else(|| panic!("{label} must fail closed after narrowing to cp_work"));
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

    // Cross-class stable target revocation (`UserDoc -> AgentMemory` within `cp_work`) on
    // the real `ControlPlane` (`local.registry`): revoking `AgentMemory` while keeping `UserDoc`
    // must fail closed across link/link_many/create_note/create_notes while same-class succeeds.
    let mem_slot = call(
        fixture,
        human,
        164,
        "remember_about_project",
        json!({"project": work_handle, "category": "cross-class", "observation": "Memory target"}),
    )
    .await
    .unwrap();
    let mem_target =
        NoteId::parse(mem_slot.structured_content["noteId"].as_str().unwrap()).unwrap();
    let cc_src_1 = scoped_note(3, 10);
    let cc_src_2 = scoped_note(3, 11);
    let cc_pos_src = scoped_note(3, 12);
    for (id, slug) in [
        (&cc_src_1, "cc-src-1"),
        (&cc_src_2, "cc-src-2"),
        (&cc_pos_src, "cc-pos-src"),
    ] {
        store
            .create_note(
                shared.clone(),
                mutation(
                    shared,
                    CreateNote {
                        note: id.clone(),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: format!("# {slug}\n\nBody.\n"),
                        folder_page: false,
                        parent: Some(cp_work.folder_id.clone()),
                    },
                ),
            )
            .await
            .unwrap();
    }
    let cc_link_replay = || {
        local.registry.call_tool_with_egress_for_test(
            req(20),
            "link",
            json!({"from": cc_src_1, "relation": "references", "to": mem_target}),
        )
    };
    let cc_batch_replay = || {
        local.registry.call_tool_with_egress_for_test(
            req(21),
            "link_many",
            json!({"links": [{"from": cc_src_2, "relation": "references", "to": mem_target}]}),
        )
    };
    let cc_create_replay = || {
        local.registry.call_tool_with_egress_for_test(
            req(22),
            "create_note",
            json!({
                "project": work_handle,
                "title": "Cross Class Replay",
                "body": "Body",
                "links": [{"relation": "references", "to": mem_target}]
            }),
        )
    };
    let cc_create_notes_replay = || {
        local.registry.call_tool_with_egress_for_test(
            req(23),
            "create_notes",
            json!({
                "project": work_handle,
                "notes": [{
                    "title": "Cross Class Batch Replay",
                    "body": "Body",
                    "links": [{"relation": "references", "to": mem_target}]
                }]
            }),
        )
    };
    cc_link_replay().await.unwrap();
    cc_batch_replay().await.unwrap();
    cc_create_replay().await.unwrap();
    cc_create_notes_replay().await.unwrap();

    let mut cc_paused = Vec::new();
    for (label, committed, pending) in [
        (
            "cc_link_replay",
            false,
            Box::pin(cc_link_replay()) as std::pin::Pin<Box<dyn std::future::Future<Output = _>>>,
        ),
        ("cc_link_many_replay", false, Box::pin(cc_batch_replay())),
        ("cc_create_note_replay", false, Box::pin(cc_create_replay())),
        (
            "cc_create_note_fresh",
            true,
            Box::pin(local.registry.call_tool_with_egress_for_test(
                req(24),
                "create_note",
                json!({
                    "project": work_handle,
                    "title": "Cross Class Fresh",
                    "body": "Body",
                    "links": [{"relation": "references", "to": mem_target}]
                }),
            )),
        ),
        (
            "cc_create_notes_replay",
            false,
            Box::pin(cc_create_notes_replay()),
        ),
        (
            "cc_create_notes_fresh",
            true,
            Box::pin(local.registry.call_tool_with_egress_for_test(
                req(25),
                "create_notes",
                json!({
                    "project": work_handle,
                    "notes": [{
                        "title": "Cross Class Batch Fresh",
                        "body": "Body",
                        "links": [{"relation": "references", "to": mem_target}]
                    }]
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
        cc_paused.push((label, committed, resume, pending));
    }
    let mut cc_pos_pending = Box::pin(local.registry.call_tool_with_egress_for_test(
        req(26),
        "link",
        json!({"from": cc_pos_src, "relation": "references", "to": work_target}),
    ));
    let (entered_cc_pos, resume_cc_pos) = reads.pause_after_note_write();
    tokio::select! {
        result = &mut cc_pos_pending => panic!("cc positive control completed before pause: {:?}", result.err()),
        ready = tokio::time::timeout(budget().remaining, entered_cc_pos) => {
            ready.unwrap().unwrap();
        }
    }

    let mut wide = local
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
        .find(|a| {
            matches!(&a.target, ProviderAttachmentTarget::Space(id) if id == &shared.scope().space_id)
        })
        .unwrap();
    assert!(wide.disclosure.classes.remove(&DocClass::AgentMemory));
    let updated = local
        .provider
        .request_attachment(
            human.clone(),
            AccountMutation {
                identity: identity(fixture, human, 75).await,
                input: RequestProviderAttachment {
                    id: wide.id,
                    expected: Some(wide.revision),
                    resource: wide.resource,
                    resource_consent_epoch: wide.resource_consent_epoch,
                    credential_consent_epoch: wide.credential_consent_epoch,
                    target: wide.target,
                    consent: ProviderDisclosureConsent::attest_checked(wide.disclosure),
                    expires_at_ms: wide.expires_at_ms,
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
                human.clone(),
                AccountMutation {
                    identity: identity(fixture, human, 95).await,
                    input: ApproveProviderAttachment {
                        id: updated.id,
                        expected: updated.revision,
                        resource_consent_epoch: updated.resource_consent_epoch,
                        credential_consent_epoch: updated.credential_consent_epoch,
                        consent: ProviderDisclosureConsent::attest_checked(updated.disclosure),
                    },
                },
            )
            .await
            .unwrap();
    }

    resume_cc_pos.send(()).unwrap();
    cc_pos_pending
        .await
        .expect("same-class UserDoc link must succeed after AgentMemory revocation");

    for (label, committed, resume, pending) in cc_paused {
        resume.send(()).unwrap();
        let (error, egress) = *pending
            .await
            .err()
            .unwrap_or_else(|| panic!("{label} must fail closed after AgentMemory revocation"));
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

async fn revoked_memory_class(
    case: &Case<'_>,
    shared: &SpaceContext,
    listener: &TcpListener,
    work: &FolderRef,
) {
    use notarium_core::value::YamlValue;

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
    // Stale `versionToken` (`RevisionConflict`) paused after `append_memory` fails;
    // revoking `AgentMemory` must roll back the pre-write `FolderEgressWitness(work)`.
    let mut conflict_pending = Box::pin(cond_local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(183), budget()),
            target: EgressTarget::InAppProvider {
                provider: cond_local.resource.id.clone(),
                model: cond_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(4, 1),
        },
        "remember_about_project",
        json!({
            "project": format!("{}/work", case.slug),
            "category": "cond-revoked",
            "observation": "StaleCond",
            "versionToken": rev1,
        }),
    ));
    let (entered_conflict, resume_conflict) = reads.pause_after_memory_append();
    tokio::select! {
        res = &mut conflict_pending => panic!("conflict conditional memory did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, entered_conflict) => {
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
    resume_conflict.send(()).unwrap();
    let (conflict_err, conflict_egress) = *conflict_pending
        .await
        .err()
        .expect("conditional RevisionConflict must collapse to ResourceNotFound after revocation");
    assert_eq!(
        conflict_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        conflict_egress.is_empty(),
        "rejected append_memory rollback must clear pre-write witness: {conflict_egress:?}"
    );
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);

    // Conditional (`versionToken`) rejected with `BudgetExceeded` or locked-folder `SpaceReadOnly`:
    // zero-race `BudgetExceeded` witnesses the `AgentMemory` note, and post-revocation collapses to
    // `ResourceNotFound` with empty egress even though `UserDoc` remains consented.
    let cond_err_local = document_memory_provider(case, listener, 30).await;
    let slot = call(
        case.fixture,
        &case.fixture.human,
        42,
        "remember_about_project",
        json!({
            "project": format!("{}/work", case.slug),
            "category": "cond-budget",
            "observation": "Seed",
        }),
    )
    .await
    .unwrap();
    let slot_note = NoteId::parse(slot.structured_content["noteId"].as_str().unwrap()).unwrap();
    let current = case
        .fixture
        .canonical
        .get_note(
            case.scope.clone(),
            GetNote {
                note: slot_note.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let plan = notarium_syntax::frontmatter::set_field(
        current.document.explicit_read(case.scope.auth()).unwrap(),
        DocClass::AgentMemory,
        "items",
        YamlValue::Sequence(vec![YamlValue::Null; 8192 - 7]),
    )
    .unwrap();
    let mut edit = mutation(
        &case.scope,
        EditNote {
            note: slot_note.clone(),
            plan,
        },
    );
    edit.preconditions.revision = Some(current.document.revision().clone());
    let edited = case
        .fixture
        .canonical
        .edit_note(case.scope.clone(), edit)
        .await
        .unwrap();
    let head_rev = edited.value.revision.to_string();

    // Zero-race conditional BudgetExceeded witnesses the exact `AgentMemory` note.
    let (zr_err, zr_egress) = *cond_err_local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(42), budget()),
                target: EgressTarget::InAppProvider {
                    provider: cond_err_local.resource.id.clone(),
                    model: cond_err_local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(4, 2),
            },
            "remember_about_project",
            json!({
                "project": format!("{}/work", case.slug),
                "category": "cond-budget",
                "observation": "One",
                "summary": "Exceeds budget",
                "versionToken": head_rev,
            }),
        )
        .await
        .err()
        .expect("conditional summary exceeds field budget");
    assert_eq!(
        zr_err,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(
        zr_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == slot_note && w.class == DocClass::AgentMemory),
        "zero-race conditional BudgetExceeded must witness AgentMemory note: {zr_egress:?}"
    );

    let mut budget_pending = Box::pin(cond_err_local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(43), budget()),
            target: EgressTarget::InAppProvider {
                provider: cond_err_local.resource.id.clone(),
                model: cond_err_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(4, 3),
        },
        "remember_about_project",
        json!({
            "project": format!("{}/work", case.slug),
            "category": "cond-budget",
            "observation": "Two",
            "summary": "Exceeds budget",
            "versionToken": head_rev,
        }),
    ));
    let (entered_budget, resume_budget) = reads.pause_after_memory_append();
    tokio::select! {
        res = &mut budget_pending => panic!("conditional BudgetExceeded did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, entered_budget) => {
            ready.unwrap().unwrap();
        }
    }

    let mut ro_pending = Box::pin(cond_err_local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(44), budget()),
            target: EgressTarget::InAppProvider {
                provider: cond_err_local.resource.id.clone(),
                model: cond_err_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(4, 4),
        },
        "remember_about_project",
        json!({
            "project": format!("{}/work", case.slug),
            "category": "cond-budget",
            "observation": "Locked",
            "versionToken": head_rev,
        }),
    ));
    let (before_mem_ro, proceed_mem_ro) = reads.pause_memory_append();
    let (after_mem_ro, resume_mem_ro) = reads.pause_after_memory_append();
    tokio::select! {
        res = &mut ro_pending => panic!("conditional SpaceReadOnly did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, async {
            before_mem_ro.await.unwrap();
            case.set_lock(work, true).await;
            proceed_mem_ro.send(()).unwrap();
            after_mem_ro.await.unwrap();
        }) => ready.unwrap(),
    }
    case.set_lock(work, false).await;

    revoke_class(case, &cond_err_local, 35, DocClass::AgentMemory).await;
    resume_budget.send(()).unwrap();
    let (b_err, b_egress) = *budget_pending
        .await
        .err()
        .expect("conditional BudgetExceeded after AgentMemory revocation must collapse");
    assert_eq!(b_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(b_egress.is_empty(), "leaked egress: {b_egress:?}");

    resume_mem_ro.send(()).unwrap();
    let (ro_err, ro_egress) = *ro_pending
        .await
        .err()
        .expect("conditional SpaceReadOnly after AgentMemory revocation must collapse");
    assert_eq!(ro_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(ro_egress.is_empty(), "leaked egress: {ro_egress:?}");

    // Mid-call `project_only` narrowing on Shared Space: `remember_about_project(mem_work)`
    // narrowed to `project_only = Some(mem_peer)` fails closed while same-project `mem_peer`
    // positive control succeeds with `[UserDoc, AgentMemory]` live.
    let fixture = case.fixture;
    let human = &fixture.human;
    let shared_space = fixture
        .canonical
        .read_space(&shared.scope().space_id)
        .await
        .unwrap();
    let mem_work = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(4, 1),
    };
    let mem_peer = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(4, 2),
    };
    for (folder, slug) in [(&mem_work, "mem-work"), (&mem_peer, "mem-peer")] {
        fixture
            .canonical
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: shared.scope().clone(),
                active_epoch: shared_space.active_epoch,
                folder_id: folder.folder_id.clone(),
                parent: None,
                slug: slug.into(),
                display_name: slug.into(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: human.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let narrow_shared_local = loopback_provider(fixture, human, listener, 40, true).await;
    for (tag, target) in [
        (
            43,
            ProviderAttachmentTarget::Personal {
                owner: human.auth().principal().clone(),
                space: shared.scope().space_id.clone(),
            },
        ),
        (
            44,
            ProviderAttachmentTarget::Space(shared.scope().space_id.clone()),
        ),
    ] {
        approve_disclosure(
            fixture,
            human,
            &narrow_shared_local,
            tag,
            target,
            [DocClass::UserDoc, DocClass::AgentMemory].into(),
        )
        .await;
    }
    let shared_mem_auth = shared
        .auth()
        .for_agent_run(
            scoped_run(4, 5),
            shared.scope().space_id.clone(),
            ChatAudience::Shared,
            shared.auth().spaces().clone(),
        )
        .unwrap();
    let (sh_registry, sh_flip) =
        registry_with_project_only_flip(fixture, &narrow_shared_local, mem_peer.clone());
    let mut pending_sh = Box::pin(sh_registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(shared_mem_auth.clone(), budget()),
            target: EgressTarget::InAppProvider {
                provider: narrow_shared_local.resource.id.clone(),
                model: narrow_shared_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(4, 5),
        },
        "remember_about_project",
        json!({
            "project": format!("{}/mem-work", shared_space.slug),
            "category": "narrow-proj",
            "observation": "One",
        }),
    ));
    let (entered_sh, resume_sh) = reads.pause_after_memory_append();
    tokio::select! {
        res = &mut pending_sh => panic!("shared mem_work did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, entered_sh) => {
            ready.unwrap().unwrap();
        }
    }
    let mut pending_sh_pos = Box::pin(sh_registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(shared_mem_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: narrow_shared_local.resource.id.clone(),
                model: narrow_shared_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(4, 7),
        },
        "remember_about_project",
        json!({
            "project": format!("{}/mem-peer", shared_space.slug),
            "category": "narrow-proj-pos",
            "observation": "Positive",
        }),
    ));
    let (entered_sh_pos, resume_sh_pos) = reads.pause_after_memory_append();
    tokio::select! {
        res = &mut pending_sh_pos => panic!("shared mem_peer positive did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, entered_sh_pos) => {
            ready.unwrap().unwrap();
        }
    }
    sh_flip.store(true, Ordering::SeqCst);
    resume_sh_pos.send(()).unwrap();
    pending_sh_pos.await.expect(
        "same-project remember_about_project must succeed under project_only = Some(mem_peer)",
    );
    reads.note_metadata_calls.store(0, Ordering::SeqCst);
    resume_sh.send(()).unwrap();
    let (err_sh, egress_sh) = *pending_sh
        .await
        .err()
        .expect("remember_about_project narrowed to peer project must fail closed");
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    assert_unknown_commit(err_sh);
    assert!(egress_sh.is_empty());

    // Direct `remember_about_user` post-write `project_only` narrowing hits
    // `admit_receipt_metadata` + `witness_memory_target_origin` and fails closed without reading
    // note metadata or degrading to blind `"recorded"`.
    let (wrapped_registry, flip) =
        registry_with_project_only_flip(fixture, &case.local, work.clone());
    let (entered_u, resume_u) = reads.pause_after_memory_append();
    let pending_u = wrapped_registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(49), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(4, 6),
        },
        "remember_about_user",
        json!({"category": "narrow-user", "observation": "One"}),
    );
    let (res_u, ()) = tokio::join!(pending_u, async {
        tokio::time::timeout(budget().remaining, entered_u)
            .await
            .unwrap()
            .unwrap();
        flip.store(true, Ordering::SeqCst);
        reads.note_metadata_calls.store(0, Ordering::SeqCst);
        resume_u.send(()).unwrap();
    });
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    let (err_u, egress_u) = *res_u.err().expect(
        "remember_about_user narrowed to project_only must fail closed, not degrade to recorded",
    );
    assert_unknown_commit(err_u);
    assert!(egress_u.is_empty());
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

async fn create_notes_batch_and_regressions(
    case: &Case<'_>,
    listener: &TcpListener,
    work: &FolderRef,
    peer: &FolderRef,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let handle = format!("{}/work", case.slug);

    // 1. `render_created_batch` O(1) batching: normal 3-item batch uses 1 metadata batch, 0 singles
    // during receipt rendering (excluding pre-write per-item replay verification).
    let mut normal_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(190), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(5, 1),
        },
        "create_notes",
        json!({
            "project": handle,
            "notes": [
                {"title": "BatchOne", "body": "Text 1"},
                {"title": "BatchTwo", "body": "Text 2"},
                {"title": "BatchThree", "body": "Text 3"},
            ]
        }),
    ));
    let mut normal_last_resume: Option<tokio::sync::oneshot::Sender<()>> = None;
    for step in 0..3 {
        let (entered, resume) = reads.pause_after_note_write();
        if let Some(prev) = normal_last_resume.take() {
            let _: Result<(), _> = prev.send(());
        }
        tokio::select! {
            res = &mut normal_pending => panic!("normal create_notes ended early at {step}: {:?}", res.err()),
            ready = tokio::time::timeout(budget().remaining, entered) => {
                ready.unwrap().unwrap();
            }
        }
        normal_last_resume = Some(resume);
    }
    reads.note_metadata_calls.store(0, Ordering::SeqCst);
    reads.note_metadata_batch_calls.store(0, Ordering::SeqCst);
    normal_last_resume.unwrap().send(()).unwrap();
    let normal_batch = normal_pending.await.unwrap();
    let normal_items = normal_batch.structured_content["results"]
        .as_array()
        .unwrap();
    assert_eq!(normal_items.len(), 3);
    assert!(
        normal_items
            .iter()
            .all(|item| item["ok"] == true && item["noteId"].is_string())
    );
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    assert_eq!(reads.note_metadata_batch_calls.load(Ordering::SeqCst), 1);

    // 2. `render_created_batch` hidden/trashed fallback batching: 3 items in distinct subfolders
    // under a project trashed right before rendering use 1 metadata batch, 0 singles, 1 catalog batch.
    let hidden_proj = case.folder("batch-hidden-proj").await;
    case.mark(&hidden_proj, "batch-hidden-proj").await;
    let mut sub_parents = Vec::new();
    let mut hidden_notes = Vec::new();
    for i in 1u8..=3 {
        let sub = case.folder(&format!("batch-hidden-proj/sub-{i}")).await;
        sub_parents.push(sub);
        hidden_notes.push(json!({
            "path": format!("sub-{i}"),
            "title": format!("HiddenBatch-{i}"),
            "body": "Body",
        }));
    }
    let hidden_args = json!({
        "project": format!("{}/batch-hidden-proj", case.slug),
        "notes": hidden_notes,
    });
    let hidden_req = || McpInvocationContext {
        account: AccountContext::new(case.run(191), budget()),
        target: EgressTarget::InAppProvider {
            provider: case.local.resource.id.clone(),
            model: case.local.model.clone(),
            primary_project: None,
        },
        request_key: scoped_key(5, 2),
    };
    case.local
        .registry
        .call_tool_with_egress_for_test(hidden_req(), "create_notes", hidden_args.clone())
        .await
        .unwrap();
    let catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        sub_parents.clone(),
    ));
    let tracked_registry = case.registry_with_catalog(&case.local, catalog.clone());
    let mut hidden_replay = Box::pin(tracked_registry.call_tool_with_egress_for_test(
        hidden_req(),
        "create_notes",
        hidden_args,
    ));
    let mut last_resume: Option<tokio::sync::oneshot::Sender<()>> = None;
    for step in 0..3 {
        let (entered, resume) = reads.pause_after_note_write();
        if let Some(prev) = last_resume.take() {
            let _: Result<(), _> = prev.send(());
        }
        tokio::select! {
            res = &mut hidden_replay => panic!("hidden create_notes replay ended early at {step}: {:?}", res.err()),
            ready = tokio::time::timeout(budget().remaining, entered) => {
                ready.unwrap().unwrap();
            }
        }
        last_resume = Some(resume);
    }
    case.trash(&hidden_proj).await;
    reads.note_metadata_calls.store(0, Ordering::SeqCst);
    reads.note_metadata_batch_calls.store(0, Ordering::SeqCst);
    catalog.single_reads.store(0, Ordering::SeqCst);
    catalog.batch_reads.store(0, Ordering::SeqCst);
    last_resume.unwrap().send(()).unwrap();
    let hidden_res = hidden_replay.await.unwrap();
    let hidden_items = hidden_res.structured_content["results"].as_array().unwrap();
    assert_eq!(hidden_items.len(), 3);
    assert!(
        hidden_items
            .iter()
            .all(|item| item["ok"] == true && item.get("noteId").is_none())
    );
    assert_eq!(reads.note_metadata_calls.load(Ordering::SeqCst), 0);
    assert_eq!(reads.note_metadata_batch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(catalog.single_reads.load(Ordering::SeqCst), 0);
    assert_eq!(catalog.batch_reads.load(Ordering::SeqCst), 1);

    // 3. `create_notes` pure-replay revocation & all-failed revocation roll back cleanly.
    let batch_rev_local = document_memory_provider(case, listener, 80).await;
    let batch_rev_args = json!({
        "project": handle,
        "notes": [
            {"title": "RevBatchA", "body": "Text"},
            {"title": "RevBatchB", "body": "Text"},
        ]
    });
    let batch_rev_req = || McpInvocationContext {
        account: AccountContext::new(case.run(192), budget()),
        target: EgressTarget::InAppProvider {
            provider: batch_rev_local.resource.id.clone(),
            model: batch_rev_local.model.clone(),
            primary_project: None,
        },
        request_key: scoped_key(5, 3),
    };
    batch_rev_local
        .registry
        .call_tool_with_egress_for_test(batch_rev_req(), "create_notes", batch_rev_args.clone())
        .await
        .unwrap();
    let mut replay_rev = Box::pin(batch_rev_local.registry.call_tool_with_egress_for_test(
        batch_rev_req(),
        "create_notes",
        batch_rev_args,
    ));
    let (e0, r0) = reads.pause_after_note_write();
    tokio::select! {
        res = &mut replay_rev => panic!("batch replay 0 ended early: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, e0) => {
            ready.unwrap().unwrap();
        }
    }
    let (e1, r1) = reads.pause_after_note_write();
    r0.send(()).unwrap();
    tokio::select! {
        res = &mut replay_rev => panic!("batch replay 1 ended early: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, e1) => {
            ready.unwrap().unwrap();
        }
    }

    let all_fail_dir = case.folder("work/batch-all-fail").await;
    let mut all_fail_pending = Box::pin(batch_rev_local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(193), budget()),
            target: EgressTarget::InAppProvider {
                provider: batch_rev_local.resource.id.clone(),
                model: batch_rev_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(5, 4),
        },
        "create_notes",
        json!({
            "project": handle,
            "notes": [{"path": "batch-all-fail", "title": "FailItem", "body": "Text"}]
        }),
    ));
    let (before_af, proceed_af) = reads.pause_before_note_write();
    let (after_af, resume_af) = reads.pause_after_note_write();
    tokio::select! {
        res = &mut all_fail_pending => panic!("all-failed create_notes ended early: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, async {
            before_af.await.unwrap();
            case.set_lock(&all_fail_dir, true).await;
            proceed_af.send(()).unwrap();
            after_af.await.unwrap();
        }) => ready.unwrap(),
    }
    case.set_lock(&all_fail_dir, false).await;

    revoke_class(case, &batch_rev_local, 85, DocClass::UserDoc).await;
    r1.send(()).unwrap();
    let (rr_err, rr_egress) = *replay_rev
        .await
        .err()
        .expect("create_notes pure replay must collapse to ResourceNotFound after UserDoc revoke");
    assert_eq!(rr_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(rr_egress.is_empty(), "leaked egress: {rr_egress:?}");

    resume_af.send(()).unwrap();
    let (af_err, af_egress) = *all_fail_pending
        .await
        .err()
        .expect("all-failed create_notes must collapse to ResourceNotFound after UserDoc revoke");
    assert_eq!(af_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(af_egress.is_empty(), "leaked egress: {af_egress:?}");

    // 4. Multi-link `[dst_in_peer, missing]` on `create_note` and `create_notes`:
    //    - under live Space-wide consent, monotonic settlement retains the admitted peer target;
    //    - under mid-call `project_only = Some(work)` narrowing, both tools drop the unconsented peer witness.
    let peer_link_dst = scoped_note(5, 10);
    let missing_link_dst = scoped_note(5, 99);
    case.note(
        peer,
        peer_link_dst.clone(),
        "multi-link-peer",
        DocClass::UserDoc,
    )
    .await;
    let multi_links = json!([
        {"relation": "references", "to": peer_link_dst},
        {"relation": "references", "to": missing_link_dst},
    ]);
    let (ml_err, ml_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(195), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(5, 10),
            },
            "create_note",
            json!({"project": handle, "title": "MultiLinkOne", "body": "Text", "links": multi_links}),
        )
        .await
        .err()
        .expect("missing second link must fail with ResourceNotFound");
    assert_eq!(ml_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        ml_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == peer_link_dst),
        "live-consented multi-link failure must monotonically retain earlier peer link witness: {ml_egress:?}"
    );
    let ml_batch = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(195), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(5, 11),
            },
            "create_notes",
            json!({
                "project": handle,
                "notes": [{"title": "MultiLinkBatch", "body": "Text", "links": multi_links}]
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        ml_batch.structured_content["results"][0]["error"],
        "resource_not_found"
    );
    assert!(
        ml_batch
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == peer_link_dst),
        "live-consented batch multi-link failure must monotonically retain earlier peer link witness: {:?}",
        ml_batch.egress
    );

    let (ml_po_reg, ml_po_flip) =
        registry_with_project_only_flip(fixture, &case.local, work.clone());
    let (arrived_ml1, resume_ml1) = reads.pause_note_metadata();
    let mut ml_narrow_one = Box::pin(ml_po_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(195), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(5, 12),
        },
        "create_note",
        json!({
            "project": handle,
            "title": "MultiLinkNarrowOne",
            "body": "Text",
            "links": multi_links,
        }),
    ));
    tokio::select! {
        res = &mut ml_narrow_one => panic!("create_note finished before metadata pause: {:?}", res.err()),
        arrived = arrived_ml1 => { arrived.unwrap(); }
    }
    ml_po_flip.store(true, std::sync::atomic::Ordering::SeqCst);
    resume_ml1.send(()).unwrap();
    let (mln_err, mln_egress) = *ml_narrow_one
        .await
        .err()
        .expect("narrowed multi-link create_note must fail with ResourceNotFound");
    assert_eq!(mln_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        !mln_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == peer_link_dst),
        "narrowed multi-link create_note must roll back unconsented peer witness: {mln_egress:?}"
    );

    ml_po_flip.store(false, std::sync::atomic::Ordering::SeqCst);
    let (arrived_ml2, resume_ml2) = reads.pause_after_note_write();
    let mut ml_narrow_batch = Box::pin(ml_po_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(195), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(5, 13),
        },
        "create_notes",
        json!({
            "project": handle,
            "notes": [
                {"title": "MultiLinkNarrowBatchFail", "body": "Text", "links": multi_links},
                {"title": "MultiLinkNarrowBatchOk", "body": "Text"},
            ]
        }),
    ));
    tokio::select! {
        res = &mut ml_narrow_batch => panic!("create_notes finished before write pause: {:?}", res.err()),
        arrived = arrived_ml2 => { arrived.unwrap(); }
    }
    ml_po_flip.store(true, std::sync::atomic::Ordering::SeqCst);
    resume_ml2.send(()).unwrap();
    let mln_batch = ml_narrow_batch
        .await
        .expect("mixed batch with narrowed failed item and consented work item must succeed");
    assert_eq!(
        mln_batch.structured_content["results"][0]["error"],
        "resource_not_found"
    );
    assert_eq!(mln_batch.structured_content["results"][1]["ok"], true);
    assert!(
        !mln_batch
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == peer_link_dst),
        "narrowed batch multi-link failure must drop unconsented peer witness: {:?}",
        mln_batch.egress
    );

    // 5. Zero-race `rename_note` `FmNotWritable` must witness the note origin.
    let fm_note = scoped_note(5, 20);
    case.note_with_carrier(
        work,
        fm_note.clone(),
        "fm-unwritable",
        DocClass::UserDoc,
        "---\n? title\n: Old\n---\nPlain body.\n".into(),
    )
    .await;
    let (fm_err, fm_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(196), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(5, 20),
            },
            "rename_note",
            json!({"ref": fm_note, "title": "Renamed"}),
        )
        .await
        .err()
        .expect("explicit YAML key must reject rename_note with FmNotWritable");
    assert_eq!(
        fm_err,
        PortError::Domain(DomainError::validation(ValidationReason::FmNotWritable))
    );
    assert!(
        fm_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == fm_note && w.matches_project(work)),
        "zero-race rename_note FmNotWritable must witness note origin: {fm_egress:?}"
    );

    // 6. `organize/folders.rs` on Personal Space (`{Profile, AgentMemory}` genuinely remaining
    // after `UserDoc` revocation): fresh commit, pure post-write replay, pre-write replay, and
    // folder-locked `SpaceReadOnly` must NOT be bypassed by `DocClass::Profile`.
    let folder_rev_local = loopback_provider(fixture, &fixture.human, listener, 50, true).await;
    approve_disclosure(
        fixture,
        &fixture.human,
        &folder_rev_local,
        52,
        ProviderAttachmentTarget::Personal {
            owner: case.scope.auth().principal().clone(),
            space: case.scope.scope().space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Profile, DocClass::AgentMemory].into(),
    )
    .await;
    let fr_replay_dir = case.folder("work/fr-replay-dir").await;
    let _fr_fresh_dir = case.folder("work/fr-fresh-dir").await;
    let fr_lock_dir = case.folder("work/fr-lock-dir").await;
    let _fr_tent_dir = case.folder("work/fr-tent-dir").await;
    let _ = fr_replay_dir;
    let fr_replay_args =
        json!({"project": handle, "folder": "fr-replay-dir", "name": "fr-replay-done"});
    let fr_replay_req = || McpInvocationContext {
        account: AccountContext::new(case.run(197), budget()),
        target: EgressTarget::InAppProvider {
            provider: folder_rev_local.resource.id.clone(),
            model: folder_rev_local.model.clone(),
            primary_project: None,
        },
        request_key: scoped_key(5, 30),
    };
    folder_rev_local
        .registry
        .call_tool_with_egress_for_test(fr_replay_req(), "rename_folder", fr_replay_args.clone())
        .await
        .unwrap();

    // Journal an uncommitted tentative `folder-route` and cancel before canonical commit.
    let fr_tent_args = json!({"project": handle, "folder": "fr-tent-dir", "name": "fr-tent-done"});
    let fr_tent_req = || McpInvocationContext {
        account: AccountContext::new(case.run(197), budget()),
        target: EgressTarget::InAppProvider {
            provider: folder_rev_local.resource.id.clone(),
            model: folder_rev_local.model.clone(),
            primary_project: None,
        },
        request_key: scoped_key(5, 34),
    };
    {
        let (before_tent, _proceed_tent) = reads.pause_folder_write();
        let mut fr_tent = Box::pin(folder_rev_local.registry.call_tool_with_egress_for_test(
            fr_tent_req(),
            "rename_folder",
            fr_tent_args.clone(),
        ));
        tokio::select! {
            res = &mut fr_tent => panic!("tentative rename_folder did not pause: {:?}", res.err()),
            ready = tokio::time::timeout(budget().remaining, before_tent) => {
                ready.unwrap().unwrap();
            }
        }
    }

    let mut fr_fresh = Box::pin(folder_rev_local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(198), budget()),
            target: EgressTarget::InAppProvider {
                provider: folder_rev_local.resource.id.clone(),
                model: folder_rev_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(5, 31),
        },
        "rename_folder",
        json!({"project": handle, "folder": "fr-fresh-dir", "name": "fr-fresh-done"}),
    ));
    let (e_ff, r_ff) = reads.pause_after_folder_write();
    tokio::select! {
        res = &mut fr_fresh => panic!("rename_folder fresh did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, e_ff) => {
            ready.unwrap().unwrap();
        }
    }

    let mut fr_replay = Box::pin(folder_rev_local.registry.call_tool_with_egress_for_test(
        fr_replay_req(),
        "rename_folder",
        fr_replay_args.clone(),
    ));
    let (e_fr, r_fr) = reads.pause_after_folder_write();
    tokio::select! {
        res = &mut fr_replay => panic!("rename_folder replay did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, e_fr) => {
            ready.unwrap().unwrap();
        }
    }

    let mut fr_locked = Box::pin(folder_rev_local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(199), budget()),
            target: EgressTarget::InAppProvider {
                provider: folder_rev_local.resource.id.clone(),
                model: folder_rev_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(5, 32),
        },
        "rename_folder",
        json!({"project": handle, "folder": "fr-lock-dir", "name": "fr-lock-done"}),
    ));
    let (before_fl, proceed_fl) = reads.pause_folder_write();
    let (after_fl, resume_fl) = reads.pause_after_folder_write();
    tokio::select! {
        res = &mut fr_locked => panic!("rename_folder locked did not pause: {:?}", res.err()),
        ready = tokio::time::timeout(budget().remaining, async {
            before_fl.await.unwrap();
            case.set_lock(&fr_lock_dir, true).await;
            proceed_fl.send(()).unwrap();
            after_fl.await.unwrap();
        }) => ready.unwrap(),
    }
    case.set_lock(&fr_lock_dir, false).await;

    // Revoke `UserDoc` and verify `{Profile, AgentMemory}` remain live on `folder_rev_local`.
    revoke_class(case, &folder_rev_local, 55, DocClass::UserDoc).await;
    let remaining_sel = folder_rev_local
        .provider
        .select_provider(
            SpaceContext::new(case.run(197), case.scope.scope().clone(), budget()).unwrap(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(folder_rev_local.resource.id.clone()),
                model: Some(folder_rev_local.model.clone()),
                project: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        remaining_sel.policy.allowed_classes,
        BTreeSet::from([DocClass::Profile, DocClass::AgentMemory]),
        "test #6 requires Profile + AgentMemory to remain live after UserDoc revocation"
    );

    // Pre-write replay of both an already-committed route and an uncommitted tentative
    // `folder-route` must fail closed in `pre_write` BEFORE acquiring a folder writer
    // (`admitted_sql_effects` must not advance and `fr-tent-dir` must not be renamed),
    // even while `Profile` keeps `folder_mutation_class` succeeding.
    let before_effects = reads.admitted_sql_effects.load(Ordering::SeqCst);
    let (fr_pre_err, fr_pre_egress) = *folder_rev_local
        .registry
        .call_tool_with_egress_for_test(fr_replay_req(), "rename_folder", fr_replay_args)
        .await
        .err()
        .expect("rename_folder pre-write replay must fail closed after UserDoc revocation even with Profile");
    assert_eq!(fr_pre_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(fr_pre_egress.is_empty(), "leaked egress: {fr_pre_egress:?}");
    assert_eq!(
        reads.admitted_sql_effects.load(Ordering::SeqCst),
        before_effects,
        "pre-write replay must reject in pre_write before acquiring folder writer"
    );

    let (fr_tent_err, fr_tent_egress) = *folder_rev_local
        .registry
        .call_tool_with_egress_for_test(fr_tent_req(), "rename_folder", fr_tent_args)
        .await
        .err()
        .expect("uncommitted tentative rename_folder must fail closed in pre_write after UserDoc revocation");
    assert_eq!(
        fr_tent_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        fr_tent_egress.is_empty(),
        "leaked egress: {fr_tent_egress:?}"
    );
    assert_eq!(
        reads.admitted_sql_effects.load(Ordering::SeqCst),
        before_effects,
        "tentative pre-write replay must not acquire folder writer"
    );
    assert!(
        fixture
            .canonical
            .resolve_folder_path(case.scope.clone(), None, "work/fr-tent-dir".into())
            .await
            .unwrap()
            .is_some(),
        "tentative rename_folder must not mutate folder name after UserDoc revocation"
    );

    r_ff.send(()).unwrap();
    let (ff_err, ff_egress) = *fr_fresh
        .await
        .err()
        .expect("rename_folder fresh must fail closed after UserDoc revocation even with Profile");
    assert_unknown_commit(ff_err);
    assert!(ff_egress.is_empty(), "leaked egress: {ff_egress:?}");

    r_fr.send(()).unwrap();
    let (fr_err, fr_egress) = *fr_replay.await.err().expect(
        "rename_folder pure replay must collapse after UserDoc revocation even with Profile",
    );
    assert_eq!(fr_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(fr_egress.is_empty(), "leaked egress: {fr_egress:?}");

    resume_fl.send(()).unwrap();
    let (fl_err, fl_egress) = *fr_locked.await.err().expect(
        "rename_folder SpaceReadOnly must collapse after UserDoc revocation even with Profile",
    );
    assert_eq!(fl_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(fl_egress.is_empty(), "leaked egress: {fl_egress:?}");

    // 7. `MoveFolder` ability-folder guards:
    // (a) Project-pinned move of project abilities folder (containing an active skill) into an
    // ordinary folder must preserve `AbilityWriteForbidden`, witness the active skill, and leave
    // `skill_spaces` empty.
    // (b) Space-wide move of project abilities folder must preserve `AbilityWriteForbidden` and
    // witness `skill_spaces`.
    // (c) Space-wide move of an ordinary folder into Space-root `.abilities` rejects with
    // `InvalidState` and witnesses `space_metadata`.
    let skill_proj = case.folder("move-dest-skill-proj").await;
    case.mark(&skill_proj, "move-dest-skill-proj").await;
    let skill_proj_handle = format!("{}/move-dest-skill-proj", case.slug);
    let _ordinary_dest = case.folder("move-dest-skill-proj/ordinary-dest").await;
    let created_skill = call(
        fixture,
        &fixture.human,
        201,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "project", "project": skill_proj_handle},
            "name": "dest-guard-skill",
            "instructions": "Protects project abilities folder."
        }),
    )
    .await
    .unwrap();
    let skill_note_id =
        NoteId::parse(created_skill.structured_content["noteId"].as_str().unwrap()).unwrap();
    let skill_meta = fixture
        .canonical
        .get_note_metadata(
            case.scope.clone(),
            GetNote {
                note: skill_note_id.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let abilities_dir = fixture
        .canonical
        .resolve_folder_path(
            case.scope.clone(),
            Some(skill_meta.parent.unwrap()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let abilities_rel = abilities_dir
        .path
        .strip_prefix("move-dest-skill-proj/")
        .unwrap()
        .to_owned();
    let (mv_err, mv_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            invocation(&case.local, case.run(202), 202, Some(&skill_proj)),
            "move_folder",
            json!({
                "project": skill_proj_handle,
                "folder": abilities_rel,
                "toFolder": "ordinary-dest",
            }),
        )
        .await
        .err()
        .expect("moving project abilities folder must fail with AbilityWriteForbidden");
    assert_eq!(
        mv_err,
        PortError::Domain(DomainError::AbilityWriteForbidden)
    );
    assert!(
        mv_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == skill_note_id && w.class == DocClass::Skill),
        "project-pinned MoveFolder AbilityWriteForbidden must witness active skill: {mv_egress:?}"
    );
    assert!(
        mv_egress.skill_spaces.is_empty(),
        "project-pinned MoveFolder AbilityWriteForbidden must keep skill_spaces empty: {mv_egress:?}"
    );
    let (sw_mv_err, sw_mv_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(203), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(5, 39),
            },
            "move_folder",
            json!({
                "project": skill_proj_handle,
                "folder": abilities_rel,
                "toFolder": "ordinary-dest",
            }),
        )
        .await
        .err()
        .expect("Space-wide MoveFolder on abilities folder must fail with AbilityWriteForbidden");
    assert_eq!(
        sw_mv_err,
        PortError::Domain(DomainError::AbilityWriteForbidden)
    );
    assert!(
        sw_mv_egress.skill_spaces.contains(&skill_proj.space_id),
        "Space-wide MoveFolder AbilityWriteForbidden must witness skill_spaces: {sw_mv_egress:?}"
    );
    let _space_ability = call(
        fixture,
        &fixture.human,
        203,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "space", "space": case.slug},
            "name": "space-dest-guard-skill",
            "instructions": "Protects Space abilities folder."
        }),
    )
    .await
    .unwrap();
    let _ordinary_root_src = case.folder("ordinary-root-src").await;
    let (dest_err, dest_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(204), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(5, 40),
            },
            "move_folder",
            json!({
                "folder": "ordinary-root-src",
                "toFolder": ".abilities",
            }),
        )
        .await
        .err()
        .expect("moving ordinary folder into Space-root .abilities must fail");
    assert_eq!(
        dest_err,
        PortError::Domain(DomainError::validation(ValidationReason::InvalidState))
    );
    assert!(
        dest_egress.space_metadata.contains(&skill_proj.space_id),
        "Space-wide MoveFolder into .abilities must witness space_metadata: {dest_egress:?}"
    );
}

async fn post_write_confinement_regressions(
    case: &Case<'_>,
    _listener: &TcpListener,
    work: &FolderRef,
    peer: &FolderRef,
    nested: &FolderRef,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let work_handle = format!("{}/work", case.slug);
    let nested_handle = format!("{}/docs", case.slug);

    // 1. `links::render_batch`: active `Skill` target trashed between commit and render must
    // strip the stale `NoteEgressWitness` and emit `skill_spaces` via `witness_hidden_note_container`.
    let skill_target_created = call(
        fixture,
        &fixture.human,
        215,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "project", "project": work_handle},
            "name": "batch-trashed-skill-target",
            "instructions": "Target skill trashed before render_batch."
        }),
    )
    .await
    .unwrap();
    let skill_target_ref = skill_target_created.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let skill_target_id = NoteId::parse(
        skill_target_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let skill_link_src = scoped_note(6, 1);
    case.note(
        work,
        skill_link_src.clone(),
        "skill-link-src",
        DocClass::UserDoc,
    )
    .await;
    let (arrived_rb, resume_rb) = reads.pause_after_note_write();
    let mut rb_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(215), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 1),
        },
        "link_many",
        json!({"links": [{"from": skill_link_src, "relation": "references", "to": skill_target_id}]}),
    ));
    tokio::select! {
        res = &mut rb_pending => panic!("link_many finished before pause: {:?}", res.err()),
        arrived = arrived_rb => { arrived.unwrap(); }
    }
    call(
        fixture,
        &fixture.human,
        216,
        "delete_ability",
        json!({"ref": skill_target_ref}),
    )
    .await
    .unwrap();
    resume_rb.send(()).unwrap();
    let rb_res = rb_pending.await.expect(
        "link_many with post-commit trashed Skill target must succeed with stripped receipt",
    );
    assert_eq!(
        rb_res.structured_content["results"][0],
        json!({"index": 0, "ok": true})
    );
    assert!(
        rb_res.egress.skill_spaces.contains(&work.space_id),
        "render_batch trashed Skill target must emit skill_spaces: {:?}",
        rb_res.egress
    );
    assert!(
        !rb_res
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == skill_target_id),
        "render_batch must strip stale trashed Skill NoteEgressWitness: {:?}",
        rb_res.egress
    );

    // 2. `links::many`: planning-phase non-hidden failure (`AbilityWriteForbidden` on a `Skill`
    // source in `peer`, which records `NoteEgressWitness(peer_skill)` during planning) must drop
    // its unconsented `peer` witness and collapse its code when consent narrows to `work`.
    let peer_handle = format!("{}/peer", case.slug);
    let peer_skill_created = call(
        fixture,
        &fixture.human,
        217,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "project", "project": peer_handle},
            "name": "plan-fail-peer-skill",
            "instructions": "Skill source in peer for planning-phase failure narrowing test."
        }),
    )
    .await
    .unwrap();
    let peer_skill_id = NoteId::parse(
        peer_skill_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let plan_fail_peer = scoped_note(6, 2);
    let plan_ok_work = scoped_note(6, 3);
    case.note(
        peer,
        plan_fail_peer.clone(),
        "plan-fail-peer",
        DocClass::UserDoc,
    )
    .await;
    case.note(
        work,
        plan_ok_work.clone(),
        "plan-ok-work",
        DocClass::UserDoc,
    )
    .await;
    let (po_work_reg, po_work_flip) =
        registry_with_project_only_flip(fixture, &case.local, work.clone());
    let (arrived_lp, resume_lp) = reads.pause_after_note_write();
    let mut lp_pending = Box::pin(po_work_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(216), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 2),
        },
        "link_many",
        json!({"links": [
            {"from": peer_skill_id, "relation": "references", "toTitle": "Later"},
            {"from": plan_ok_work, "relation": "references", "toTitle": "Later"},
        ]}),
    ));
    tokio::select! {
        res = &mut lp_pending => panic!("link_many finished before pause: {:?}", res.err()),
        arrived = arrived_lp => { arrived.unwrap(); }
    }
    po_work_flip.store(true, Ordering::SeqCst);
    resume_lp.send(()).unwrap();
    let lp_res = lp_pending
        .await
        .expect("mixed link_many with narrowed planning failure must succeed for consented item");
    assert_eq!(
        lp_res.structured_content["results"][0]["error"],
        "resource_not_found"
    );
    assert_eq!(lp_res.structured_content["results"][1]["ok"], true);
    assert!(
        !lp_res
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == peer_skill_id),
        "narrowed link_many planning failure must drop unconsented peer witness: {:?}",
        lp_res.egress
    );

    // 3. `create_many`: `failed_items` `PathConflict` that genuinely entered `failed_items`
    // under live Space-wide consent with `NoteEgressWitness(cm_fail_peer)` must drop the
    // stale witness and collapse its code when `cm_fail_peer` is trashed while item 1 runs.
    po_work_flip.store(false, Ordering::SeqCst);
    let cm_dup_note = scoped_note(6, 4);
    let cm_fail_peer = scoped_note(6, 14);
    case.note(work, cm_dup_note, "cm-dup-peer-link", DocClass::UserDoc)
        .await;
    case.note(
        peer,
        cm_fail_peer.clone(),
        "cm-fail-peer",
        DocClass::UserDoc,
    )
    .await;
    let (arrived_cm0, resume_cm0) = reads.pause_after_note_write();
    let mut cm_pending = Box::pin(po_work_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(217), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 3),
        },
        "create_notes",
        json!({
            "project": work_handle,
            "notes": [
                {
                    "title": "cm-dup-peer-link",
                    "body": "Body",
                    "links": [{"relation": "references", "to": cm_fail_peer}],
                },
                {"title": "cm-ok-work-note", "body": "Body"},
            ]
        }),
    ));
    tokio::select! {
        res = &mut cm_pending => panic!("create_notes finished before item 0 pause: {:?}", res.err()),
        arrived = arrived_cm0 => { arrived.unwrap(); }
    }
    // Arm item 1's before-write pause BEFORE resuming item 0 so item 0 completes
    // `execute` under Space-wide consent and enters `failed_items` with `PathConflict`.
    let (arrived_cm1, resume_cm1) = reads.pause_before_note_write();
    resume_cm0.send(()).unwrap();
    tokio::select! {
        res = &mut cm_pending => panic!("create_notes finished before item 1 pause: {:?}", res.err()),
        arrived = arrived_cm1 => { arrived.unwrap(); }
    }
    // Trash `cm_fail_peer` under live Space-wide consent: strictly exercises
    // `failed_items` `notes_fresh` (unpatched `link_targets_allowed` would pass
    // and leak the stale trashed witness with `"path_conflict"`).
    call(
        fixture,
        &fixture.human,
        226,
        "delete_note",
        json!({"ref": cm_fail_peer}),
    )
    .await
    .unwrap();
    resume_cm1.send(()).unwrap();
    let cm_res = cm_pending.await.expect(
        "mixed create_notes with trashed failed_item link target must succeed for consented item",
    );
    assert_eq!(
        cm_res.structured_content["results"][0]["error"],
        "resource_not_found"
    );
    assert_eq!(cm_res.structured_content["results"][1]["ok"], true);
    assert!(
        !cm_res
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == cm_fail_peer),
        "create_notes failed_item with trashed link target must drop stale witness: {:?}",
        cm_res.egress
    );

    // 4. `create_one`: pre-write `space_metadata` recorded during nested-project placement must
    // roll back cleanly when consent narrows to `project_only = Some(nested)` before commit.
    let (po_nested_reg, po_nested_flip) =
        registry_with_project_only_flip(fixture, &case.local, nested.clone());
    let (arrived_co, resume_co) = reads.pause_note_metadata();
    let mut co_pending = Box::pin(po_nested_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(218), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 4),
        },
        "create_note",
        json!({
            "project": nested_handle,
            "path": "team/docs/narrowed-sub",
            "title": "NestedSpaceMetaRollback",
            "body": "Body",
            "links": [
                {"relation": "references", "to": plan_fail_peer},
                {"relation": "references", "to": scoped_note(6, 99)},
            ],
        }),
    ));
    tokio::select! {
        res = &mut co_pending => panic!("create_note finished before metadata pause: {:?}", res.err()),
        arrived = arrived_co => { arrived.unwrap(); }
    }
    po_nested_flip.store(true, Ordering::SeqCst);
    resume_co.send(()).unwrap();
    let (co_err, co_egress) = *co_pending
        .await
        .err()
        .expect("create_note with narrowed nested consent must fail with ResourceNotFound");
    assert_eq!(co_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        co_egress.is_empty(),
        "create_note must roll back pre-write space_metadata and link witnesses on narrowing: {co_egress:?}"
    );
}

async fn edit_dir_memory_confinement_regressions(
    case: &Case<'_>,
    work: &FolderRef,
    nested: &FolderRef,
    binding: &PersonalToolInvocation,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let work_handle = format!("{}/work", case.slug);
    let nested_handle = format!("{}/docs", case.slug);
    let (po_nested_reg, po_nested_flip) =
        registry_with_project_only_flip(fixture, &case.local, nested.clone());

    // 5. `edit_note`:
    // (a) Concurrent `mark_project` on the note's folder must replace pre-write `(note, work)`
    // with exact `(note, edit_sub)` + `space_metadata` (no duplicate pre-write witness).
    // (b) Replaying the same `edit_note` under `project_only = Some(edit_sub)` must fail closed
    // because `route.project = Some(work)` is no longer consented.
    // (c) Post-commit trash must return stripped `{"outcome": "edited"}` with empty `egress.notes`.
    let edit_sub = case.folder("work/edit-drift-sub").await;
    let edit_drift_id = scoped_note(6, 5);
    case.note(
        &edit_sub,
        edit_drift_id.clone(),
        "edit-drift",
        DocClass::UserDoc,
    )
    .await;
    let edit_drift_req = || McpInvocationContext {
        account: AccountContext::new(case.run(219), budget()),
        target: EgressTarget::InAppProvider {
            provider: case.local.resource.id.clone(),
            model: case.local.model.clone(),
            primary_project: None,
        },
        request_key: scoped_key(6, 5),
    };
    let edit_drift_args =
        json!({"ref": edit_drift_id, "operation": "append", "content": "Drifted."});
    let (arrived_ed, resume_ed) = reads.pause_after_note_write();
    let mut ed_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        edit_drift_req(),
        "edit_note",
        edit_drift_args.clone(),
    ));
    tokio::select! {
        res = &mut ed_pending => panic!("edit_note finished before pause: {:?}", res.err()),
        arrived = arrived_ed => { arrived.unwrap(); }
    }
    case.mark(&edit_sub, "edit-drift-sub").await;
    resume_ed.send(()).unwrap();
    let ed_res = ed_pending
        .await
        .expect("edit_note across concurrent mark_project must succeed under Space-wide consent");
    let drift_witnesses: Vec<_> = ed_res
        .egress
        .notes
        .iter()
        .filter(|w| w.reference.note_id == edit_drift_id)
        .collect();
    assert_eq!(
        drift_witnesses.len(),
        1,
        "edit_note must not duplicate pre-write and post-write witnesses: {:?}",
        ed_res.egress
    );
    assert!(drift_witnesses[0].matches_project(&edit_sub));
    assert!(
        ed_res.egress.space_metadata.contains(&work.space_id),
        "edit_note project drift must witness space_metadata: {:?}",
        ed_res.egress
    );

    let (po_sub_reg, po_sub_flip) =
        registry_with_project_only_flip(fixture, &case.local, edit_sub.clone());
    po_sub_flip.store(true, Ordering::SeqCst);
    let (ed_replay_err, ed_replay_egress) = *po_sub_reg
        .call_tool_with_egress_for_test(edit_drift_req(), "edit_note", edit_drift_args)
        .await
        .err()
        .expect(
            "edit_note replay under project_only = Some(edit_sub) must reject route.project = work",
        );
    assert_eq!(
        ed_replay_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        ed_replay_egress.is_empty(),
        "rejected edit_note replay must emit empty egress: {ed_replay_egress:?}"
    );

    let edit_trash_id = scoped_note(6, 6);
    case.note(
        work,
        edit_trash_id.clone(),
        "edit-post-trash",
        DocClass::UserDoc,
    )
    .await;
    let (arrived_et, resume_et) = reads.pause_after_note_write();
    let mut et_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(220), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 6),
        },
        "edit_note",
        json!({"ref": edit_trash_id, "operation": "append", "content": "Trashed."}),
    ));
    tokio::select! {
        res = &mut et_pending => panic!("edit_note trash finished before pause: {:?}", res.err()),
        arrived = arrived_et => { arrived.unwrap(); }
    }
    call(
        fixture,
        &fixture.human,
        220,
        "delete_note",
        json!({"ref": edit_trash_id}),
    )
    .await
    .unwrap();
    resume_et.send(()).unwrap();
    let et_res = et_pending
        .await
        .expect("edit_note trashed after commit must return stripped receipt");
    assert_eq!(et_res.structured_content, json!({"outcome": "edited"}));
    assert!(has_folder(&et_res.egress, work, work));
    assert!(
        et_res.egress.notes.is_empty(),
        "post-commit trashed edit_note must clear pre-write NoteEgressWitness: {:?}",
        et_res.egress
    );

    // 6. `read_tools/directory.rs`: nested-project cover `CursorStale` under mid-call
    // `project_only = Some(nested)` narrowing must fail closed without leaking `space_metadata`.
    let nested_cover_dir = case.folder("team/docs/cover-narrow").await;
    let nested_cover_created = call(
        fixture,
        &fixture.human,
        227,
        "create_note",
        json!({
            "project": nested_handle,
            "path": "cover-narrow",
            "body": "# Nested Cover\n",
            "folderPage": true,
        }),
    )
    .await
    .unwrap();
    let nested_cover_id = NoteId::parse(
        nested_cover_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let _ = nested_cover_dir;
    po_nested_flip.store(false, Ordering::SeqCst);
    let (arrived_dir, resume_dir) = reads.pause_note_metadata();
    let mut dir_pending = Box::pin(po_nested_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(221), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 7),
        },
        "list_notes",
        json!({"project": nested_handle, "path": "cover-narrow"}),
    ));
    tokio::select! {
        res = &mut dir_pending => panic!("list_notes finished before cover metadata pause: {:?}", res.err()),
        arrived = arrived_dir => { arrived.unwrap(); }
    }
    // Move `nested_cover_id` INSIDE `nested` (`team/docs/cover-dst`) so `cover.in_project(nested)`
    // remains `true` while `project_path_requires_space_wide` / `path_requires_space_wide` is `true`
    // (strictly revert-sensitive: reverting `needs_space_wide` + `stale_cover` returns `CursorStale`
    // and leaks `space_metadata`).
    let nested_cover_dst = case.folder("team/docs/cover-dst").await;
    case.move_to(&nested_cover_id, &nested_cover_dst, "index")
        .await;
    po_nested_flip.store(true, Ordering::SeqCst);
    resume_dir.send(()).unwrap();
    let (dir_err, dir_egress) = *dir_pending
        .await
        .err()
        .expect("nested cover CursorStale under project_only narrowing must fail closed");
    assert_eq!(dir_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        dir_egress.space_metadata.is_empty() && dir_egress.is_empty(),
        "narrowed nested cover CursorStale must not leak space_metadata: {dir_egress:?}"
    );

    // 6(b). `read_tools/directory.rs` continuation `corpus::hidden` path: nested-project
    // subfolder trashed + consent narrowed to `project_only = Some(nested)` must pass
    // `needs_space_wide` to `witness_stale_directory` and fail closed with `ResourceNotFound`.
    po_nested_flip.store(false, Ordering::SeqCst);
    let nested_cont_sub = case.folder("team/docs/cont-narrow-sub").await;
    for sub in ["a", "b"] {
        let _ = case
            .folder(&format!("team/docs/cont-narrow-sub/{sub}"))
            .await;
    }
    let cont_p1 = po_nested_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(221), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(6, 18),
            },
            "list_notes",
            json!({"project": nested_handle, "path": "cont-narrow-sub", "limit": 1}),
        )
        .await
        .unwrap();
    let (arrived_cont2, resume_cont2) = reads.pause_child_folders();
    let mut cont2_pending = Box::pin(po_nested_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(221), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 19),
        },
        "list_notes",
        json!({"project": nested_handle, "path": "cont-narrow-sub", "limit": 1, "cursor": cont_p1.structured_content["nextCursor"]}),
    ));
    tokio::select! {
        res = &mut cont2_pending => panic!("list_notes continuation 2 finished before pause: {:?}", res.err()),
        arrived = arrived_cont2 => { arrived.unwrap(); }
    }
    case.trash(&nested_cont_sub).await;
    po_nested_flip.store(true, Ordering::SeqCst);
    resume_cont2.send(()).unwrap();
    let (cont_err, cont_egress) = *cont2_pending
        .await
        .err()
        .expect("narrowed nested continuation hidden error must fail closed");
    assert_eq!(cont_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cont_egress.is_empty(),
        "narrowed nested continuation hidden error must emit empty egress: {cont_egress:?}"
    );

    // 7. `memory::witness_memory_readonly` & `proposals::plan_memory`:
    // (a) Unconditional `remember_about_user` (`conditional == false`) where `!can_write_memory_space`
    // and consent narrows to `project_only = Some(work)` before `witness_memory_readonly` must
    // collapse to `ResourceNotFound` (not leak `SpaceReadOnly`).
    // (b1) `flip_after_selects = 1` triggers in `admit_proposal_targets` (`inspect_calls == 1`).
    // (b2) `flip_after_selects = 2` reaches `proposals::plan_memory` (`inspect_calls == 2`) and
    // must invalidate `selection_cache` and fail closed (not approve from cache).
    // (c) Conditional `remember_about_project` proposal whose `AgentMemory` consent is revoked
    // right after `witness_memory_revision` (while `UserDoc` stays live) must fail closed.
    for (label, key_id, flip_after, force_ro, expected_inspects) in [
        (
            "unconditional witness_memory_readonly narrowing",
            8u8,
            1usize,
            true,
            1usize,
        ),
        (
            "admit_proposal_targets stale selection_cache",
            9u8,
            1usize,
            false,
            1usize,
        ),
        (
            "proposals::plan_memory stale selection_cache",
            20u8,
            2usize,
            false,
            2usize,
        ),
    ] {
        let (reg, inspect_calls) = registry_with_nth_select_project_only_flip(
            fixture,
            &case.local,
            work.clone(),
            Some(flip_after),
            None,
            force_ro,
        );
        let auth = case.run(PROPOSAL);
        auth.taint().mark_external_read();
        let (err, egress) = *reg
            .call_personal_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(auth, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: case.local.resource.id.clone(),
                        model: case.local.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(6, key_id),
                },
                binding.clone(),
                "remember_about_user",
                json!({"observation": format!("Check {label}")}),
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("{label} must fail closed with ResourceNotFound"));
        assert_eq!(
            err,
            PortError::Domain(DomainError::ResourceNotFound),
            "{label}"
        );
        assert!(egress.is_empty(), "{label} leaked egress: {egress:?}");
        assert_eq!(
            inspect_calls.load(Ordering::SeqCst),
            expected_inspects,
            "{label} inspect_calls mismatch"
        );
    }

    // 7(c). Conditional `remember_about_project` with `AgentMemory` revoked after
    // `witness_memory_revision` while `UserDoc` stays consented on `work`.
    let mem_seeded = call(
        fixture,
        &fixture.human,
        222,
        "remember_about_project",
        json!({"project": work_handle, "observation": "Seed project memory."}),
    )
    .await
    .unwrap();
    let mem_rev = mem_seeded.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let (mem_proj_reg, mem_proj_inspects) = registry_with_nth_select_project_only_flip(
        fixture,
        &case.local,
        work.clone(),
        None,
        Some((2, DocClass::AgentMemory)),
        false,
    );
    let mem_proj_auth = case.run(PROPOSAL);
    mem_proj_auth.taint().mark_external_read();
    let (mp_err, mp_egress) = *mem_proj_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(mem_proj_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(6, 21),
            },
            binding.clone(),
            "remember_about_project",
            json!({
                "project": work_handle,
                "observation": "Conditional memory update.",
                "versionToken": mem_rev,
            }),
        )
        .await
        .err()
        .expect("conditional remember_about_project must fail closed when AgentMemory is revoked after witness_memory_revision");
    assert_eq!(mp_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        mp_egress.is_empty(),
        "conditional remember_about_project revocation must emit empty egress: {mp_egress:?}"
    );
    assert_eq!(mem_proj_inspects.load(Ordering::SeqCst), 1);
}

async fn commit_error_and_proposal_regressions(
    case: &Case<'_>,
    work: &FolderRef,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let work_handle = format!("{}/work", case.slug);
    let plan_fail_peer = scoped_note(6, 2);

    // 8. `links::single` commit-error (`RevisionConflict`) with active `Skill` target
    // trashed concurrently must strip stale `NoteEgressWitness` and emit `skill_spaces`
    // via `witness_hidden_note_container` (never dropping `Skill` scope on error).
    let err_skill_created = call(
        fixture,
        &fixture.human,
        223,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "project", "project": work_handle},
            "name": "commit-err-trashed-skill",
            "instructions": "Skill target trashed before link commit error."
        }),
    )
    .await
    .unwrap();
    let err_skill_ref = err_skill_created.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let err_skill_id = NoteId::parse(
        err_skill_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let err_link_src = scoped_note(6, 22);
    case.note(
        work,
        err_link_src.clone(),
        "err-link-src",
        DocClass::UserDoc,
    )
    .await;
    let (arrived_ls, resume_ls) = reads.pause_before_note_write();
    let mut ls_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(223), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 22),
        },
        "link",
        json!({"from": err_link_src, "relation": "references", "to": err_skill_id}),
    ));
    tokio::select! {
        res = &mut ls_pending => panic!("link finished before pause: {:?}", res.err()),
        arrived = arrived_ls => { arrived.unwrap(); }
    }
    // Cause `RevisionConflict` on `err_link_src` first so canonical `engine.link`
    // returns `RevisionConflict`, then arm `after_note_write` and trash `err_skill_id`
    // before `links::single`'s commit-error settlement runs.
    call(
        fixture,
        &fixture.human,
        224,
        "edit_note",
        json!({"ref": err_link_src, "operation": "append", "content": "Bump rev."}),
    )
    .await
    .unwrap();
    let (arrived_ls_after, resume_ls_after) = reads.pause_after_note_write();
    resume_ls.send(()).unwrap();
    tokio::select! {
        res = &mut ls_pending => panic!("link finished before after_note_write pause: {:?}", res.err()),
        arrived = arrived_ls_after => { arrived.unwrap(); }
    }
    call(
        fixture,
        &fixture.human,
        225,
        "delete_ability",
        json!({"ref": err_skill_ref}),
    )
    .await
    .unwrap();
    resume_ls_after.send(()).unwrap();
    let (ls_err, ls_egress) = *ls_pending
        .await
        .err()
        .expect("link with concurrent rev bump must fail with RevisionConflict");
    assert!(
        matches!(
            ls_err,
            PortError::Domain(DomainError::RevisionConflict { .. })
        ),
        "expected RevisionConflict, got {ls_err:?}"
    );
    assert!(
        ls_egress.skill_spaces.contains(&work.space_id),
        "links::single commit-error trashed Skill target must emit skill_spaces: {ls_egress:?}"
    );
    assert!(
        !ls_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == err_skill_id),
        "links::single commit-error must strip stale trashed Skill witness: {ls_egress:?}"
    );

    // 9. `edit.rs`: fresh `edit_note` that already read the body and matched `find` before a
    // wildcard `commits_on_error` write failure (`IdempotencyKeyReused`, where
    // `witness_commit_note_error` leaves `delta.notes` empty) must execute
    // `preserve_edit_body_witness_on_error`:
    // (a) under live consent, preserves `NoteEgressWitness(note, work)`;
    // (b) under mid-`metadata_snapshot` narrowing away from `work`, collapses to
    // `ResourceNotFound` with empty egress.
    let edit_ro_id = scoped_note(6, 23);
    case.note_with_carrier(
        work,
        edit_ro_id.clone(),
        "edit-ro-preserve",
        DocClass::UserDoc,
        "---\ntitle: Edit RO\n---\n# Edit RO\n\nSECRET_TOKEN\n".into(),
    )
    .await;
    let (fault_reg, fault_po_flip, fault_ro_fence, _fault_restrict_fence) =
        registry_with_fault_flips(fixture, &case.local, work.clone());
    *reads.fail_next_edit_domain.lock().unwrap() = Some(DomainError::IdempotencyKeyReused);
    let (ero_err, ero_egress) = *fault_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(226), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(6, 23),
            },
            "edit_note",
            json!({
                "ref": edit_ro_id,
                "operation": "findReplace",
                "find": "SECRET_TOKEN",
                "content": "UPDATED_TOKEN",
            }),
        )
        .await
        .err()
        .expect("edit_note rejected with IdempotencyKeyReused must fail");
    assert_eq!(
        ero_err,
        PortError::Domain(DomainError::IdempotencyKeyReused)
    );
    assert!(
        ero_egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == edit_ro_id && w.matches_project(work)),
        "edit_note IdempotencyKeyReused after body read must preserve NoteEgressWitness: {ero_egress:?}"
    );
    // 9(b). Narrow consent to `peer` while `preserve_edit_body_witness_on_error`'s
    // `metadata_snapshot` is in flight: post-read re-confinement must fail closed.
    let (po_peer_edit_reg, po_peer_edit_flip) =
        registry_with_project_only_flip(fixture, &case.local, peer.clone());
    *reads.fail_next_edit_domain.lock().unwrap() = Some(DomainError::IdempotencyKeyReused);
    // First `get_note_metadata` is in `observe_note_with_class`; let it pass, then pause
    // the second `get_note_metadata` inside `preserve_edit_body_witness_on_error`.
    let (arr_e9_1, res_e9_1) = reads.pause_note_metadata();
    let mut e9b_pending = Box::pin(po_peer_edit_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(226), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 28),
        },
        "edit_note",
        json!({
            "ref": edit_ro_id,
            "operation": "findReplace",
            "find": "SECRET_TOKEN",
            "content": "UPDATED_TOKEN_2",
        }),
    ));
    tokio::select! {
        res = &mut e9b_pending => panic!("edit_note 9(b) finished before observe pause: {:?}", res.err()),
        arrived = arr_e9_1 => { arrived.unwrap(); }
    }
    let (arr_e9_2, res_e9_2) = reads.pause_note_metadata();
    res_e9_1.send(()).unwrap();
    tokio::select! {
        res = &mut e9b_pending => panic!("edit_note 9(b) finished before preserve pause: {:?}", res.err()),
        arrived = arr_e9_2 => { arrived.unwrap(); }
    }
    po_peer_edit_flip.store(true, Ordering::SeqCst);
    res_e9_2.send(()).unwrap();
    let (e9b_err, e9b_egress) = *e9b_pending
        .await
        .err()
        .expect("narrowed preserve_edit_body_witness_on_error must fail closed");
    assert_eq!(e9b_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        e9b_egress.is_empty(),
        "narrowed preserve_edit_body_witness_on_error must emit empty egress: {e9b_egress:?}"
    );

    // 10. `folders::acquire_folder_writer`: project-folder `rename_folder` (`requires_space_wide`,
    // empty egress delta before writer) failing `corpus_writer` with `SpaceReadOnly` at the exact
    // moment consent narrows to `project_only = Some(work)` (after `pre_write` passed Space-wide)
    // must collapse `SpaceReadOnly` to `ResourceNotFound` with empty egress.
    fault_po_flip.store(false, Ordering::SeqCst);
    fault_ro_fence.store(true, Ordering::SeqCst);
    let (fw_err, fw_egress) = *fault_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(227), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(6, 24),
            },
            "rename_folder",
            json!({"project": work_handle, "folder": "work", "name": "Work"}),
        )
        .await
        .err()
        .expect("project-folder rename_folder with SpaceReadOnly + narrowing must fail closed");
    assert_eq!(fw_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        fw_egress.is_empty(),
        "narrowed project-folder rename_folder SpaceReadOnly must emit empty egress: {fw_egress:?}"
    );
    fault_ro_fence.store(false, Ordering::SeqCst);
    fault_po_flip.store(false, Ordering::SeqCst);

    // 11. `proposals.rs`: `EditNote` proposal where the note moves `work -> peer` between
    // `plan_proposal` and `preview_proposal` must fail closed with `ResourceNotFound` and
    // empty egress (neither stale `(note, work)` nor duplicate `(note, peer)`).
    let prop_move_id = scoped_note(6, 25);
    case.note(
        work,
        prop_move_id.clone(),
        "prop-preview-move",
        DocClass::UserDoc,
    )
    .await;
    let (arrived_pm, resume_pm) = reads.pause_note_read();
    let pm_auth = case.run(PROPOSAL);
    pm_auth.taint().mark_external_read();
    let mut pm_pending = Box::pin(case.local.registry.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(pm_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 25),
        },
        binding.clone(),
        "edit_note",
        json!({"ref": prop_move_id, "operation": "append", "content": "Preview move."}),
    ));
    // First `get_note` is inside `plan_proposal`; let it pass, then pause the second
    // `get_note` inside `preview_proposal`.
    tokio::select! {
        res = &mut pm_pending => panic!("edit_note proposal finished before plan read pause: {:?}", res.err()),
        arrived = arrived_pm => { arrived.unwrap(); }
    }
    let (arrived_pm2, resume_pm2) = reads.pause_note_read();
    resume_pm.send(()).unwrap();
    tokio::select! {
        res = &mut pm_pending => panic!("edit_note proposal finished before preview read pause: {:?}", res.err()),
        arrived = arrived_pm2 => { arrived.unwrap(); }
    }
    case.move_to(&prop_move_id, peer, "prop-preview-move").await;
    resume_pm2.send(()).unwrap();
    let (pm_err, pm_egress) = *pm_pending
        .await
        .err()
        .expect("edit_note proposal moved before preview_proposal must fail closed");
    assert_eq!(pm_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        pm_egress.is_empty(),
        "edit_note proposal hidden preview failure must roll back pre-preview witnesses: {pm_egress:?}"
    );

    // 12. `organize/links/proposal.rs`: mixed `LinkMany` proposal where item 0 (`work`) is
    // `Ready`, item 1 witnesses `peer` target then rejects (`RevisionConflict` on bumped same
    // source), and consent narrows to `project_only = Some(work)` before item 2 (`work`, `Ready`)
    // finishes: must succeed with `approvalRequired` while dropping the revoked `peer` witness
    // from item 1's rejected delta.
    let lp_prop_src1 = scoped_note(6, 26);
    let lp_prop_src2 = scoped_note(6, 27);
    case.note(
        work,
        lp_prop_src1.clone(),
        "lp-prop-src1",
        DocClass::UserDoc,
    )
    .await;
    case.note(
        work,
        lp_prop_src2.clone(),
        "lp-prop-src2",
        DocClass::UserDoc,
    )
    .await;
    let (lp_prop_reg, lp_prop_flip) =
        registry_with_project_only_flip(fixture, &case.local, work.clone());
    // Pause on item 0's `metadata_snapshot`, pass it, pause on item 1's `metadata_snapshot`
    // (bump `lp_prop_src1` rev so item 1 witnesses `plan_fail_peer` then rejects with
    // `RevisionConflict`), then pause on item 2's `metadata_snapshot` and narrow to `work`.
    let (arr_l0, res_l0) = reads.pause_note_metadata();
    let lpp_auth = case.run(PROPOSAL);
    lpp_auth.taint().mark_external_read();
    let mut lpp_pending = Box::pin(lp_prop_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(lpp_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 26),
        },
        binding.clone(),
        "link_many",
        json!({"links": [
            {"from": lp_prop_src1, "relation": "references", "toTitle": "Later"},
            {"from": lp_prop_src1, "relation": "references", "to": plan_fail_peer},
            {"from": lp_prop_src2, "relation": "references", "toTitle": "Later2"},
        ]}),
    ));
    tokio::select! {
        res = &mut lpp_pending => panic!("link_many proposal finished before item 0 pause: {:?}", res.err()),
        arrived = arr_l0 => { arrived.unwrap(); }
    }
    let (arr_l1, res_l1) = reads.pause_note_metadata();
    res_l0.send(()).unwrap();
    tokio::select! {
        res = &mut lpp_pending => panic!("link_many proposal finished before item 1 pause: {:?}", res.err()),
        arrived = arr_l1 => { arrived.unwrap(); }
    }
    // Bump `lp_prop_src1` before item 1 reads its metadata so item 1 witnesses `plan_fail_peer`
    // in `plan_link_located` and then rejects with `RevisionConflict` against item 0's observed rev.
    call(
        fixture,
        &fixture.human,
        228,
        "edit_note",
        json!({"ref": lp_prop_src1, "operation": "append", "content": "Rev bump for item 1."}),
    )
    .await
    .unwrap();
    // Item 1's `resolve_target(plan_fail_peer)` calls `get_note_metadata` next; let it pass
    // under Space-wide consent, then pause on item 2's `metadata_snapshot` and narrow to `work`.
    let (arr_l1_tgt, res_l1_tgt) = reads.pause_note_metadata();
    res_l1.send(()).unwrap();
    tokio::select! {
        res = &mut lpp_pending => panic!("link_many proposal finished before item 1 target pause: {:?}", res.err()),
        arrived = arr_l1_tgt => { arrived.unwrap(); }
    }
    let (arr_l2, res_l2) = reads.pause_note_metadata();
    res_l1_tgt.send(()).unwrap();
    tokio::select! {
        res = &mut lpp_pending => panic!("link_many proposal finished before item 2 pause: {:?}", res.err()),
        arrived = arr_l2 => { arrived.unwrap(); }
    }
    lp_prop_flip.store(true, Ordering::SeqCst);
    res_l2.send(()).unwrap();
    let lpp_ok = lpp_pending
        .await
        .expect("mixed LinkMany proposal with narrowed rejected item must succeed for work items");
    assert_eq!(lpp_ok.structured_content["outcome"], "approvalRequired");
    assert!(
        !lpp_ok
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == plan_fail_peer),
        "LinkMany proposal rejected item must not retain revoked peer witness: {:?}",
        lpp_ok.egress
    );
    let lpp_env: Value = serde_json::from_str(
        lpp_ok
            .proposal()
            .expect("LinkMany proposal must include recordable envelope")
            .envelope(),
    )
    .unwrap();
    assert_eq!(
        lpp_env["action"]["action"][1]["error"],
        DomainError::ResourceNotFound.code(),
        "narrowed rejected LinkMany proposal item must collapse error code: {lpp_env:?}"
    );
}

/// 5(b2). Runs before `delete_receipts` marks the Space root as a project so
/// `edit-drift-sub2` genuinely starts with `route.project == None`: a fresh
/// `edit_note` paused after commit while `mark_project(edit_sub2)` and
/// `project_only = Some(edit_sub2)` occur concurrently must fail closed via
/// `read_note_receipt`'s `!route_allowed_in_scope(&confined, route)` guard.
async fn unmarked_root_edit_narrowing(case: &Case<'_>) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let edit_sub2 = case.folder("edit-drift-sub2").await;
    let edit_drift2_id = scoped_note(6, 15);
    case.note(
        &edit_sub2,
        edit_drift2_id.clone(),
        "edit-drift2",
        DocClass::UserDoc,
    )
    .await;
    let (po_sub2_reg, po_sub2_flip) =
        registry_with_project_only_flip(fixture, &case.local, edit_sub2.clone());
    let (arrived_ed2, resume_ed2) = reads.pause_after_note_write();
    let mut ed2_pending = Box::pin(po_sub2_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(219), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 15),
        },
        "edit_note",
        json!({"ref": edit_drift2_id, "operation": "append", "content": "FreshDrift."}),
    ));
    tokio::select! {
        res = &mut ed2_pending => panic!("fresh edit_note finished before pause: {:?}", res.err()),
        arrived = arrived_ed2 => { arrived.unwrap(); }
    }
    case.mark(&edit_sub2, "edit-drift-sub2").await;
    po_sub2_flip.store(true, Ordering::SeqCst);
    resume_ed2.send(()).unwrap();
    let (ed2_err, ed2_egress) = *ed2_pending
        .await
        .err()
        .expect("fresh edit_note on unmarked root with concurrent mark_project + narrowing must fail closed");
    assert_unknown_commit(ed2_err);
    assert!(
        ed2_egress.is_empty(),
        "fresh edit_note receipt narrowing must emit empty egress: {ed2_egress:?}"
    );
}

async fn writer_fence_and_proposal_settlement_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    listener: &TcpListener,
    work: &FolderRef,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
) -> LoopbackProvider {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let work_handle = format!("{}/work", case.slug);
    let plan_fail_peer = scoped_note(6, 2);

    // 13. `settled_corpus_writer_checked` `Ok(writer)` post-fence verification in
    // `create::execute`: when `fence_canonical_effect` narrows `writer` to `project_only = Some(work)`
    // after `prepare_links_journaled` witnessed a `peer` target, `settled_corpus_writer_checked`
    // must reject `Ok(writer)` with `ResourceNotFound` + empty egress BEFORE `create_note_at` commits.
    let (fence_reg, _, _, fence_restrict) =
        registry_with_fault_flips(fixture, &case.local, work.clone());
    fence_restrict.store(true, Ordering::SeqCst);
    let (pf_err, pf_egress) = *fence_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(229), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(6, 29),
            },
            "create_note",
            json!({
                "project": work_handle,
                "title": "PostFence Rejected Note",
                "body": "Must not commit when writer narrows away from link target.",
                "links": [{"relation": "references", "to": plan_fail_peer}],
            }),
        )
        .await
        .err()
        .expect("narrowed Ok(writer) in create_note must fail closed before commit");
    fence_restrict.store(false, Ordering::SeqCst);
    assert_eq!(pf_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        pf_egress.is_empty(),
        "narrowed Ok(writer) must roll back pre_write witnesses: {pf_egress:?}"
    );
    let listed = call(
        fixture,
        &fixture.human,
        229,
        "list_notes",
        json!({"project": work_handle}),
    )
    .await
    .unwrap();
    assert!(
        !listed.structured_content["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["title"] == "PostFence Rejected Note"),
        "rejected Ok(writer) must not commit note to canonical storage"
    );

    // 14(a). `create/proposal.rs`: batch `CreateNotes` proposal where item 0 (`Ready`)
    // witnesses `stale_prop_tgt` in `peer`, then `stale_prop_tgt` is trashed under live
    // Space-wide consent while item 1 plans: must roll back `batch_checkpoint` and emit empty
    // egress on `ResourceNotFound` (never leaking stale trashed witness).
    let stale_prop_tgt = scoped_note(6, 30);
    case.note(
        peer,
        stale_prop_tgt.clone(),
        "stale-prop-tgt",
        DocClass::UserDoc,
    )
    .await;
    let (arr_cp0, res_cp0) = reads.pause_note_metadata();
    let cp_auth = case.run(PROPOSAL);
    cp_auth.taint().mark_external_read();
    let mut cp_pending = Box::pin(case.local.registry.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(cp_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 30),
        },
        binding.clone(),
        "create_notes",
        json!({
            "project": work_handle,
            "notes": [
                {"title": "Stale Prop 0", "body": "a", "links": [{"relation": "references", "to": stale_prop_tgt}]},
                {"title": "Stale Prop 1", "body": "b", "links": [{"relation": "references", "to": plan_fail_peer}]},
            ]
        }),
    ));
    tokio::select! {
        res = &mut cp_pending => panic!("create_notes proposal finished before item 0 target pause: {:?}", res.err()),
        arrived = arr_cp0 => { arrived.unwrap(); }
    }
    let (arr_cp1, res_cp1) = reads.pause_note_metadata();
    res_cp0.send(()).unwrap();
    tokio::select! {
        res = &mut cp_pending => panic!("create_notes proposal finished before item 1 target pause: {:?}", res.err()),
        arrived = arr_cp1 => { arrived.unwrap(); }
    }
    call(
        fixture,
        &fixture.human,
        230,
        "delete_note",
        json!({"ref": stale_prop_tgt}),
    )
    .await
    .unwrap();
    res_cp1.send(()).unwrap();
    let (cp_err, cp_egress) = *cp_pending
        .await
        .err()
        .expect("batch CreateNotes proposal with trashed ready target must fail closed");
    assert_eq!(cp_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cp_egress.is_empty(),
        "failed CreateNotes ready_delta freshness must roll back batch_checkpoint: {cp_egress:?}"
    );

    // 14(b). Single `CreateNote` proposal (`batch == false`) in `work` linking to `plan_fail_peer`
    // and `work_prop_tgt` where consent narrows to `project_only = Some(work)` between link 0
    // and link 1: post-plan `verify_egress_batch_fresh` must run for single proposals and fail closed.
    let work_prop_tgt = scoped_note(6, 31);
    case.note(
        work,
        work_prop_tgt.clone(),
        "work-prop-tgt",
        DocClass::UserDoc,
    )
    .await;
    let (po_cn_reg, po_cn_flip) =
        registry_with_project_only_flip(fixture, &case.local, work.clone());
    let (arr_cn0, res_cn0) = reads.pause_note_metadata();
    let cn_auth = case.run(PROPOSAL);
    cn_auth.taint().mark_external_read();
    let mut cn_pending = Box::pin(po_cn_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(cn_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 31),
        },
        binding.clone(),
        "create_note",
        json!({
            "project": work_handle,
            "title": "Single Proposal Narrowed",
            "body": "Body",
            "links": [
                {"relation": "references", "to": plan_fail_peer},
                {"relation": "references", "to": work_prop_tgt},
            ],
        }),
    ));
    tokio::select! {
        res = &mut cn_pending => panic!("single create_note proposal finished before link 0 pause: {:?}", res.err()),
        arrived = arr_cn0 => { arrived.unwrap(); }
    }
    let (arr_cn1, res_cn1) = reads.pause_note_metadata();
    res_cn0.send(()).unwrap();
    tokio::select! {
        res = &mut cn_pending => panic!("single create_note proposal finished before link 1 pause: {:?}", res.err()),
        arrived = arr_cn1 => { arrived.unwrap(); }
    }
    po_cn_flip.store(true, Ordering::SeqCst);
    res_cn1.send(()).unwrap();
    let (cn_err, cn_egress) = *cn_pending
        .await
        .err()
        .expect("single create_note proposal narrowed after link 0 must fail closed");
    assert_eq!(cn_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cn_egress.is_empty(),
        "narrowed single create_note proposal must emit empty egress: {cn_egress:?}"
    );

    // 15. `create.rs` `committed.replayed && !checked_before`: concurrent `create_note` replay
    // on a write-locked folder must preserve `DomainError::SpaceReadOnly` (not collapse it to
    // `ResourceNotFound` via `call.collapse_hidden`).
    let lock_replay_sub = case.folder("work/lock-replay-sub").await;
    let (arr_lr, res_lr) = reads.pause_before_note_write();
    let lr_args = json!({
        "project": work_handle,
        "path": "lock-replay-sub",
        "title": "Locked Replay Note",
        "body": "Body",
    });
    let mut lr_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(232), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 32),
        },
        "create_note",
        lr_args.clone(),
    ));
    tokio::select! {
        res = &mut lr_pending => panic!("locked create_note finished before pause: {:?}", res.err()),
        arrived = arr_lr => { arrived.unwrap(); }
    }
    // Commit the same request key concurrently while call 1 is paused before `create_note_at`
    // (`checked_before == false`), then write-lock the folder so call 1 replays `committed.replayed == true`
    // and hits `verify_note_replay_write` -> `SpaceReadOnly`.
    case.local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(232), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(6, 32),
            },
            "create_note",
            lr_args,
        )
        .await
        .unwrap();
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), lock_replay_sub.folder_id.clone(), true)
        .await
        .unwrap();
    res_lr.send(()).unwrap();
    let (lr_err, lr_egress) = *lr_pending
        .await
        .err()
        .expect("concurrent locked create_note replay must fail with SpaceReadOnly");
    assert_eq!(
        lr_err,
        PortError::Domain(DomainError::SpaceReadOnly),
        "verify_note_replay_write SpaceReadOnly must not collapse to ResourceNotFound"
    );
    assert!(
        lr_egress.notes.iter().any(|w| {
            w.reference.space_id == work.space_id
                && w.project.as_ref() == Some(&work.folder_id)
                && w.class == DocClass::UserDoc
        }),
        "replay SpaceReadOnly must retain its note egress witness instead of rolling back: {lr_egress:?}"
    );
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), lock_replay_sub.folder_id.clone(), false)
        .await
        .unwrap();

    // 16. `create_many` tentative-plan replay all-failed revocation rollback: when attempt 1
    // journals tentative `create_project` and fails transiently before commit, attempt 2 replays
    // `create_project` (`call.has_committed() == true`, `has_real_commit() == false`). If all
    // items fail (`PathConflict`) and consent narrows away from `work` during `failed_items`'s
    // async metadata batch, `create_many` must roll back `pre_commit` (empty egress +
    // `ResourceNotFound`) instead of returning `Ok` with revoked `FolderEgressWitness(work)`.
    let dup_sub = case.folder("work/tent-replay-dup").await;
    case.note(
        &dup_sub,
        scoped_note(6, 33),
        "existing-dup",
        DocClass::UserDoc,
    )
    .await;
    let (po_cm_reg, po_cm_flip) =
        registry_with_project_only_flip(fixture, &case.local, peer.clone());
    let cm_args = json!({
        "project": work_handle,
        "notes": [{
            "path": "tent-replay-dup",
            "title": "Existing Dup",
            "body": "Collides",
            "links": [{"relation": "references", "to": plan_fail_peer}],
        }]
    });
    reads.fail_nth_create_note_not_committed(1);
    let _ = po_cm_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(233), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(6, 33),
            },
            "create_notes",
            cm_args.clone(),
        )
        .await
        .err()
        .expect("attempt 1 must fail transiently after journaling create_project");
    let (arr_cmb, res_cmb) = reads.pause_note_metadata_batch();
    let mut cmb_pending = Box::pin(po_cm_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(233), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 33),
        },
        "create_notes",
        cm_args,
    ));
    tokio::select! {
        res = &mut cmb_pending => panic!("create_notes tentative replay finished before metadata batch pause: {:?}", res.err()),
        arrived = arr_cmb => { arrived.unwrap(); }
    }
    po_cm_flip.store(true, Ordering::SeqCst);
    res_cmb.send(()).unwrap();
    let (cmb_err, cmb_egress) = *cmb_pending
        .await
        .err()
        .expect("tentative-plan replay create_many narrowed away from work must fail closed");
    assert_eq!(cmb_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cmb_egress.is_empty(),
        "tentative-plan replay create_many revocation must roll back FolderEgressWitness(work): {cmb_egress:?}"
    );

    // 17. `note_tools::rename`: non-`Move` project drift witnessed `space_metadata` in
    // `route_inner`; if the note moves back to `work` and consent narrows to `project_only = Some(work)`
    // before `receipt_result`, `rename_note` must propagate `SpaceWitness::ProjectDrift` and fail closed
    // instead of returning `Ok` with unconsented `space_metadata`.
    let ren_drift_id = scoped_note(6, 34);
    case.note(work, ren_drift_id.clone(), "ren-drift", DocClass::UserDoc)
        .await;
    let ren_args = json!({"ref": ren_drift_id, "title": "Renamed Drift"});
    case.local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(234), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(6, 34),
            },
            "rename_note",
            ren_args.clone(),
        )
        .await
        .unwrap();
    case.move_to(&ren_drift_id, peer, "renamed-drift").await;
    let (po_ren_reg, po_ren_flip) =
        registry_with_project_only_flip(fixture, &case.local, work.clone());
    let (arr_ren, res_ren) = reads.pause_after_note_write();
    let mut ren_pending = Box::pin(po_ren_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(234), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 34),
        },
        "rename_note",
        ren_args,
    ));
    tokio::select! {
        res = &mut ren_pending => panic!("rename_note replay finished before after_note_write pause: {:?}", res.err()),
        arrived = arr_ren => { arrived.unwrap(); }
    }
    case.move_to(&ren_drift_id, work, "renamed-drift").await;
    po_ren_flip.store(true, Ordering::SeqCst);
    res_ren.send(()).unwrap();
    let (ren_err, ren_egress) = *ren_pending
        .await
        .err()
        .expect("rename_note replay with probed space_metadata narrowed to work must fail closed");
    assert_eq!(ren_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        ren_egress.is_empty(),
        "narrowed rename_note replay must not leak space_metadata: {ren_egress:?}"
    );

    // 18. `read_tools/directory.rs`: initial `list_notes(project: work, path: sub)` where
    // `needs_space_wide == false`: if `sub` is marked as a nested project AND consent narrows to
    // `project_only = Some(work)` right before `folder_metadata`, `folder_metadata` sees
    // `CursorStale` under stale Space-wide scope, `witness_cursor_error` sees `folder_visible == false`,
    // and `directory.rs` must enforce `admit_space_root_witness` -> `ResourceNotFound` + empty egress
    // instead of leaking `CursorStale` + `FolderEgressWitness(work)`.
    let cursor_sub = case.folder("work/cursor-narrow-sub").await;
    let fd_catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let (res_fd_rx, res_fd) = fd_catalog.pause_folder_disclosure(cursor_sub.clone());
    let fd_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fd_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: fd_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let fd_reg = ToolRegistry::new(
        fd_control,
        fd_catalog,
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let mut fd_pending = Box::pin(fd_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(235), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(6, 35),
        },
        "list_notes",
        json!({"project": work_handle, "path": "cursor-narrow-sub"}),
    ));
    tokio::select! {
        res = &mut fd_pending => panic!("list_notes cursor_sub finished before disclosure pause: {:?}", res.err()),
        arrived = res_fd_rx => { arrived.unwrap(); }
    }
    case.mark(&cursor_sub, "cursor-narrow-sub").await;
    fd_active.store(true, Ordering::SeqCst);
    res_fd.send(()).unwrap();
    let (fd_err, fd_egress) = *fd_pending
        .await
        .err()
        .expect("narrowed folder_metadata CursorStale must fail closed with ResourceNotFound");
    assert_eq!(fd_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        fd_egress.is_empty(),
        "narrowed folder_metadata CursorStale must emit empty egress: {fd_egress:?}"
    );

    // 19(a). `note_tools/create/proposal.rs`: batch `create_notes` targeting a consented foreign
    // Space (`shared/cp-work`) where item 0 is `Ready` and item 1 links to an active foreign
    // `Skill` note before failing on a missing second link must retain `skill_spaces(shared)`
    // after deferred foreign-skill normalization at the batch cut.
    let shared_space = fixture
        .canonical
        .read_space(&shared.scope().space_id)
        .await
        .unwrap();
    let shared_work_handle = format!("{}/cp-work", shared_space.slug);
    let foreign_skill_created = call(
        fixture,
        &fixture.human,
        103,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "project", "project": shared_work_handle},
            "name": "foreign-create-proposal-skill",
            "instructions": "Skill referenced by a rejected foreign create_notes draft."
        }),
    )
    .await
    .unwrap();
    let foreign_skill_id = NoteId::parse(
        foreign_skill_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let foreign_local = loopback_provider(fixture, &fixture.human, listener, 190, true).await;
    for (tag, target) in [
        (
            192,
            ProviderAttachmentTarget::Personal {
                owner: fixture.human.auth().principal().clone(),
                space: case.scope.scope().space_id.clone(),
            },
        ),
        (
            194,
            ProviderAttachmentTarget::Space(case.scope.scope().space_id.clone()),
        ),
        (
            196,
            ProviderAttachmentTarget::Space(shared.scope().space_id.clone()),
        ),
        (
            198,
            ProviderAttachmentTarget::Personal {
                owner: fixture.human.auth().principal().clone(),
                space: shared.scope().space_id.clone(),
            },
        ),
    ] {
        approve_disclosure(
            fixture,
            &fixture.human,
            &foreign_local,
            tag,
            target,
            [DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory].into(),
        )
        .await;
    }
    let fcn_auth = case.run(PROPOSAL);
    fcn_auth.taint().mark_external_read();
    let fcn_res = foreign_local
        .registry
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(fcn_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_local.resource.id.clone(),
                    model: foreign_local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(7, 1),
            },
            binding.clone(),
            "create_notes",
            json!({
                "project": shared_work_handle,
                "notes": [
                    {"title": "Foreign Ready Note", "body": "Ready item."},
                    {
                        "title": "Foreign Rejected Skill Link",
                        "body": "Rejected item.",
                        "links": [
                            {"relation": "references", "to": foreign_skill_id},
                            {"relation": "references", "to": scoped_note(7, 99)},
                        ],
                    },
                ],
            }),
        )
        .await
        .expect("foreign create_notes with one Ready and one Invalid item must propose");
    assert_eq!(
        fcn_res.structured_content["outcome"],
        json!("approvalRequired")
    );
    assert!(
        fcn_res
            .egress
            .skill_spaces
            .contains(&shared.scope().space_id),
        "rejected foreign Skill link in create_notes proposal must record skill_spaces: {:?}",
        fcn_res.egress
    );

    // 19(b). `note_tools/create/proposal.rs`: `record_folder_origin(&place.project.reference)`
    // must run BEFORE `verify_egress_batch_fresh`, so narrowing consent to `peer` while
    // `catalog.disclosure(work)` is paused fails closed with `ResourceNotFound` + empty egress.
    let cn_fd_catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let (cn_fd_rx, cn_fd_release) = cn_fd_catalog.pause_folder_disclosure(work.clone());
    let cn_fd_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cn_fd_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: cn_fd_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let cn_fd_reg = ToolRegistry::new(
        cn_fd_control,
        cn_fd_catalog,
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let cn_fd_auth = case.run(PROPOSAL);
    cn_fd_auth.taint().mark_external_read();
    let mut cn_fd_pending = Box::pin(cn_fd_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(cn_fd_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 2),
        },
        binding.clone(),
        "create_note",
        json!({
            "project": work_handle,
            "title": "PostCut Folder Disclosure Narrowed",
            "body": "Must fail closed when narrowed during project folder origin disclosure.",
        }),
    ));
    tokio::select! {
        res = &mut cn_fd_pending => panic!("create_note proposal finished before disclosure pause: {:?}", res.err()),
        arrived = cn_fd_rx => { arrived.unwrap(); }
    }
    cn_fd_active.store(true, Ordering::SeqCst);
    cn_fd_release.send(()).unwrap();
    let (cn_fd_err, cn_fd_egress) = *cn_fd_pending
        .await
        .err()
        .expect("create_note proposal narrowed during folder origin disclosure must fail closed");
    assert_eq!(cn_fd_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cn_fd_egress.is_empty(),
        "narrowed create_note proposal must emit empty egress: {cn_fd_egress:?}"
    );

    // 20. `corpus.rs` + `organize/links.rs`: in `link_many`, when item 0 (`work`) commits and
    // item 1 (`work/lm-preload-sub -> trashed peer target`) fails `SpaceReadOnly` and
    // `preload_hidden_note_containers` runs under Space-wide consent before narrowing to
    // `project_only = Some(work)` at post-preload re-confinement, preloading must NOT leak
    // `FolderEgressWitness(peer)` into `call.egress`.
    let lm_ok_src = scoped_note(7, 3);
    let lm_ok_tgt = scoped_note(7, 4);
    let lm_fail_sub = case.folder("work/lm-preload-sub").await;
    let lm_fail_src = scoped_note(7, 5);
    let lm_trash_peer_tgt = scoped_note(7, 6);
    case.note(
        work,
        lm_ok_src.clone(),
        "lm-preload-ok-src",
        DocClass::UserDoc,
    )
    .await;
    case.note(
        work,
        lm_ok_tgt.clone(),
        "lm-preload-ok-tgt",
        DocClass::UserDoc,
    )
    .await;
    case.note(
        &lm_fail_sub,
        lm_fail_src.clone(),
        "lm-preload-fail-src",
        DocClass::UserDoc,
    )
    .await;
    case.note(
        peer,
        lm_trash_peer_tgt.clone(),
        "lm-preload-trash-peer-tgt",
        DocClass::UserDoc,
    )
    .await;
    let lm_pre_catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        vec![peer.clone()],
    ));
    let lm_pre_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(100),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let lm_pre_reg = ToolRegistry::new(
        lm_pre_control.clone(),
        lm_pre_catalog.clone(),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let lm_args = json!({
        "links": [
            {"from": lm_ok_src, "relation": "references", "to": lm_ok_tgt},
            {"from": lm_fail_src, "relation": "references", "to": lm_trash_peer_tgt},
        ]
    });
    // Attempt 1 journals both link routes and fails transiently before commit so Attempt 2 runs
    // straight through `hydrate_journaled` (4 metadata reads) into `engine.link_many`.
    fixture.projections.fail_nth_link_many_not_committed(1);
    let _ = lm_pre_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(238), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(7, 3),
            },
            "link_many",
            lm_args.clone(),
        )
        .await
        .err()
        .expect("attempt 1 must fail transiently before commit");
    let (arr_lm, res_lm) = reads.pause_note_metadata();
    let mut lm_pre_pending = Box::pin(lm_pre_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(238), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 3),
        },
        "link_many",
        lm_args,
    ));
    // Advance past item 0's target (`lm_ok_tgt`), pausing on item 1's target
    // (`lm_trash_peer_tgt`) inside `hydrate_journaled` after `authorize_source(lm_fail_src)`.
    tokio::select! {
        res = &mut lm_pre_pending => panic!("link_many finished early at metadata step 0: {:?}", res.err()),
        arrived = arr_lm => { arrived.unwrap(); }
    }
    let (arr_lm1, res_lm1) = reads.pause_note_metadata();
    res_lm.send(()).unwrap();
    tokio::select! {
        res = &mut lm_pre_pending => panic!("link_many finished early at metadata step 1: {:?}", res.err()),
        arrived = arr_lm1 => { arrived.unwrap(); }
    }
    // Lock `lm_fail_sub` after `authorize_source` already passed so `engine.link_many` commits
    // item 0 and returns `SpaceReadOnly` for item 1, advance past `render_batch`'s two metadata
    // batches (`settle_committed_stable_targets` and `exact_metas`), and pause `active_failed`'s
    // `fetch_live_note_metadata_chunked` batch.
    case.set_lock(&lm_fail_sub, true).await;
    let (arr_rb1, res_rb1) = reads.pause_note_metadata_batch();
    res_lm1.send(()).unwrap();
    tokio::select! {
        res = &mut lm_pre_pending => panic!("link_many finished before render_batch batch 0: {:?}", res.err()),
        arrived = arr_rb1 => { arrived.unwrap(); }
    }
    let (arr_rb2, res_rb2) = reads.pause_note_metadata_batch();
    res_rb1.send(()).unwrap();
    tokio::select! {
        res = &mut lm_pre_pending => panic!("link_many finished before render_batch batch 1: {:?}", res.err()),
        arrived = arr_rb2 => { arrived.unwrap(); }
    }
    let (arr_lmp_meta, res_lmp_meta) = reads.pause_note_metadata_batch();
    res_rb2.send(()).unwrap();
    tokio::select! {
        res = &mut lm_pre_pending => panic!("link_many finished before active_failed batch pause: {:?}", res.err()),
        arrived = arr_lmp_meta => { arrived.unwrap(); }
    }
    // Trash `lm_trash_peer_tgt` before `fetch_live_note_metadata_chunked` runs so `active_failed`
    // invokes `preload_hidden_note_containers` under Space-wide `pc` (`select_calls == 99 < 100`),
    // then narrows to `work` at post-preload re-confinement (`select_calls == 100 >= 100`).
    call(
        fixture,
        &fixture.human,
        117,
        "delete_note",
        json!({"ref": lm_trash_peer_tgt}),
    )
    .await
    .unwrap();
    lm_pre_catalog.batch_reads.store(0, Ordering::SeqCst);
    lm_pre_control.select_calls.store(99, Ordering::SeqCst);
    res_lmp_meta.send(()).unwrap();
    let lm_pre_res = lm_pre_pending.await.expect(
        "link_many with item 0 committed in work must succeed while collapsing narrowed item 1",
    );
    case.set_lock(&lm_fail_sub, false).await;
    let lm_pre_items = lm_pre_res.structured_content["results"].as_array().unwrap();
    assert_eq!(lm_pre_items[0]["ok"], json!(true));
    assert_eq!(lm_pre_items[1]["ok"], json!(false));
    assert_eq!(lm_pre_items[1]["error"], json!("resource_not_found"));
    assert!(
        lm_pre_catalog.batch_reads.load(Ordering::SeqCst) >= 1,
        "preload_hidden_note_containers must actually execute before post-preload narrowing"
    );
    assert!(
        !lm_pre_res
            .egress
            .folders
            .iter()
            .any(|w| w.reference.folder_id == peer.folder_id),
        "narrowed active_failed item must not leak peer folder witness from preload: {:?}",
        lm_pre_res.egress
    );

    // 21(a1). `note_tools/proposal.rs::observe_note_for_proposal`: mid-read narrowing to `peer`
    // during `snapshot` on a valid `edit_note` proposal in `work` must abort before
    // `preview_proposal` performs a second `get_note` read (`get_note_calls` increases by 1).
    let obs_id = scoped_note(7, 7);
    case.note(
        work,
        obs_id.clone(),
        "obs-prop-rev-conflict",
        DocClass::UserDoc,
    )
    .await;
    let (po_obs_reg, po_obs_flip) =
        registry_with_project_only_flip(fixture, &case.local, peer.clone());
    let before_obs_reads = reads.get_note_calls.load(Ordering::Relaxed);
    let (arr_obs, res_obs) = reads.pause_note_read();
    let obs_auth = case.run(PROPOSAL);
    obs_auth.taint().mark_external_read();
    let mut obs_pending = Box::pin(po_obs_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(obs_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 4),
        },
        binding.clone(),
        "edit_note",
        json!({
            "ref": obs_id,
            "operation": "append",
            "content": "Valid edit narrowed mid-observe.",
        }),
    ));
    tokio::select! {
        res = &mut obs_pending => panic!("edit_note proposal finished before observe snapshot pause: {:?}", res.err()),
        arrived = arr_obs => { arrived.unwrap(); }
    }
    po_obs_flip.store(true, Ordering::SeqCst);
    res_obs.send(()).unwrap();
    let (obs_err, obs_egress) = *obs_pending
        .await
        .err()
        .expect("narrowed observe_note_for_proposal must fail closed");
    assert_eq!(obs_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        obs_egress.is_empty(),
        "narrowed observe_note_for_proposal must emit empty egress: {obs_egress:?}"
    );
    assert_eq!(
        reads.get_note_calls.load(Ordering::Relaxed) - before_obs_reads,
        1,
        "observe_note_for_proposal must abort before preview_proposal issues a second get_note"
    );

    // 21(a2). `proposals.rs::prepare` + `settle_rejected_error_egress`:
    // a foreign `SpaceReadOnly` (`commits_on_error`, non-hidden) on a write-locked foreign project
    // whose foreign Space consent is revoked while `witness_folder_readonly_in_writable_space`
    // reads folder disclosure must collapse to `ResourceNotFound` with empty egress instead of
    // leaking `SpaceReadOnly` and revoked foreign witnesses.
    let shared_cp_work = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(3, 1),
    };
    fixture
        .canonical
        .set_folder_write_lock(shared.clone(), shared_cp_work.folder_id.clone(), true)
        .await
        .unwrap();
    let ro_prop_catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let (ro_prop_rx, ro_prop_release) =
        ro_prop_catalog.pause_folder_disclosure(shared_cp_work.clone());
    let ro_prop_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ro_prop_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_local.provider.clone())),
        project_only: peer.clone(),
        active: ro_prop_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let ro_prop_reg = ToolRegistry::new(
        ro_prop_control,
        ro_prop_catalog,
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let ro_prop_auth = case.run(PROPOSAL);
    ro_prop_auth.taint().mark_external_read();
    let mut ro_prop_pending = Box::pin(ro_prop_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(ro_prop_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: foreign_local.resource.id.clone(),
                model: foreign_local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 10),
        },
        binding.clone(),
        "remember_about_project",
        json!({
            "project": shared_work_handle,
            "observation": "Foreign SpaceReadOnly narrowed mid-witness.",
        }),
    ));
    tokio::select! {
        res = &mut ro_prop_pending => panic!("remember_about_project foreign SpaceReadOnly finished before disclosure pause: {:?}", res.err()),
        arrived = ro_prop_rx => { arrived.unwrap(); }
    }
    ro_prop_active.store(true, Ordering::SeqCst);
    ro_prop_release.send(()).unwrap();
    let (ro_prop_err, ro_prop_egress) = *ro_prop_pending
        .await
        .err()
        .expect("revoked foreign SpaceReadOnly proposal must fail closed");
    fixture
        .canonical
        .set_folder_write_lock(shared.clone(), shared_cp_work.folder_id.clone(), false)
        .await
        .unwrap();
    assert_eq!(
        ro_prop_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        ro_prop_egress.is_empty(),
        "revoked foreign SpaceReadOnly proposal must emit empty egress: {ro_prop_egress:?}"
    );

    // 21(b). `note_tools/proposal.rs::preview_proposal`: mid-read narrowing to `peer` during the
    // second `get_note` (inside `preview_proposal`) on an `edit_note` proposal in `work` must fail
    // closed with `ResourceNotFound` and empty egress.
    let (po_prev_reg, po_prev_flip) =
        registry_with_project_only_flip(fixture, &case.local, peer.clone());
    let (arr_prev1, res_prev1) = reads.pause_note_read();
    let prev_auth = case.run(PROPOSAL);
    prev_auth.taint().mark_external_read();
    let mut prev_pending = Box::pin(po_prev_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(prev_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 5),
        },
        binding.clone(),
        "edit_note",
        json!({"ref": obs_id, "operation": "append", "content": "Preview narrowed."}),
    ));
    tokio::select! {
        res = &mut prev_pending => panic!("edit_note proposal finished before plan read pause: {:?}", res.err()),
        arrived = arr_prev1 => { arrived.unwrap(); }
    }
    let (arr_prev2, res_prev2) = reads.pause_note_read();
    res_prev1.send(()).unwrap();
    tokio::select! {
        res = &mut prev_pending => panic!("edit_note proposal finished before preview read pause: {:?}", res.err()),
        arrived = arr_prev2 => { arrived.unwrap(); }
    }
    po_prev_flip.store(true, Ordering::SeqCst);
    res_prev2.send(()).unwrap();
    let (prev_err, prev_egress) = *prev_pending
        .await
        .err()
        .expect("narrowed preview_proposal must fail closed");
    assert_eq!(prev_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        prev_egress.is_empty(),
        "narrowed preview_proposal must roll back pre-preview witnesses: {prev_egress:?}"
    );

    // 22. `proposals.rs`: `RememberAboutProject` proposal narrowed to `peer` while
    // `plan_memory`'s `corpus::record_folder_origin(work)` is paused must fail closed via
    // post-plan `egress_delta_live_allowed_fresh` with `ResourceNotFound` + empty egress.
    let mem_fd_catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let (mem_fd_rx, mem_fd_release) = mem_fd_catalog.pause_folder_disclosure(work.clone());
    let mem_fd_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mem_fd_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: mem_fd_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let mem_fd_reg = ToolRegistry::new(
        mem_fd_control,
        mem_fd_catalog,
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let mem_fd_auth = case.run(PROPOSAL);
    mem_fd_auth.taint().mark_external_read();
    let mut mem_fd_pending = Box::pin(mem_fd_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(mem_fd_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 6),
        },
        binding.clone(),
        "remember_about_project",
        json!({"project": work_handle, "observation": "Memory narrowed mid-disclosure."}),
    ));
    tokio::select! {
        res = &mut mem_fd_pending => panic!("remember_about_project finished before disclosure pause: {:?}", res.err()),
        arrived = mem_fd_rx => { arrived.unwrap(); }
    }
    mem_fd_active.store(true, Ordering::SeqCst);
    mem_fd_release.send(()).unwrap();
    let (mem_fd_err, mem_fd_egress) = *mem_fd_pending
        .await
        .err()
        .expect("remember_about_project narrowed during folder disclosure must fail closed");
    assert_eq!(mem_fd_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        mem_fd_egress.is_empty(),
        "narrowed remember_about_project must emit empty egress: {mem_fd_egress:?}"
    );

    // 23. `organize/links.rs`: `link_many` post-fence `Ok(writer)` verification must reject an
    // item planned while `lm_pf_src` was in `peer` (stable target, so `observe_rev == false` and
    // `expected_revision == None`) BEFORE calling `engine.link_many` even when `lm_pf_src` moved
    // into `work` before the fence narrowed `writer` to `project_only = Some(work)` (canonical
    // write would otherwise succeed).
    let lm_pf_src = scoped_note(7, 8);
    let lm_pf_work = scoped_note(7, 9);
    case.note(
        peer,
        lm_pf_src.clone(),
        "lm-post-fence-src",
        DocClass::UserDoc,
    )
    .await;
    case.note(
        work,
        lm_pf_work.clone(),
        "lm-post-fence-work",
        DocClass::UserDoc,
    )
    .await;
    let (lm_pf_reg, _, _, lm_pf_restrict) =
        registry_with_fault_flips(fixture, &case.local, work.clone());
    let (lm_arr1, lm_rel1) = reads.pause_note_metadata();
    let mut lm_pf_pending = Box::pin(lm_pf_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(244), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 7),
        },
        "link_many",
        json!({
            "links": [
                {"from": lm_pf_src, "relation": "references", "to": lm_pf_work},
                {"from": lm_pf_work, "relation": "references", "toTitle": "Later Work"}
            ]
        }),
    ));
    tokio::select! {
        res = &mut lm_pf_pending => panic!("link_many finished before item 0 metadata pause: {:?}", res.err()),
        arrived = lm_arr1 => { arrived.unwrap(); }
    }
    let (lm_arr2, lm_rel2) = reads.pause_note_metadata();
    lm_rel1.send(()).unwrap();
    tokio::select! {
        res = &mut lm_pf_pending => panic!("link_many finished before item 1 metadata pause: {:?}", res.err()),
        arrived = lm_arr2 => { arrived.unwrap(); }
    }
    case.move_to(&lm_pf_src, work, "lm-post-fence-src").await;
    let lm_pf_before = call(
        fixture,
        &fixture.human,
        129,
        "get_note",
        json!({"ref": lm_pf_src}),
    )
    .await
    .unwrap()
    .structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    lm_pf_restrict.store(true, Ordering::SeqCst);
    lm_rel2.send(()).unwrap();
    let lm_pf_res = lm_pf_pending
        .await
        .expect("link_many with narrowed Ok(writer) returns batch result with collapsed item 0");
    lm_pf_restrict.store(false, Ordering::SeqCst);
    let lm_pf_items = lm_pf_res.structured_content["results"].as_array().unwrap();
    assert_eq!(lm_pf_items.len(), 2);
    assert_eq!(lm_pf_items[0]["ok"], json!(false));
    assert_eq!(lm_pf_items[0]["error"], json!("resource_not_found"));
    assert_eq!(lm_pf_items[1]["ok"], json!(true));
    assert!(
        !lm_pf_res
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == lm_pf_src)
            && !lm_pf_res
                .egress
                .folders
                .iter()
                .any(|w| w.reference.folder_id == peer.folder_id),
        "narrowed Ok(writer) in link_many must not leak peer witnesses: {:?}",
        lm_pf_res.egress
    );
    let lm_pf_after = call(
        fixture,
        &fixture.human,
        130,
        "get_note",
        json!({"ref": lm_pf_src}),
    )
    .await
    .unwrap()
    .structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        lm_pf_after, lm_pf_before,
        "rejected Ok(writer) in link_many must not commit canonical link even after source moved into work"
    );

    // 24(a). `read_tools/directory.rs`: continuation `list_notes` hitting `page` `CursorStale`
    // (trashed cover note, so `stale_cover == None`) AFTER `list_child_folders` succeeded
    // (`stale_child_cursor == false`) when the subfolder is concurrently marked as a nested
    // project AND consent narrows to `project_only = Some(work)` during `folder_page`'s
    // `pause_note_metadata()` must enforce `!folder_visible` -> `admit_space_root_witness` ->
    // `ResourceNotFound` + empty egress.
    let page_cov_dir = case.folder("work/page-cover-narrow").await;
    for sub in ["a", "b"] {
        let _ = case.folder(&format!("work/page-cover-narrow/{sub}")).await;
    }
    let page_cov = call(
        fixture,
        &fixture.human,
        133,
        "create_note",
        json!({
            "project": work_handle,
            "path": "page-cover-narrow",
            "body": "# Page Cover V1\n",
            "folderPage": true,
        }),
    )
    .await
    .unwrap();
    let page_cov_id =
        NoteId::parse(page_cov.structured_content["noteId"].as_str().unwrap()).unwrap();
    let (po_cov_reg, po_cov_flip) =
        registry_with_project_only_flip(fixture, &case.local, work.clone());
    let cov_p1 = po_cov_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(245), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(7, 8),
            },
            "list_notes",
            json!({"project": work_handle, "path": "page-cover-narrow", "limit": 1}),
        )
        .await
        .unwrap();
    assert!(
        cov_p1.structured_content["nextCursor"].is_string(),
        "page 1 must emit continuation cursor: {:?}",
        cov_p1.structured_content
    );
    let (entered_cov, resume_cov) = reads.pause_note_metadata();
    let mut cov_pending = Box::pin(po_cov_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(245), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 9),
        },
        "list_notes",
        json!({
            "project": work_handle,
            "path": "page-cover-narrow",
            "limit": 1,
            "cursor": cov_p1.structured_content["nextCursor"],
        }),
    ));
    tokio::select! {
        res = &mut cov_pending => panic!("list_notes page 2 finished before folder_page metadata pause: {:?}", res.err()),
        arrived = entered_cov => { arrived.unwrap(); }
    }
    let mut del_cov_cmd = mutation(
        &case.scope,
        DeleteNote {
            note: page_cov_id.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    del_cov_cmd.identity.key = scoped_key(9, 1);
    fixture
        .canonical
        .delete_note(case.scope.clone(), del_cov_cmd)
        .await
        .unwrap();
    case.mark(&page_cov_dir, "page-cover-narrow").await;
    po_cov_flip.store(true, Ordering::SeqCst);
    resume_cov.send(()).unwrap();
    let (cov_err, cov_egress) = *cov_pending
        .await
        .err()
        .expect("narrowed page CursorStale with trashed cover must fail closed");
    assert_eq!(cov_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cov_egress.is_empty(),
        "narrowed page CursorStale must not leak stale cover witness: {cov_egress:?}"
    );

    // 24(b). `read_tools/directory.rs`: continuation `list_notes` hitting `page` `CursorStale`
    // (`stale_cover = Some(..)`, `folder_visible == true`, `stale_child_cursor == false`) when
    // `DocClass::UserDoc` consent is revoked during `witness_cursor_error`'s folder disclosure
    // must fail closed via live `stale_cover` re-read with `ResourceNotFound` + empty egress.
    let page_cov_dir2 = case.folder("work/page-cover-drift").await;
    for sub in ["a", "b"] {
        let _ = case.folder(&format!("work/page-cover-drift/{sub}")).await;
    }
    let page_cov2 = call(
        fixture,
        &fixture.human,
        135,
        "create_note",
        json!({
            "project": work_handle,
            "path": "page-cover-drift",
            "body": "# Drift Cover V1\n",
            "folderPage": true,
        }),
    )
    .await
    .unwrap();
    let page_cov2_id =
        NoteId::parse(page_cov2.structured_content["noteId"].as_str().unwrap()).unwrap();
    let cov2_catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let cov2_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((100, DocClass::UserDoc)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let cov2_reg = ToolRegistry::new(
        cov2_control.clone(),
        cov2_catalog.clone(),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let cov2_p1 = cov2_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(246), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(7, 11),
            },
            "list_notes",
            json!({"project": work_handle, "path": "page-cover-drift", "limit": 1}),
        )
        .await
        .unwrap();
    call(
        fixture,
        &fixture.human,
        136,
        "edit_note",
        json!({
            "ref": page_cov2_id,
            "fields": {"title": "Drift Cover V2"},
            "versionToken": page_cov2.structured_content["versionToken"],
        }),
    )
    .await
    .unwrap();
    let (cov2_rx, cov2_release) = cov2_catalog.pause_folder_disclosure(page_cov_dir2.clone());
    let mut cov2_pending = Box::pin(cov2_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(246), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(7, 12),
        },
        "list_notes",
        json!({
            "project": work_handle,
            "path": "page-cover-drift",
            "limit": 1,
            "cursor": cov2_p1.structured_content["nextCursor"],
        }),
    ));
    // Release the initial `folder_metadata` disclosure, then pause the second disclosure inside
    // `witness_cursor_error` after `folder_page` has returned `CursorStale` with `stale_cover`.
    tokio::select! {
        res = &mut cov2_pending => panic!("list_notes drift cover finished before folder_metadata pause: {:?}", res.err()),
        arrived = cov2_rx => { arrived.unwrap(); }
    }
    let (cov2_rx2, cov2_release2) = cov2_catalog.pause_folder_disclosure(page_cov_dir2.clone());
    cov2_release.send(()).unwrap();
    tokio::select! {
        res = &mut cov2_pending => panic!("list_notes drift cover finished before witness_cursor_error pause: {:?}", res.err()),
        arrived = cov2_rx2 => { arrived.unwrap(); }
    }
    cov2_control.select_calls.store(100, Ordering::SeqCst);
    cov2_release2.send(()).unwrap();
    let (cov2_err, cov2_egress) = *cov2_pending
        .await
        .err()
        .expect("revoked UserDoc during stale_cover re-read must fail closed");
    assert_eq!(cov2_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cov2_egress.is_empty(),
        "revoked UserDoc during stale_cover re-read must emit empty egress: {cov2_egress:?}"
    );
    foreign_local
}

#[allow(clippy::too_many_lines)]
async fn batch_link_and_confinement_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    foreign_prov: &LoopbackProvider,
    work: &FolderRef,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
) -> EngineAuthContext {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let work_handle = format!("{}/work", case.slug);
    let peer_handle = format!("{}/peer", case.slug);
    let plan_fail_peer = scoped_note(6, 2);
    let shared_space = fixture
        .canonical
        .read_space(&shared.scope().space_id)
        .await
        .unwrap();

    // 1. `note_tools/create.rs::resolve_batch_links`: upgrading an in-batch authored link on item
    // 0 alongside a cross-project link to `peer` must keep `items[0].draft.post_scope` unpinned
    // so `render_created_batch` succeeds on both the initial call and an idempotent retry.
    let batch_upgrade_args = json!({
        "project": work_handle,
        "notes": [
            {
                "title": "Batch Upgrade Source",
                "body": "Links to sibling and peer.",
                "links": [
                    {"relation": "references", "toTitle": "Batch Upgrade Sibling"},
                    {"relation": "references", "to": plan_fail_peer},
                ],
            },
            {
                "title": "Batch Upgrade Sibling",
                "body": "Sibling target in work.",
            },
        ],
    });
    let mut first_batch_ids = None;
    for attempt in 0..2 {
        let res = case
            .local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(247), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: case.local.resource.id.clone(),
                        model: case.local.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(8, 1),
                },
                "create_notes",
                batch_upgrade_args.clone(),
            )
            .await
            .unwrap_or_else(|err| {
                panic!("create_notes batch link upgrade attempt {attempt} must succeed: {err:?}")
            });
        let items = res.structured_content["results"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["ok"], json!(true));
        assert_eq!(items[1]["ok"], json!(true));
        assert!(items[0].get("linkError").is_none(), "{items:?}");
        let ids = (
            items[0]["noteId"].as_str().unwrap().to_owned(),
            items[1]["noteId"].as_str().unwrap().to_owned(),
        );
        if let Some(prev) = &first_batch_ids {
            assert_eq!(prev, &ids);
        } else {
            first_batch_ids = Some(ids);
        }
    }

    // 2. `ability_tools.rs::AbilityErrorWitnesses::finish_error`: mid-call revocation of foreign
    // Space / Skill consent during a real `ScopeMismatch` error in `list_abilities` (with
    // `err_witnesses.skill_spaces` populated for `shared`) must re-verify live consent, collapse
    // to `ResourceNotFound`, emit empty egress, and avoid committing `TAINT_EXTERNAL_SPACE`.
    let shared_cp_work = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(3, 1),
    };
    let shared_work_handle = format!("{}/cp-work", shared_space.slug);
    let ab_catalog = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let (ab_rx, ab_release) = ab_catalog.pause_folder_disclosure(shared_cp_work.clone());
    let ab_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ab_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: peer.clone(),
        active: ab_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let ab_reg = ToolRegistry::new(
        ab_control,
        ab_catalog,
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let ab_auth = case.run(248);
    let mut ab_pending = Box::pin(ab_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(ab_auth.clone(), budget()),
            target: EgressTarget::InAppProvider {
                provider: foreign_prov.resource.id.clone(),
                model: foreign_prov.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(8, 2),
        },
        "list_abilities",
        json!({"space": case.slug, "project": shared_work_handle}),
    ));
    tokio::select! {
        res = &mut ab_pending => panic!("list_abilities ScopeMismatch finished before shared_cp_work disclosure pause: {:?}", res.err()),
        arrived = ab_rx => { arrived.unwrap(); }
    }
    ab_active.store(true, Ordering::SeqCst);
    ab_release.send(()).unwrap();
    let (ab_err, ab_egress) = *ab_pending
        .await
        .err()
        .expect("revoked list_abilities ScopeMismatch must fail closed");
    assert_eq!(ab_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        ab_egress.is_empty(),
        "revoked list_abilities ScopeMismatch must emit empty egress: {ab_egress:?}"
    );
    assert!(
        !ab_auth.taint().has_external_read(),
        "rolled-back foreign ScopeMismatch must not leak TAINT_EXTERNAL_SPACE to caller_taint"
    );

    // 3. `session.rs::settle_catalog_list_error`: `get_my_projects` failing with `BudgetExceeded`
    // on a foreign Space whose consent is revoked before error settlement must collapse to
    // `ResourceNotFound` without leaking `space_projects(shared)`.
    let sess_auth = case.run(249);
    let flip_at = sess_auth
        .spaces()
        .keys()
        .filter(|id| !sess_auth.is_instance_space(id) && *id <= &shared.scope().space_id)
        .count();
    let sess_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(flip_at),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let sess_reg = ToolRegistry::new(
        sess_control,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::SpaceBudget(shared.scope().space_id.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (sess_err, sess_egress) = *sess_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(sess_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(8, 3),
            },
            "get_my_projects",
            json!({}),
        )
        .await
        .err()
        .expect("revoked foreign get_my_projects BudgetExceeded must fail closed");
    assert_eq!(sess_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        !sess_egress
            .space_projects
            .contains(&shared.scope().space_id),
        "revoked foreign get_my_projects must not leak space_projects(shared): {sess_egress:?}"
    );

    // 4. `read_tools/directory.rs`: `foreign_cursor_incarnation` must re-verify live foreign Space
    // consent before returning `HistoryIncarnationMismatch` and collapse to `ResourceNotFound`
    // with empty egress when consent was revoked.
    let mut stale_space_identity = identity(fixture, &fixture.human, 188).await;
    stale_space_identity.key = scoped_key(8, 99);
    let stale_history = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: stale_space_identity,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0x88; 16]),
                    kind: notarium_core::auth::SpaceKind::Shared,
                    name: "Stale Cursor Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value
        .history;
    let stale_foreign = owner(&fixture.control, stale_history).await;
    let stale_foreign_id = stale_foreign.scope().space_id.clone();
    let stale_foreign_space = fixture
        .canonical
        .read_space(&stale_foreign_id)
        .await
        .unwrap();
    let stale_human = AccountContext::new(stale_foreign.auth().clone(), budget());
    let stale_proj_ref = fixture
        .canonical
        .ensure_folder_path(
            stale_foreign.clone(),
            mutation(
                &stale_foreign,
                EnsureFolderPath {
                    base: None,
                    path: "sf-proj".into(),
                },
            ),
        )
        .await
        .unwrap()
        .folder;
    let mark_cmd = change(
        &fixture.canonical,
        &stale_foreign,
        &stale_proj_ref,
        MarkProject {
            folder: stale_proj_ref.folder_id.clone(),
            project_slug: "sf-proj".into(),
            display_name: None,
        },
    )
    .await;
    fixture
        .canonical
        .mark_project(stale_foreign.clone(), mark_cmd)
        .await
        .unwrap();
    for (idx, slug) in [(1u8, "sf-note-a"), (2u8, "sf-note-b")] {
        fixture
            .canonical
            .create_note_at(
                stale_foreign.clone(),
                mutation(
                    &stale_foreign,
                    CreateNoteAt {
                        note: scoped_note(8, 20 + idx),
                        destination: NoteDestination::Existing(Some(
                            stale_proj_ref.folder_id.clone(),
                        )),
                        slug: slug.into(),
                        class: DocClass::UserDoc,
                        carrier: format!("# {slug}\n\nBody.\n"),
                        folder_page: false,
                    },
                ),
            )
            .await
            .unwrap();
    }
    let stale_projections = Arc::new(engine::ProjectionFixtures::default());
    stale_projections.install(engine::ProjectionFixture {
        view_owner: notarium_core::model::NoteRef {
            space_id: stale_foreign_id.clone(),
            note_id: scoped_note(8, 21),
        },
        notes: vec![scoped_note(8, 21), scoped_note(8, 22)],
    });
    let stale_proj_handle = format!("{}/sf-proj", stale_foreign_space.slug);
    for (slot, target) in [
        (
            90u8,
            ProviderAttachmentTarget::Space(stale_foreign_id.clone()),
        ),
        (
            92u8,
            ProviderAttachmentTarget::Personal {
                owner: stale_human.auth().principal().clone(),
                space: stale_foreign_id.clone(),
            },
        ),
    ] {
        let consent = || {
            ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                classes: [DocClass::UserDoc, DocClass::Skill].into(),
            })
        };
        let mut req_id = identity(fixture, &stale_human, 1).await;
        req_id.key = scoped_key(8, slot);
        let attachment = foreign_prov
            .provider
            .request_attachment(
                stale_human.clone(),
                AccountMutation {
                    identity: req_id,
                    input: RequestProviderAttachment {
                        id: RequestId::from_bytes([
                            0x44, 8, slot, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9,
                        ]),
                        expected: None,
                        resource: foreign_prov.resource.id.clone(),
                        resource_consent_epoch: foreign_prov.resource.consent_epoch,
                        credential_consent_epoch: None,
                        target,
                        consent: consent(),
                        expires_at_ms: None,
                    },
                },
            )
            .await
            .unwrap()
            .value;
        if attachment.state != ProviderAttachmentState::Approved {
            let mut app_id = identity(fixture, &stale_human, 1).await;
            app_id.key = scoped_key(8, slot + 1);
            foreign_prov
                .provider
                .approve_attachment(
                    stale_human.clone(),
                    AccountMutation {
                        identity: app_id,
                        input: ApproveProviderAttachment {
                            id: attachment.id,
                            expected: attachment.revision,
                            resource_consent_epoch: attachment.resource_consent_epoch,
                            credential_consent_epoch: attachment.credential_consent_epoch,
                            consent: consent(),
                        },
                    },
                )
                .await
                .unwrap();
        }
    }
    let stale_run = stale_foreign
        .auth()
        .for_agent_run(
            scoped_run(8, 4),
            case.scope.scope().space_id.clone(),
            ChatAudience::Personal,
            stale_foreign.auth().spaces().clone(),
        )
        .unwrap();
    let stale_control = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(100),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let stale_reg = ToolRegistry::new(
        stale_control.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(fixture.canonical.clone(), stale_projections)),
        fixture.control.clone(),
    );
    let stale_p1 = stale_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(stale_run.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(8, 4),
            },
            "list_notes",
            json!({"project": stale_proj_handle, "limit": 1}),
        )
        .await
        .unwrap();
    let stale_cursor = stale_p1.structured_content["nextCursor"]
        .as_str()
        .unwrap_or_else(|| {
            panic!(
                "foreign page 1 must emit cursor, got: {:?}",
                stale_p1.structured_content
            )
        });
    // Prime counter so page 2 passes initial `session::space` (call 99 < 100) and flips on
    // `foreign_cursor_incarnation`'s live recheck (call 100 >= 100).
    stale_control.select_calls.store(99, Ordering::SeqCst);
    restore_space(case, &stale_foreign_id, 171).await;
    let (inc_err, inc_egress) = *stale_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(stale_run.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(8, 5),
            },
            "list_notes",
            json!({
                "project": stale_proj_handle,
                "limit": 1,
                "cursor": stale_cursor,
            }),
        )
        .await
        .err()
        .expect("revoked foreign cursor incarnation mismatch must fail closed");
    assert_eq!(inc_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        inc_egress.is_empty(),
        "revoked foreign cursor incarnation mismatch must emit empty egress: {inc_egress:?}"
    );

    // 5. `organize/links/proposal.rs` + `mcp/mod.rs::settle_proposal_fatal_error`: non-committing
    // operational errors (`Unavailable`) during `link_many` proposal planning must roll back
    // `batch_checkpoint` immediately without invoking `verify_egress_batch_fresh` and propagate
    // as `Unavailable` with empty egress (even when later `select_provider` calls narrow consent).
    let link_unavail_id = scoped_note(8, 6);
    case.note(
        work,
        link_unavail_id.clone(),
        "link-prop-unavail",
        DocClass::UserDoc,
    )
    .await;
    let unavail_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(2),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let unavail_reg = ToolRegistry::new(
        unavail_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::LocateNoteTransient(link_unavail_id.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let unavail_auth = case.run(PROPOSAL);
    unavail_auth.taint().mark_external_read();
    let (unavail_err, unavail_egress) = *unavail_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(unavail_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(8, 6),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [
                    {"from": plan_fail_peer, "relation": "references", "toTitle": "Valid First"},
                    {"from": link_unavail_id, "relation": "references", "toTitle": "Later"}
                ]
            }),
        )
        .await
        .err()
        .expect("transient locate_notes error in link_many proposal must fail");
    assert!(
        matches!(unavail_err, PortError::Unavailable(_)),
        "transient operational error in link_many proposal must not collapse to ResourceNotFound: {unavail_err:?}"
    );
    assert!(
        unavail_egress.is_empty(),
        "non-committing operational error must emit empty egress: {unavail_egress:?}"
    );
    assert_eq!(
        unavail_ctrl.select_calls.load(Ordering::SeqCst),
        2,
        "non-committing Unavailable must not trigger post-error verify_egress_batch_fresh"
    );

    // 6(a). `note_tools.rs::witness_commit_note_error` (`SpaceReadOnly` arm post-read
    // confinement): `move_note` into a destination folder write-locked after `route_inner` passes,
    // narrowing consent to `peer` while `witness_destination_readonly_on_writable_space` reads
    // destination folder disclosure (after the initial `confined()` check passed), must fail
    // closed with `ResourceNotFound` + empty egress.
    let ro_arm3_dest = case.folder("work/ro-arm3-dest").await;
    let ro_arm3_note = scoped_note(8, 7);
    case.note(
        work,
        ro_arm3_note.clone(),
        "ro-arm3-note",
        DocClass::UserDoc,
    )
    .await;
    let ro_cat = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let ro_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ro_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: ro_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let ro_reg = ToolRegistry::new(
        ro_ctrl,
        ro_cat.clone(),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (ro_mv_arr, ro_mv_rel) = reads.pause_note_move();
    let mut ro_pending = Box::pin(ro_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(250), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(8, 7),
        },
        "move_note",
        json!({"ref": ro_arm3_note, "toFolder": "work/ro-arm3-dest"}),
    ));
    tokio::select! {
        res = &mut ro_pending => panic!("move_note finished before pause_note_move: {:?}", res.err()),
        arrived = ro_mv_arr => { arrived.unwrap(); }
    }
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), ro_arm3_dest.folder_id.clone(), true)
        .await
        .unwrap();
    let (ro_rx, ro_release) = ro_cat.pause_folder_disclosure(ro_arm3_dest.clone());
    ro_mv_rel.send(()).unwrap();
    tokio::select! {
        res = &mut ro_pending => panic!("move_note SpaceReadOnly finished before destination disclosure pause: {:?}", res.err()),
        arrived = ro_rx => { arrived.unwrap(); }
    }
    ro_active.store(true, Ordering::SeqCst);
    ro_release.send(()).unwrap();
    let (ro_err, ro_egress) = *ro_pending
        .await
        .err()
        .expect("narrowed SpaceReadOnly destination witness must fail closed");
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), ro_arm3_dest.folder_id.clone(), false)
        .await
        .unwrap();
    assert_eq!(ro_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        ro_egress.is_empty(),
        "narrowed SpaceReadOnly destination witness must emit empty egress: {ro_egress:?}"
    );

    // 6(b). `organize/folders.rs::map_folder_error`: narrowing consent to `peer` while
    // `map_folder_error` reads folder disclosure on `PathConflict` must fail closed with
    // `ResourceNotFound` + empty egress.
    let mf_a = case.folder("work/mf-err-a").await;
    let _mf_b = case.folder("work/mf-err-b").await;
    let mf_cat = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let (mf_rx1, mf_rel1) = mf_cat.pause_folder_disclosure(mf_a.clone());
    let mf_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mf_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: mf_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let mf_reg = ToolRegistry::new(
        mf_ctrl,
        mf_cat.clone(),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let mut mf_pending = Box::pin(mf_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(251), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(8, 8),
        },
        "rename_folder",
        json!({"project": work_handle, "folder": "mf-err-a", "name": "mf-err-b"}),
    ));
    // Release pre-write folder disclosure, then pause the post-error disclosure inside
    // `map_folder_error` and narrow consent to `peer`.
    tokio::select! {
        res = &mut mf_pending => panic!("rename_folder PathConflict finished before pre-write pause: {:?}", res.err()),
        arrived = mf_rx1 => { arrived.unwrap(); }
    }
    let (mf_rx2, mf_rel2) = mf_cat.pause_folder_disclosure(work.clone());
    mf_rel1.send(()).unwrap();
    tokio::select! {
        res = &mut mf_pending => panic!("rename_folder PathConflict finished before map_folder_error pause: {:?}", res.err()),
        arrived = mf_rx2 => { arrived.unwrap(); }
    }
    mf_active.store(true, Ordering::SeqCst);
    mf_rel2.send(()).unwrap();
    let (mf_err, mf_egress) = *mf_pending
        .await
        .err()
        .expect("narrowed map_folder_error PathConflict must fail closed");
    assert_eq!(mf_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        mf_egress.is_empty(),
        "narrowed map_folder_error PathConflict must emit empty egress: {mf_egress:?}"
    );

    // 6(c). `memory.rs`: narrowing consent to `peer` while `witness_memory_revision` reads note
    // metadata on a `RevisionConflict` must fail closed with `ResourceNotFound` + empty egress.
    let mem_v1 = call(
        fixture,
        &fixture.human,
        138,
        "remember_about_project",
        json!({"project": work_handle, "category": "rev-narrow", "observation": "V1"}),
    )
    .await
    .unwrap();
    let mem_stale_tok = mem_v1.structured_content["versionToken"]
        .as_str()
        .unwrap()
        .to_owned();
    call(
        fixture,
        &fixture.human,
        139,
        "remember_about_project",
        json!({
            "project": work_handle,
            "category": "rev-narrow",
            "observation": "V2",
            "versionToken": mem_stale_tok,
        }),
    )
    .await
    .unwrap();
    let (mem_reg, mem_flip) = registry_with_project_only_flip(fixture, &case.local, peer.clone());
    let (mem_arr, mem_res) = reads.pause_note_metadata();
    let mut mem_pending = Box::pin(mem_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(252), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(8, 9),
        },
        "remember_about_project",
        json!({
            "project": work_handle,
            "category": "rev-narrow",
            "observation": "Stale",
            "versionToken": mem_stale_tok,
        }),
    ));
    tokio::select! {
        res = &mut mem_pending => panic!("remember_about_project RevisionConflict finished before metadata pause: {:?}", res.err()),
        arrived = mem_arr => { arrived.unwrap(); }
    }
    mem_flip.store(true, Ordering::SeqCst);
    mem_res.send(()).unwrap();
    let (mem_err, mem_egress) = *mem_pending
        .await
        .err()
        .expect("narrowed memory RevisionConflict must fail closed");
    assert_eq!(mem_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        mem_egress.is_empty(),
        "narrowed memory RevisionConflict must emit empty egress: {mem_egress:?}"
    );

    // 7(a). `organize/folders.rs::witness_hidden_folder_receipt`: post-fence `project_root`
    // narrowing (`restrict_project_on_fence = Some(work)`) must be preserved when `folder_receipt`
    // falls back to `witness_hidden_folder_receipt` after the folder becomes a nested project
    // (never re-widening back to Space-wide `call.auth`).
    let hid_fr = case.folder("work/hid-fr-a").await;
    let hid_fr_args = json!({"project": work_handle, "folder": "hid-fr-a", "name": "hid-fr-b"});
    case.local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(253), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(8, 10),
            },
            "rename_folder",
            hid_fr_args.clone(),
        )
        .await
        .unwrap();
    let (hfr_reg, _, _, hfr_restrict) =
        registry_with_fault_flips(fixture, &case.local, work.clone());
    hfr_restrict.store(true, Ordering::SeqCst);
    let (hfr_arr, hfr_res) = reads.pause_after_folder_write();
    let mut hfr_pending = Box::pin(hfr_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(253), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(8, 10),
        },
        "rename_folder",
        hid_fr_args,
    ));
    tokio::select! {
        res = &mut hfr_pending => panic!("rename_folder replay finished before after_folder_write pause: {:?}", res.err()),
        arrived = hfr_arr => { arrived.unwrap(); }
    }
    case.mark(&hid_fr, "hid-fr-b").await;
    hfr_res.send(()).unwrap();
    let (hfr_err, hfr_egress) = *hfr_pending
        .await
        .err()
        .expect("witness_hidden_folder_receipt must preserve post-fence project_root narrowing");
    hfr_restrict.store(false, Ordering::SeqCst);
    assert_eq!(hfr_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        hfr_egress.is_empty(),
        "witness_hidden_folder_receipt under post-fence narrowing must emit empty egress: {hfr_egress:?}"
    );

    // 7(b). `note_tools.rs::read_confined_note_receipt`: narrowing consent to `peer` while
    // `read_confined_note_receipt` reads post-commit metadata must re-confine after the read and
    // fail closed (returning `CommitEffect::Unknown` on fresh commit and `ResourceNotFound` +
    // empty egress on replay).
    let rcn_id = scoped_note(8, 11);
    case.note(work, rcn_id.clone(), "rcn-narrow", DocClass::UserDoc)
        .await;
    let rcn_args = json!({"ref": rcn_id, "operation": "append", "content": "Receipt narrow."});
    let (rcn_reg, rcn_flip) = registry_with_project_only_flip(fixture, &case.local, peer.clone());
    let (rcn_arr1, rcn_res1) = reads.pause_after_note_write();
    let mut rcn_pending = Box::pin(rcn_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(254), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(8, 11),
        },
        "edit_note",
        rcn_args.clone(),
    ));
    tokio::select! {
        res = &mut rcn_pending => panic!("edit_note finished before after_note_write pause: {:?}", res.err()),
        arrived = rcn_arr1 => { arrived.unwrap(); }
    }
    let (rcn_arr2, rcn_res2) = reads.pause_note_metadata();
    rcn_res1.send(()).unwrap();
    tokio::select! {
        res = &mut rcn_pending => panic!("edit_note finished before receipt metadata pause: {:?}", res.err()),
        arrived = rcn_arr2 => { arrived.unwrap(); }
    }
    rcn_flip.store(true, Ordering::SeqCst);
    rcn_res2.send(()).unwrap();
    let (rcn_err, _) = *rcn_pending
        .await
        .err()
        .expect("narrowed post-commit read_confined_note_receipt must fail closed");
    assert_unknown_commit(rcn_err);
    let (rcn_rep_err, rcn_rep_egress) = *rcn_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(254), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(8, 11),
            },
            "edit_note",
            rcn_args,
        )
        .await
        .err()
        .expect("narrowed replay of edit_note must fail closed");
    assert_eq!(
        rcn_rep_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        rcn_rep_egress.is_empty(),
        "narrowed replay must emit empty egress: {rcn_rep_egress:?}"
    );

    // 8. `read_tools/directory.rs`: `mismatch || previous.placement != placement` must enforce the
    // Space-wide boundary check when `witness_cursor_error` reports `!folder_visible` (nested
    // project created + consent narrowed to `project_only = Some(work)` on `witness_cursor_error`'s
    // fresh `select_provider` call so `folder_visible == false` with `FolderEgressWitness(work)`).
    let _pl_outer = case.folder("work/pl-guard-outer").await;
    let pl_inner = case.folder("work/pl-guard-outer/inner").await;
    for sub in ["a", "b"] {
        let _ = case
            .folder(&format!("work/pl-guard-outer/inner/{sub}"))
            .await;
    }
    let pl2_cat = Arc::new(super::review_regressions::PausingSpaceCatalog::tracking(
        fixture,
        Vec::new(),
    ));
    let pl2_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(100),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let pl2_reg = ToolRegistry::new(
        pl2_ctrl.clone(),
        pl2_cat.clone(),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let pl_in_p1 = pl2_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(255), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(8, 13),
            },
            "list_notes",
            json!({"project": work_handle, "path": "pl-guard-outer/inner", "limit": 1}),
        )
        .await
        .unwrap();
    let (pl2_rx, pl2_rel) = pl2_cat.pause_folder_disclosure(pl_inner.clone());
    // Rename the parent folder to trigger `previous.placement != placement` while `pl_inner` is
    // still reachable under `work`. Prime `select_calls` to 99 so initial `try_narrowed_space`
    // sees `project_only = None` (call 99 < 100) and `witness_cursor_error`'s invalidated
    // `confine_scope` flips to `project_only = Some(work)` (call 100 >= 100) before pausing on
    // `pl_inner`'s folder disclosure so `folder_visible == false` with `FolderEgressWitness(work)`.
    call(
        fixture,
        &fixture.human,
        140,
        "rename_folder",
        json!({"project": work_handle, "folder": "pl-guard-outer", "name": "pl-guard-moved"}),
    )
    .await
    .unwrap();
    pl2_ctrl.select_calls.store(99, Ordering::SeqCst);
    let mut pl2_pending = Box::pin(pl2_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(255), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(8, 14),
        },
        "list_notes",
        json!({
            "project": work_handle,
            "path": "pl-guard-moved/inner",
            "limit": 1,
            "cursor": pl_in_p1.structured_content["nextCursor"],
        }),
    ));
    tokio::select! {
        res = &mut pl2_pending => panic!("list_notes placement mismatch finished before witness_cursor_error pause: {:?}", res.err()),
        arrived = pl2_rx => { arrived.unwrap(); }
    }
    case.mark(&pl_inner, "pl-guard-inner").await;
    pl2_rel.send(()).unwrap();
    let (pl2_err, pl2_egress) = *pl2_pending
        .await
        .err()
        .expect("narrowed placement mismatch with !folder_visible must fail closed");
    assert_eq!(pl2_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        pl2_egress.is_empty(),
        "narrowed placement mismatch with !folder_visible must emit empty egress: {pl2_egress:?}"
    );

    // 9. `note_tools.rs::read_note_receipt`: moving a note inside a nested project probes
    // `space_metadata` during `route_inner`; narrowing consent to `project_only = Some(nested)`
    // while `read_confined_note_receipt` reads note metadata must fail closed instead of
    // returning `Ok` with revoked `space_metadata`.
    let nested_mv_root = case.folder("work/nested-mv-proj").await;
    case.mark(&nested_mv_root, "nested-mv-proj").await;
    let _nested_mv_dst = case.folder("work/nested-mv-proj/sub").await;
    let nested_mv_note = scoped_note(9, 2);
    case.note(
        &nested_mv_root,
        nested_mv_note.clone(),
        "nested-mv-note",
        DocClass::UserDoc,
    )
    .await;
    let (nmv_reg, nmv_active) =
        registry_with_project_only_flip(fixture, &case.local, nested_mv_root.clone());
    let (nmv_mv_arr, nmv_mv_rel) = reads.pause_note_move();
    let mut nmv_pending = Box::pin(nmv_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(236), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(9, 2),
        },
        "move_note",
        json!({"ref": nested_mv_note, "toFolder": "work/nested-mv-proj/sub"}),
    ));
    tokio::select! {
        res = &mut nmv_pending => panic!("move_note finished before pause_note_move: {:?}", res.err()),
        arrived = nmv_mv_arr => { arrived.unwrap(); }
    }
    let (nmv_arr, nmv_rel) = reads.pause_note_metadata();
    nmv_mv_rel.send(()).unwrap();
    tokio::select! {
        res = &mut nmv_pending => panic!("move_note finished before read_confined_note_receipt pause: {:?}", res.err()),
        arrived = nmv_arr => { arrived.unwrap(); }
    }
    nmv_active.store(true, Ordering::SeqCst);
    reads.note_metadata_calls.store(0, Ordering::SeqCst);
    nmv_rel.send(()).unwrap();
    let (nmv_err, _) = *nmv_pending.await.err().expect(
        "narrowing consent during read_note_receipt with space_metadata_probed must fail closed",
    );
    assert_unknown_commit(nmv_err);
    assert_eq!(
        reads.note_metadata_calls.load(Ordering::SeqCst),
        0,
        "read_note_receipt must fail closed itself before falling through to witness_move_destination"
    );
    // Pure replay of the same committed move_note goes through `replay_note_write` (metadata
    // call 0 is `route_metadata_snapshot`, call 1 is `read_confined_note_receipt`); narrowing
    // consent during call 1 must roll back `pre_commit` (including `space_metadata`) and return
    // `ResourceNotFound` + empty egress.
    nmv_active.store(false, Ordering::SeqCst);
    let (nmv_r0_arr, nmv_r0_rel) = reads.pause_note_metadata();
    let mut nmv_r_pending = Box::pin(nmv_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(236), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(9, 2),
        },
        "move_note",
        json!({"ref": nested_mv_note, "toFolder": "work/nested-mv-proj/sub"}),
    ));
    tokio::select! {
        res = &mut nmv_r_pending => panic!("move_note replay finished before pre-replay metadata pause: {:?}", res.err()),
        arrived = nmv_r0_arr => { arrived.unwrap(); }
    }
    let (nmv_r_arr, nmv_r_rel) = reads.pause_note_metadata();
    nmv_r0_rel.send(()).unwrap();
    tokio::select! {
        res = &mut nmv_r_pending => panic!("move_note replay finished before read_confined_note_receipt pause: {:?}", res.err()),
        arrived = nmv_r_arr => { arrived.unwrap(); }
    }
    nmv_active.store(true, Ordering::SeqCst);
    reads.note_metadata_calls.store(0, Ordering::SeqCst);
    nmv_r_rel.send(()).unwrap();
    let (nmv_r_err, nmv_r_egress) = *nmv_r_pending.await.err().expect(
        "narrowed pure-replay move_note receipt with space_metadata_probed must fail closed",
    );
    assert_eq!(nmv_r_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        nmv_r_egress.is_empty(),
        "narrowed pure-replay move_note receipt must not leak space_metadata: {nmv_r_egress:?}"
    );
    assert_eq!(
        reads.note_metadata_calls.load(Ordering::SeqCst),
        0,
        "pure-replay read_note_receipt must fail closed itself before witness_move_destination"
    );

    // 10. `organize/folders.rs` & `note_tools/create.rs`: demoted `Viewer` under narrowed
    // `project_only = Some(peer)` replaying a journaled command saved for `work` must return
    // `SpaceReadOnly` with empty egress (matching fresh calls and `viewer_memory`, zero
    // saved-project oracle).
    let vm_dir = case.folder("work/viewer-replay-dir").await;
    let _ = vm_dir;
    for (key_slot, tool, req) in [
        (
            3_u8,
            "rename_folder",
            json!({"project": work_handle, "folder": "viewer-replay-dir", "name": "viewer-replay-renamed"}),
        ),
        (
            4_u8,
            "create_note",
            json!({"project": work_handle, "title": "Viewer Replay Note", "body": "Body"}),
        ),
    ] {
        case.local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(237), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: case.local.resource.id.clone(),
                        model: case.local.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(9, key_slot),
                },
                tool,
                req.clone(),
            )
            .await
            .unwrap();
        let (v_err, v_egress) = *case
            .local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.viewer_auth(237), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: case.local.resource.id.clone(),
                        model: case.local.model.clone(),
                        primary_project: Some(peer.clone()),
                    },
                    request_key: scoped_key(9, key_slot),
                },
                tool,
                req,
            )
            .await
            .err()
            .expect("demoted Viewer replay under narrowed project_only must fail SpaceReadOnly");
        assert_eq!(v_err, PortError::Domain(DomainError::SpaceReadOnly));
        assert!(
            v_egress.is_empty(),
            "demoted Viewer replay {tool} must emit empty egress: {v_egress:?}"
        );
    }

    // 11. `memory.rs::witness_memory_readonly`: conditional `remember_about_project` hitting
    // `SpaceReadOnly` whose `DocClass::AgentMemory` consent is stripped after the initial
    // boundary check must collapse to `ResourceNotFound` with empty egress.
    let mem_ro_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((2, DocClass::AgentMemory)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: true,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let mem_ro_reg = ToolRegistry::new(
        mem_ro_ctrl,
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (mro_err, mro_egress) = *mem_ro_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(9, 5),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 5),
            },
            "remember_about_project",
            json!({
                "project": work_handle,
                "category": "ro-revoke",
                "observation": "Note",
                "versionToken": RevisionId::from_bytes([91; 16]),
            }),
        )
        .await
        .err()
        .expect("revoked AgentMemory during witness_memory_readonly must fail closed");
    assert_eq!(mro_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        mro_egress.is_empty(),
        "revoked witness_memory_readonly must emit empty egress: {mro_egress:?}"
    );

    // 12. `note_tools/create.rs::create_many`: narrowing consent to `peer` AFTER
    // `render_created_batch` completes for succeeded item 0 while `failed_items` runs
    // `verify_egress_batch_fresh` for write-locked item 1 must fail closed instead of returning
    // `Ok` with `noteId` and a revoked witness.
    let cm_locked = case.folder("work/cm-post-render-locked").await;
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), cm_locked.folder_id.clone(), true)
        .await
        .unwrap();
    let cm_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(100),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let cm_reg = ToolRegistry::new(
        cm_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let cm_args = json!({
        "project": work_handle,
        "notes": [
            {"title": "CM Post Render Valid", "body": "Body"},
            {"path": "cm-post-render-locked", "title": "Blocked", "body": "Dup"},
        ],
    });
    // First execute once so item 0 is committed; then replay (pure replay: `!has_real_commit()`).
    // At `render_created_batch`'s `exact_metas` pause, prime `select_calls = 99` so
    // `render_created_batch`'s post-read `confine_create_post_write` succeeds (call 99 < 100) and
    // writes item 0's witness, then `failed_items`'s `verify_egress_batch_fresh` flips to `peer`
    // (call 100 >= 100).
    let cm_first = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(239), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 6),
            },
            "create_notes",
            cm_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(cm_first.structured_content["results"][0]["ok"], json!(true));
    assert_eq!(
        cm_first.structured_content["results"][1]["ok"],
        json!(false)
    );
    let (cm_mb_arr, cm_mb_rel) = reads.pause_note_metadata_batch();
    let mut cm_pending = Box::pin(cm_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(239), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(9, 6),
        },
        "create_notes",
        cm_args,
    ));
    tokio::select! {
        res = &mut cm_pending => panic!("create_notes replay finished before render_created_batch metadata batch pause: {:?}", res.err()),
        arrived = cm_mb_arr => { arrived.unwrap(); }
    }
    cm_ctrl.select_calls.store(99, Ordering::SeqCst);
    cm_mb_rel.send(()).unwrap();
    let (cm_err, cm_egress) = *cm_pending
        .await
        .err()
        .expect("narrowing consent during create_many failed_items cut must fail closed");
    assert!(
        cm_ctrl.select_calls.load(Ordering::SeqCst) > 100,
        "render_created_batch must pass at call 99 and failed_items cut must trigger at call >= 100"
    );
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), cm_locked.folder_id.clone(), false)
        .await
        .unwrap();
    assert_eq!(cm_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cm_egress.is_empty(),
        "rolled-back pure-replay create_many after failed_items revocation must emit empty egress: {cm_egress:?}"
    );

    // 13. `proposals.rs::needs_proposal` (`LinkMany` `deferred_collision`) + `TAINT_EXTERNAL_SPACE`
    // rollback: an untainted Personal run targeting a `NoteId` that collides between primary and
    // consented foreign `shared` must harvest `shared` into `trigger_foreign_spaces`, fail closed
    // with `ResourceNotFound` + empty egress when `shared` consent is revoked before `plan_links`,
    // and avoid leaking `TAINT_EXTERNAL_SPACE` into `caller_taint`.
    let dup_note = scoped_note(9, 10);
    case.note(
        work,
        dup_note.clone(),
        "dup-collision-primary",
        DocClass::UserDoc,
    )
    .await;
    let mut dup_shared_cmd = mutation(
        shared,
        CreateNote {
            note: dup_note.clone(),
            parent: Some(shared_cp_work.folder_id.clone()),
            slug: "dup-collision-shared".to_owned(),
            class: DocClass::UserDoc,
            folder_page: false,
            carrier: "# Dup Shared\n".to_owned(),
        },
    );
    dup_shared_cmd.identity.key = scoped_key(9, 10);
    fixture
        .canonical
        .create_note(shared.clone(), dup_shared_cmd)
        .await
        .unwrap();
    let dup_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(2),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let dup_reg = ToolRegistry::new(
        dup_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let dup_auth = case.run(PROPOSAL);
    assert!(!dup_auth.taint().is_tainted());
    let (dup_err, dup_egress) = *dup_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(dup_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 11),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [{"from": dup_note, "relation": "references", "toTitle": "Target"}]
            }),
        )
        .await
        .err()
        .expect("revoked foreign deferred_collision in link_many proposal must fail closed");
    assert_eq!(
        dup_ctrl.select_calls.load(Ordering::SeqCst),
        5,
        "deferred collision must reuse cached selection in plan_links and re-check at settlement with multi-Space post-pass"
    );
    assert_eq!(dup_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        dup_egress.is_empty(),
        "revoked foreign deferred_collision must emit empty egress: {dup_egress:?}"
    );
    assert!(
        !dup_auth.taint().has_external_read(),
        "rolled-back foreign deferred_collision must not leak TAINT_EXTERNAL_SPACE to caller_taint"
    );

    // 13b. Multi-Space live freshness cut with ZERO note/folder reads:
    // `list_abilities(space=shared, scope=Space)` on a space-wide consented
    // foreign Space whose catalog lookup returns `BudgetExceeded` settles
    // primary (`personal_source`) + foreign (`skill_spaces`) with zero note or
    // folder reads; revoking foreign consent between the first check and the
    // multi-Space stability re-check must collapse to `ResourceNotFound` and
    // emit empty egress.
    let zero_read_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(2),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let zero_read_reg = make_settlement_reg(
        fixture,
        zero_read_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::SpaceBudgetOnCall {
                space: shared_space.scope.space_id.clone(),
                target_call: 0,
                calls: Arc::new(AtomicUsize::new(0)),
                fired: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        ),
    );
    let zero_read_auth = case.run(PROPOSAL);
    let (zr_err, zr_egress) = *zero_read_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(zero_read_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 12),
            },
            binding.clone(),
            "list_abilities",
            json!({
                "space": shared_space.scope.space_id.as_str(),
                "scope": "space",
                "view": "authoring"
            }),
        )
        .await
        .err()
        .expect("revoked foreign space during zero-note-read multi-Space cut must fail closed");
    assert_eq!(zr_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        zero_read_ctrl.select_calls.load(Ordering::SeqCst) >= 4,
        "multi-Space zero-read settlement must perform post-pass stability re-check (select_calls={})",
        zero_read_ctrl.select_calls.load(Ordering::SeqCst)
    );
    assert!(
        zr_egress.is_empty(),
        "zero-note-read multi-Space revocation must emit empty egress: {zr_egress:?}"
    );
    assert!(
        !zero_read_auth.taint().has_external_read(),
        "zero-note-read multi-Space revocation must not leak TAINT_EXTERNAL_SPACE"
    );

    // 14. `read_tools/retrieval.rs`: empty-delta primary-Space error (`CursorStale` from search)
    // must check `observed_scope` (`known_scope`) in `settle_rejected_error_egress` and collapse
    // to `ResourceNotFound` if primary consent is revoked before settlement.
    *fixture.projections.fail_next_search.lock().unwrap() = Some(DomainError::ValidationFailed {
        diagnostic: notarium_core::error::Diagnostic {
            reason: ValidationReason::CursorStale,
            location: None,
        },
    });
    let ret_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: shared_cp_work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(1),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let ret_reg = ToolRegistry::new(
        ret_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (ret_err, ret_egress) = *ret_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(240), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 12),
            },
            "search",
            json!({"query": "anything"}),
        )
        .await
        .err()
        .expect("empty-delta primary search error after consent revocation must fail closed");
    assert!(
        ret_ctrl.select_calls.load(Ordering::SeqCst) >= 2,
        "settle_rejected_error_egress must invoke live known_scope verification on empty-delta search error"
    );
    assert_eq!(ret_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        ret_egress.is_empty(),
        "revoked empty-delta search error must emit empty egress: {ret_egress:?}"
    );

    // 15(a). `ability_tools.rs` Stage 3b: mid-call Skill consent revocation that hides a bound
    // Space from `bound_scopes` during `list_abilities(cursor)` must fail closed with
    // `ResourceNotFound` + empty egress instead of leaking `CursorStale`.
    let ab_s3_dir = case.folder("work/.abilities/skills").await;
    for (idx, slug) in ["s3-skill-a", "s3-skill-b"].into_iter().enumerate() {
        let mut cmd = mutation(
            &case.scope,
            CreateNote {
                note: scoped_note(9, 13 + idx as u8),
                parent: Some(ab_s3_dir.folder_id.clone()),
                slug: slug.to_owned(),
                class: DocClass::Skill,
                folder_page: false,
                carrier: format!(
                    "---\nnotarium:\n  schema: 1\n  kind: skill\n  name: {slug}\n  description: Stage 3b test skill\n---\n\nBody.\n"
                ),
            },
        );
        cmd.identity.key = scoped_key(9, 13 + idx as u8);
        fixture
            .canonical
            .create_note(case.scope.clone(), cmd)
            .await
            .unwrap();
    }
    let ab_s3_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((100, DocClass::Skill)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let ab_s3_reg = ToolRegistry::new(
        ab_s3_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let ab_s3_p1 = ab_s3_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(243), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 15),
            },
            "list_abilities",
            json!({"view": "runtime", "limit": 1}),
        )
        .await
        .unwrap();
    let ab_s3_cursor = ab_s3_p1.structured_content["nextCursor"]
        .as_str()
        .expect("page 1 must return nextCursor");
    ab_s3_ctrl.select_calls.store(100, Ordering::SeqCst);
    let (ab_s3_err, ab_s3_egress) = *ab_s3_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(243), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 16),
            },
            "list_abilities",
            json!({"view": "runtime", "limit": 1, "cursor": ab_s3_cursor}),
        )
        .await
        .err()
        .expect("hidden bound Space on list_abilities Stage 3b must fail closed");
    assert_eq!(ab_s3_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        ab_s3_egress.is_empty(),
        "hidden bound Space on list_abilities Stage 3b must emit empty egress: {ab_s3_egress:?}"
    );

    // 15(b). `ability_tools.rs::finish_error` (`force_commit`): rotating a foreign Space's
    // incarnation on `list_abilities(cursor, project)` must preserve the live project folder
    // witness (`settled_delta`) alongside `skill_spaces(foreign)` when consent stays live.
    let stale_live_space = fixture
        .canonical
        .read_space(&stale_foreign_id)
        .await
        .unwrap();
    let stale_live_ctx = SpaceContext::new(
        stale_foreign.auth().clone(),
        stale_live_space.scope.clone(),
        budget(),
    )
    .unwrap();
    let mut skills_path_cmd = mutation(
        &stale_live_ctx,
        EnsureFolderPath {
            base: Some(stale_proj_ref.folder_id.clone()),
            path: ".abilities/skills".into(),
        },
    );
    skills_path_cmd.identity.key = scoped_key(9, 17);
    let stale_skills_dir = fixture
        .canonical
        .ensure_folder_path(stale_live_ctx.clone(), skills_path_cmd)
        .await
        .unwrap()
        .folder;
    for (idx, slug) in ["fc-skill-a", "fc-skill-b"].into_iter().enumerate() {
        let mut cmd = mutation(
            &stale_live_ctx,
            CreateNote {
                note: scoped_note(9, 19 + idx as u8),
                parent: Some(stale_skills_dir.folder_id.clone()),
                slug: slug.to_owned(),
                class: DocClass::Skill,
                folder_page: false,
                carrier: format!(
                    "---\nnotarium:\n  schema: 1\n  kind: skill\n  name: {slug}\n  description: Force commit skill\n---\n\nBody.\n"
                ),
            },
        );
        cmd.identity.key = scoped_key(9, 19 + idx as u8);
        fixture
            .canonical
            .create_note(stale_live_ctx.clone(), cmd)
            .await
            .unwrap();
    }
    stale_control.select_calls.store(0, Ordering::SeqCst);
    let fc_p1 = stale_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(stale_run.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 21),
            },
            "list_abilities",
            json!({"view": "runtime", "project": stale_proj_handle, "limit": 1}),
        )
        .await
        .unwrap();
    let fc_cursor = fc_p1.structured_content["nextCursor"]
        .as_str()
        .expect("foreign project list_abilities page 1 must return nextCursor");
    restore_space(case, &stale_foreign_id, 172).await;
    stale_control.select_calls.store(0, Ordering::SeqCst);
    let (fc_err, fc_egress) = *stale_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(stale_run, budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 22),
            },
            "list_abilities",
            json!({
                "view": "runtime",
                "project": stale_proj_handle,
                "limit": 1,
                "cursor": fc_cursor,
            }),
        )
        .await
        .err()
        .expect("live foreign incarnation mismatch must return HistoryIncarnationMismatch");
    assert!(
        matches!(
            fc_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
        ),
        "expected HistoryIncarnationMismatch, got {fc_err:?}"
    );
    assert!(
        fc_egress.skill_spaces.contains(&stale_foreign_id),
        "force_commit must preserve skill_spaces(foreign): {fc_egress:?}"
    );
    assert!(
        fc_egress
            .folders
            .iter()
            .any(|w| w.reference == stale_proj_ref),
        "force_commit must preserve settled_delta project folder witness: {fc_egress:?}"
    );

    // 16. `mcp/mod.rs` (`settle_proposal_fatal_error` + `settle_rejected_error_egress`):
    // `DomainError::AuthenticationFailed` must be preserved (never masked as `ResourceNotFound`)
    // even when prior item witnesses fail live verification and are rolled back to empty egress.
    let link_auth_id = scoped_note(9, 23);
    case.note(
        work,
        link_auth_id.clone(),
        "link-prop-auth",
        DocClass::UserDoc,
    )
    .await;
    let auth_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: shared_cp_work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(2),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let auth_reg = ToolRegistry::new(
        auth_ctrl,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::LocateNoteAuthFailed(link_auth_id.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let auth_run = case.run(PROPOSAL);
    auth_run.taint().mark_external_read();
    let (af_err, af_egress) = *auth_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(auth_run, budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(9, 23),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [
                    {"from": plan_fail_peer, "relation": "references", "toTitle": "Peer Witness"},
                    {"from": link_auth_id, "relation": "references", "toTitle": "Auth Fail"}
                ]
            }),
        )
        .await
        .err()
        .expect("AuthenticationFailed during link_many proposal must fail");
    assert_eq!(
        af_err,
        PortError::Domain(DomainError::AuthenticationFailed),
        "AuthenticationFailed must not be masked as ResourceNotFound when prior delta rolls back: {af_err:?}"
    );
    assert!(
        af_egress.is_empty(),
        "rolled-back AuthenticationFailed must emit empty egress: {af_egress:?}"
    );

    // 17. `note_tools/create/proposal.rs`: post-loop `folder_witnesses` commits-on-error failure
    // (`HiddenFolderOrigin(work)`) after consent narrows to `peer` must flow through
    // `settle_proposal_fatal_error(..., Some(required_scope = work), ...)` and roll back item 0's
    // `plan_fail_peer` witness instead of leaking it through `proposals::prepare`'s
    // `required_scope = None` fallback.
    let cp_post_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cp_post_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: cp_post_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let cp_post_reg = ToolRegistry::new(
        cp_post_ctrl,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::HiddenFolderOrigin(work.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (cp_post_arr, cp_post_rel) = reads.pause_note_metadata();
    let cp_post_auth = case.run(PROPOSAL);
    cp_post_auth.taint().mark_external_read();
    let mut cp_post_pending = Box::pin(cp_post_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(cp_post_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(9, 24),
        },
        binding.clone(),
        "create_notes",
        json!({
            "project": work_handle,
            "notes": [
                {
                    "title": "Post Loop Peer Link",
                    "body": "Body",
                    "links": [{"relation": "references", "to": plan_fail_peer}]
                }
            ]
        }),
    ));
    tokio::select! {
        res = &mut cp_post_pending => panic!("create_notes proposal finished before peer metadata pause: {:?}", res.err()),
        arrived = cp_post_arr => { arrived.unwrap(); }
    }
    cp_post_active.store(true, Ordering::SeqCst);
    cp_post_rel.send(()).unwrap();
    let (cp_post_err, cp_post_egress) = *cp_post_pending
        .await
        .err()
        .expect("post-loop folder_witnesses hidden error after narrowing must fail closed");
    assert_eq!(
        cp_post_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        cp_post_egress.is_empty(),
        "post-loop folder_witnesses settlement with required_scope(work) must roll back peer witness: {cp_post_egress:?}"
    );

    // 18. `mcp/mod.rs::settle_batch_proposal_egress` & `proposals.rs::prepare`:
    // when `needs_proposal` records a stronger `ForeignSpaceWitnessKind::Skill` trigger on a
    // foreign Space `shared` (via colliding Skill note) alongside a writable `UserDoc` item in
    // the same `shared` Space, revoking `DocClass::Skill` (while `UserDoc` stays live) before
    // `settle_batch_proposal_egress` must fail closed with `ResourceNotFound` + empty egress
    // instead of dropping `(shared, Skill)` due to `Metadata` presence in `rollback_foreign`.
    let mut shared_ok_cmd = mutation(
        shared,
        EnsureFolderPath {
            base: None,
            path: "shared-ok-dir".into(),
        },
    );
    shared_ok_cmd.identity.key = scoped_key(10, 1);
    let shared_ok_dir = fixture
        .canonical
        .ensure_folder_path(shared.clone(), shared_ok_cmd)
        .await
        .unwrap()
        .folder;
    let mut shared_sk_cmd = mutation(
        shared,
        EnsureFolderPath {
            base: None,
            path: ".abilities/skills".into(),
        },
    );
    shared_sk_cmd.identity.key = scoped_key(10, 2);
    let shared_sk_dir = fixture
        .canonical
        .ensure_folder_path(shared.clone(), shared_sk_cmd)
        .await
        .unwrap()
        .folder;
    let col_skill_id = scoped_note(10, 1);
    case.note(
        work,
        col_skill_id.clone(),
        "col-primary-doc",
        DocClass::UserDoc,
    )
    .await;
    let mut shared_col_sk = mutation(
        shared,
        CreateNote {
            note: col_skill_id.clone(),
            parent: Some(shared_sk_dir.folder_id.clone()),
            slug: "col-foreign-skill".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: "---\nnotarium:\n  schema: 1\n  kind: skill\n  name: col-foreign-skill\n  description: Colliding skill\n---\n\nBody.\n".into(),
        },
    );
    shared_col_sk.identity.key = scoped_key(10, 3);
    fixture
        .canonical
        .create_note(shared.clone(), shared_col_sk)
        .await
        .unwrap();
    let shared_user_doc = scoped_note(10, 2);
    let mut shared_ud_cmd = mutation(
        shared,
        CreateNote {
            note: shared_user_doc.clone(),
            parent: Some(shared_ok_dir.folder_id.clone()),
            slug: "shared-writable-doc".into(),
            class: DocClass::UserDoc,
            folder_page: false,
            carrier: "# Shared Writable\n\nBody.\n".into(),
        },
    );
    shared_ud_cmd.identity.key = scoped_key(10, 4);
    fixture
        .canonical
        .create_note(shared.clone(), shared_ud_cmd)
        .await
        .unwrap();
    let sk_trig_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((3, DocClass::Skill)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let sk_trig_reg = ToolRegistry::new(
        sk_trig_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (sk_trig_err, sk_trig_egress) = *sk_trig_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(PROPOSAL), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 5),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [
                    {"from": col_skill_id, "relation": "references", "toTitle": "Collision"},
                    {"from": shared_user_doc, "relation": "references", "toTitle": "Writable Foreign"}
                ]
            }),
        )
        .await
        .err()
        .expect("revoked Skill trigger on shared Space must fail closed even when UserDoc survives");
    assert_eq!(
        sk_trig_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        sk_trig_egress.is_empty(),
        "revoked Skill trigger failure must emit empty egress: {sk_trig_egress:?}"
    );
    assert_eq!(
        sk_trig_ctrl.select_calls.load(Ordering::SeqCst),
        7,
        "settle_batch_proposal_egress must reject revoked Skill trigger directly in O(S) calls without redundant re-settlement"
    );

    // 19(a). `organize/links.rs::many` post-`render_batch` `DocClass` revocation on trashed
    // replay: item 0 is a trashed `UserDoc` note in `work` (so `render_batch` records only a
    // classless `FolderEgressWitness(work)`), item 1 fails in `failed_witnesses`; revoking
    // `DocClass::UserDoc` (keeping `AgentMemory`) before `failed_witnesses` finishes must fail
    // closed with `ResourceNotFound` + empty egress.
    let lm_cl_locked = case.folder("work/lm-cl-locked").await;
    let lm_cl_0 = scoped_note(10, 6);
    let lm_cl_1 = scoped_note(10, 7);
    case.note(work, lm_cl_0.clone(), "lm-cl-0", DocClass::UserDoc)
        .await;
    case.note(
        &lm_cl_locked,
        lm_cl_1.clone(),
        "lm-cl-1",
        DocClass::AgentMemory,
    )
    .await;
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), lm_cl_locked.folder_id.clone(), true)
        .await
        .unwrap();
    let lm_cl_args = json!({
        "links": [
            {"from": lm_cl_0, "relation": "references", "toTitle": "Authored"},
            {"from": lm_cl_1, "relation": "references", "toTitle": "Locked"}
        ]
    });
    let lm_cl_run_id = scoped_run(10, 6);
    let lm_cl_auth = || {
        case.scope
            .auth()
            .for_agent_run(
                lm_cl_run_id.clone(),
                case.scope.scope().space_id.clone(),
                ChatAudience::Personal,
                case.scope.auth().spaces().clone(),
            )
            .unwrap()
    };
    let lm_cl_first = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(lm_cl_auth(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 6),
            },
            "link_many",
            lm_cl_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        lm_cl_first.structured_content["results"][0]["ok"],
        json!(true)
    );
    assert_eq!(
        lm_cl_first.structured_content["results"][1]["ok"],
        json!(false)
    );
    let mut trash_lm_cl0 = mutation(
        &case.scope,
        DeleteNote {
            note: lm_cl_0.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    trash_lm_cl0.identity.key = scoped_key(10, 7);
    fixture
        .canonical
        .delete_note(case.scope.clone(), trash_lm_cl0)
        .await
        .unwrap();
    let lm_cl_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((100, DocClass::UserDoc)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let lm_cl_reg = ToolRegistry::new(
        lm_cl_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    // Pause on `render_batch` batch metadata read first, then pause on `failed_witnesses` batch
    // metadata read after `render_batch` has finished and written classless `Folder(work)`.
    let (lm_rb_arr, lm_rb_rel) = reads.pause_note_metadata_batch();
    let mut lm_cl_replay = Box::pin(lm_cl_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(lm_cl_auth(), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(10, 6),
        },
        "link_many",
        lm_cl_args,
    ));
    tokio::select! {
        res = &mut lm_cl_replay => panic!("link_many replay finished before render_batch pause: {:?}", res.err()),
        arrived = lm_rb_arr => { arrived.unwrap(); }
    }
    let (lm_fw_arr, lm_fw_rel) = reads.pause_note_metadata_batch();
    lm_rb_rel.send(()).unwrap();
    tokio::select! {
        res = &mut lm_cl_replay => panic!("link_many replay finished before failed_witnesses pause: {:?}", res.err()),
        arrived = lm_fw_arr => { arrived.unwrap(); }
    }
    lm_cl_ctrl.select_calls.store(100, Ordering::SeqCst);
    lm_fw_rel.send(()).unwrap();
    let (lm_cl_err, lm_cl_egress) = *lm_cl_replay
        .await
        .err()
        .expect("revoking UserDoc during failed_witnesses after trashed-source render_batch must fail closed");
    assert_eq!(lm_cl_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        lm_cl_egress.is_empty(),
        "failed trashed-replay link_many must roll back plan_checkpoint: {lm_cl_egress:?}"
    );
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), lm_cl_locked.folder_id.clone(), false)
        .await
        .unwrap();

    // 19(b). `note_tools/create.rs::create_many` post-`render_created_batch` `DocClass`
    // revocation on trashed link target: item 0 links to a trashed `AgentMemory` note in `work`
    // (classless `Folder(work)` witness), item 1 fails into `failed_items`; revoking
    // `AgentMemory` before `failed_items`'s `verify_egress_batch_fresh` cut must fail closed
    // with `ResourceNotFound` + empty egress.
    let cm_cl_locked = case.folder("work/cm-cl-locked").await;
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), cm_cl_locked.folder_id.clone(), true)
        .await
        .unwrap();
    let cm_cl_mem = scoped_note(10, 8);
    case.note(work, cm_cl_mem.clone(), "cm-cl-mem", DocClass::AgentMemory)
        .await;
    let cm_cl_args = json!({
        "project": work_handle,
        "notes": [
            {
                "title": "CM Class OK",
                "body": "Links to AgentMemory target.",
                "links": [{"relation": "references", "to": cm_cl_mem}]
            },
            {
                "title": "CM Class Locked",
                "path": "cm-cl-locked",
                "body": "Hits locked folder."
            }
        ]
    });
    let cm_cl_run_id = scoped_run(10, 8);
    let cm_cl_auth = || {
        case.scope
            .auth()
            .for_agent_run(
                cm_cl_run_id.clone(),
                case.scope.scope().space_id.clone(),
                ChatAudience::Personal,
                case.scope.auth().spaces().clone(),
            )
            .unwrap()
    };
    let cm_cl_first = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(cm_cl_auth(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 8),
            },
            "create_notes",
            cm_cl_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        cm_cl_first.structured_content["results"][0]["ok"],
        json!(true)
    );
    assert_eq!(
        cm_cl_first.structured_content["results"][1]["ok"],
        json!(false)
    );
    let mut trash_cm_mem = mutation(
        &case.scope,
        DeleteNote {
            note: cm_cl_mem.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    trash_cm_mem.identity.key = scoped_key(10, 9);
    fixture
        .canonical
        .delete_note(case.scope.clone(), trash_cm_mem)
        .await
        .unwrap();
    let cm_cl_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((100, DocClass::AgentMemory)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let cm_cl_reg = ToolRegistry::new(
        cm_cl_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (cm_cl_arr, cm_cl_rel) = reads.pause_note_metadata_batch_exact();
    let mut cm_cl_replay = Box::pin(cm_cl_reg.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(cm_cl_auth(), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(10, 8),
        },
        "create_notes",
        cm_cl_args,
    ));
    tokio::select! {
        res = &mut cm_cl_replay => panic!("create_notes replay finished before exact_metas pause: {:?}", res.err()),
        arrived = cm_cl_arr => { arrived.unwrap(); }
    }
    cm_cl_ctrl.select_calls.store(99, Ordering::SeqCst);
    cm_cl_rel.send(()).unwrap();
    let (cm_cl_err, cm_cl_egress) = *cm_cl_replay
        .await
        .err()
        .expect("revoking AgentMemory before create_many failed_items cut must fail closed");
    assert_eq!(cm_cl_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        cm_cl_egress.is_empty(),
        "failed trashed-target create_many replay must roll back pre_commit: {cm_cl_egress:?}"
    );
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), cm_cl_locked.folder_id.clone(), false)
        .await
        .unwrap();

    // 20(a). `organize/links/proposal.rs` (`RejectedProposalDelta.required_scope`):
    // item 0 hits empty-delta `SpaceReadOnly` on a `UserDoc` note in a foreign Space where the
    // human owner is `Viewer`, item 1 is a valid `AgentMemory` note in primary `work`; stripping
    // `UserDoc` while `AgentMemory` stays live on both Spaces must collapse item 0 from
    // `SPACE_READ_ONLY` to `RESOURCE_NOT_FOUND` on the unified batch cut.
    let primary_mem_link_id = scoped_note(10, 10);
    case.note(
        work,
        primary_mem_link_id.clone(),
        "primary-mem-link",
        DocClass::AgentMemory,
    )
    .await;
    let viewer_strip_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: shared_cp_work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((4, DocClass::UserDoc)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: true,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let viewer_strip_reg = ToolRegistry::new(
        viewer_strip_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let viewer_strip_auth = case.run(PROPOSAL);
    viewer_strip_auth.taint().mark_external_read();
    let viewer_strip_res = viewer_strip_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(viewer_strip_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 10),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [
                    {"from": shared_user_doc, "relation": "references", "toTitle": "Viewer RO"},
                    {"from": primary_mem_link_id, "relation": "references", "toTitle": "Primary Mem"}
                ]
            }),
        )
        .await
        .expect("link_many proposal with surviving primary AgentMemory item must succeed");
    assert_eq!(
        viewer_strip_res.structured_content["outcome"],
        json!("approvalRequired")
    );
    let viewer_strip_env: Value = serde_json::from_str(
        viewer_strip_res
            .proposal()
            .expect("proposal envelope")
            .envelope(),
    )
    .unwrap();
    assert_eq!(
        viewer_strip_env["action"]["action"][0]["error"],
        json!(DomainError::ResourceNotFound.code()),
        "empty-delta foreign SpaceReadOnly must collapse to RESOURCE_NOT_FOUND when UserDoc is stripped: {viewer_strip_env}"
    );
    assert!(
        viewer_strip_ctrl.select_calls.load(Ordering::SeqCst) >= 5,
        "settle_batch_proposal_egress must evaluate RejectedProposalDelta.required_scope after UserDoc strip"
    );

    // 20(b). `organize/links.rs::single`: demoted `Viewer` replaying a journaled `link` saved
    // for `work` returns `SpaceReadOnly` + empty egress under narrowed `project_only = peer`
    // (parity with fresh calls, zero saved-project oracle), and collapses to `ResourceNotFound`
    // + empty egress when Space consent is fully revoked.
    let lv_src = scoped_note(10, 11);
    case.note(work, lv_src.clone(), "lv-src", DocClass::UserDoc)
        .await;
    let lv_run_id = scoped_run(10, 11);
    let lv_editor_auth = case
        .scope
        .auth()
        .for_agent_run(
            lv_run_id.clone(),
            case.scope.scope().space_id.clone(),
            ChatAudience::Personal,
            case.scope.auth().spaces().clone(),
        )
        .unwrap();
    let lv_args = json!({
        "from": lv_src,
        "relation": "references",
        "toTitle": "Viewer Link Replay"
    });
    case.local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(lv_editor_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 11),
            },
            "link",
            lv_args.clone(),
        )
        .await
        .unwrap();
    let mut lv_viewer_grants = case.scope.auth().spaces().clone();
    if let Some(grant) = lv_viewer_grants.get_mut(&case.scope.scope().space_id) {
        grant.role = SpaceRole::Viewer;
        grant.write_classes.clear();
    }
    let lv_viewer_auth = || {
        case.scope
            .auth()
            .for_agent_run(
                lv_run_id.clone(),
                case.scope.scope().space_id.clone(),
                ChatAudience::Personal,
                lv_viewer_grants.clone(),
            )
            .unwrap()
    };
    let (lv_narrow_reg, lv_narrow_active) =
        registry_with_project_only_flip(fixture, &case.local, peer.clone());
    lv_narrow_active.store(true, Ordering::SeqCst);
    let (lv_ro_err, lv_ro_egress) = *lv_narrow_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(lv_viewer_auth(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 11),
            },
            "link",
            lv_args.clone(),
        )
        .await
        .err()
        .expect("demoted Viewer link replay under narrowed peer must fail");
    assert_eq!(lv_ro_err, PortError::Domain(DomainError::SpaceReadOnly));
    assert!(lv_ro_egress.is_empty());
    let lv_revoked_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: shared_cp_work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(1),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let lv_revoked_reg = ToolRegistry::new(
        lv_revoked_ctrl,
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (lv_rev_err, lv_rev_egress) = *lv_revoked_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(lv_viewer_auth(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 11),
            },
            "link",
            lv_args,
        )
        .await
        .err()
        .expect("demoted Viewer link replay with revoked Space consent must fail closed");
    assert_eq!(lv_rev_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(lv_rev_egress.is_empty());

    // 21. `read_tools/retrieval.rs`: setting `observed_scope` before `record_folder_origin`
    // ensures an empty-delta commits-on-error failure (`BudgetExceeded`) from folder disclosure
    // checks live Space consent via `known_scope` and collapses to `ResourceNotFound` when revoked.
    let ret_bgt_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: shared_cp_work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(1),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let ret_bgt_reg = ToolRegistry::new(
        ret_bgt_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(work.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let ret_bgt_auth = case
        .scope
        .auth()
        .for_agent_run(
            scoped_run(10, 12),
            case.scope.scope().space_id.clone(),
            ChatAudience::Personal,
            case.scope.auth().spaces().clone(),
        )
        .unwrap();
    let (ret_bgt_err, ret_bgt_egress) = *ret_bgt_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(ret_bgt_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 12),
            },
            "search",
            json!({"query": "anything", "project": work_handle}),
        )
        .await
        .err()
        .expect("empty-delta folder disclosure BudgetExceeded after revocation must fail closed");
    assert_eq!(
        ret_bgt_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(ret_bgt_egress.is_empty());
    assert!(
        ret_bgt_ctrl.select_calls.load(Ordering::SeqCst) >= 2,
        "settle_rejected_error_egress must invoke live known_scope verification when record_folder_origin fails"
    );

    // 22. `note_tools/create.rs::execute` + `create_many`: post-write `AuthenticationFailed`
    // under narrowed consent must NOT collapse to per-item `ResourceNotFound` (which would
    // continue executing item 1); it must preserve `AuthenticationFailed` and abort the batch.
    let af_cm_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(2),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let af_cm_reg = ToolRegistry::new(
        af_cm_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    reads.create_note_at_calls.store(0, Ordering::SeqCst);
    *reads.fail_next_create_domain.lock().unwrap() = Some(DomainError::AuthenticationFailed);
    let (af_cm_err, af_cm_egress) = *af_cm_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(10, 13),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(10, 13),
            },
            "create_notes",
            json!({
                "project": work_handle,
                "notes": [
                    {"title": "AuthFail Item 0", "body": "Body 0"},
                    {"title": "AuthFail Item 1", "body": "Body 1"}
                ]
            }),
        )
        .await
        .err()
        .expect("AuthenticationFailed on item 0 must abort create_notes batch");
    assert_eq!(
        af_cm_err,
        PortError::Domain(DomainError::AuthenticationFailed)
    );
    assert!(af_cm_egress.is_empty());
    assert!(
        reads.fail_next_create_domain.lock().unwrap().is_none(),
        "create_note_at fault must have been consumed on item 0"
    );
    assert_eq!(
        reads.create_note_at_calls.load(Ordering::SeqCst),
        1,
        "AuthenticationFailed on item 0 must abort before attempting item 1"
    );
    assert_eq!(
        af_cm_ctrl.select_calls.load(Ordering::SeqCst),
        2,
        "AuthenticationFailed must short-circuit without post-failure select_provider RPCs"
    );

    // 23. `mcp/mod.rs` (`egress_allowed_for_space` + `SpaceFreshCut::notes`): a project-pinned
    // `Keeper` with Space-wide provider consent reading a Space-root `readonly_abilities` Skill
    // (> 32 KiB -> `BudgetExceeded`) must preserve `BudgetExceeded` and its `NoteEgressWitness`
    // while consent stays Space-wide, and roll back to `ResourceNotFound` + empty egress when
    // provider consent narrows mid-call to `project_only = Some(work)`.
    let mut root_sk_cmd = mutation(
        &case.scope,
        EnsureFolderPath {
            base: None,
            path: ".abilities".into(),
        },
    );
    root_sk_cmd.identity.key = scoped_key(10, 14);
    let root_sk_dir = fixture
        .canonical
        .ensure_folder_path(case.scope.clone(), root_sk_cmd)
        .await
        .unwrap()
        .folder;
    let kp_big_skill_id = scoped_note(10, 14);
    let kp_big_skill_ref = notarium_core::model::NoteRef {
        space_id: case.scope.scope().space_id.clone(),
        note_id: kp_big_skill_id.clone(),
    };
    let big_body = "x".repeat(33 * 1024);
    let mut kp_big_cmd = mutation(
        &case.scope,
        CreateNote {
            note: kp_big_skill_id.clone(),
            parent: Some(root_sk_dir.folder_id.clone()),
            slug: "kp-big-role".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: format!(
                "---\nkind: role\nname: kp-big-role\ndescription: Oversized pinned role\n---\n{big_body}\n"
            ),
        },
    );
    kp_big_cmd.identity.key = scoped_key(10, 15);
    fixture
        .canonical
        .create_note(case.scope.clone(), kp_big_cmd)
        .await
        .unwrap();
    let kp_approval = fixture
        .control
        .schedule_ability_candidate(
            fixture.human.clone(),
            ScheduleAbilitySelection {
                space: case.scope.scope().space_id.clone(),
                project: Some(work.clone()),
                role: AbilityIdentity::Note {
                    note: kp_big_skill_ref.clone(),
                },
            },
        )
        .await
        .unwrap();
    let kp_now_ms = fixture.storage.clock.0.load(Ordering::SeqCst);
    let kp_slot_secs = (kp_now_ms / 1000) - ((kp_now_ms / 1000).rem_euclid(3600));
    let kp_slot = notarium_core::value::Timestamp::from_unix_parts(kp_slot_secs, 0).unwrap();
    let kp_sched_id = ScheduleId::from_bytes([10, 14, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let mut kp_sched_id_cmd = identity(fixture, &fixture.human, 14).await;
    kp_sched_id_cmd.key = scoped_key(10, 18);
    let kp_created_sched = fixture
        .control
        .create_schedule(
            fixture.human.clone(),
            AccountMutation {
                identity: kp_sched_id_cmd,
                input: CreateSchedule {
                    id: kp_sched_id.clone(),
                    definition: ScheduleDefinition {
                        space: case.scope.scope().space_id.clone(),
                        project: Some(work.clone()),
                        title: "Oversized Space-Root Role Keeper".into(),
                        init_prompt: "Run review.".into(),
                        cron: "0 0 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: kp_approval.approved_role.clone(),
                        limits: notarium_core::ports::control::RunLimits::default(),
                    },
                    approved_skills: kp_approval.approved_skills.clone(),
                    next_slot: kp_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap();
    let kp_sched_maint = MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
        budget: budget(),
    };
    let ScheduleClaim::Claimed {
        context: kp_keeper_ctx,
        ..
    } = fixture
        .control
        .claim_schedule(
            kp_sched_maint,
            ClaimSchedule {
                schedule: kp_sched_id,
                slot: kp_slot,
                current_role: kp_approval.approved_role.clone(),
                expected: kp_created_sched.value.revision,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected project-pinned Keeper schedule claim to succeed");
    };
    let kp_keeper_auth = kp_keeper_ctx.auth().clone();
    let (kp_ok_err, kp_ok_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(kp_keeper_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: Some(work.clone()),
                },
                request_key: scoped_key(10, 16),
            },
            "get_ability",
            json!({"ref": "kp-big-role"}),
        )
        .await
        .err()
        .expect("oversized Space-root pinned skill for project-pinned Keeper must fail with BudgetExceeded");
    assert!(
        matches!(
            &kp_ok_err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "live Space-wide consent for project-pinned Keeper must preserve BudgetExceeded: {kp_ok_err:?}"
    );
    assert!(
        kp_ok_egress
            .notes
            .iter()
            .any(|w| w.reference == kp_big_skill_ref && w.project.is_none()),
        "BudgetExceeded on Space-root pinned skill must retain NoteEgressWitness: {kp_ok_egress:?}"
    );
    let kp_narrow_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(2),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let kp_narrow_reg = ToolRegistry::new(
        kp_narrow_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (kp_rev_err, kp_rev_egress) = *kp_narrow_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(kp_keeper_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: Some(work.clone()),
                },
                request_key: scoped_key(10, 17),
            },
            "get_ability",
            json!({"ref": "kp-big-role"}),
        )
        .await
        .err()
        .expect("mid-call project_only narrowing for Keeper Space-root skill must fail closed");
    assert_eq!(kp_rev_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        kp_rev_egress.is_empty(),
        "narrowed Keeper Space-root skill must roll back NoteEgressWitness: {kp_rev_egress:?}"
    );
    assert!(
        kp_narrow_ctrl.select_calls.load(Ordering::SeqCst) >= 3,
        "narrowing must happen on post-read settlement re-confine (select_calls >= 3)"
    );

    // 24. `note_tools.rs::move_note_to`: post-write `AuthenticationFailed` under narrowed
    // consent must preserve `AuthenticationFailed` with empty egress instead of collapsing
    // to `ResourceNotFound`.
    let mv_af_note = scoped_note(11, 1);
    case.note(work, mv_af_note.clone(), "mv-af-note", DocClass::UserDoc)
        .await;
    let mv_af_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mv_af_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: mv_af_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let mv_af_reg = ToolRegistry::new(
        mv_af_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (mv_af_arr, mv_af_rel) = reads.pause_note_move();
    let mut mv_af_pending = Box::pin(
        mv_af_reg.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(11, 1),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 1),
            },
            "move_note",
            json!({
                "ref": mv_af_note,
                "toFolder": "work/mv-af-dest",
            }),
        ),
    );
    tokio::select! {
        res = &mut mv_af_pending => panic!("move_note finished before pause_note_move: {:?}", res.err()),
        arrived = mv_af_arr => { arrived.unwrap(); }
    }
    let mv_af_before = mv_af_ctrl.select_calls.load(Ordering::SeqCst);
    mv_af_active.store(true, Ordering::SeqCst);
    *reads.fail_next_move_domain.lock().unwrap() = Some(DomainError::AuthenticationFailed);
    mv_af_rel.send(()).unwrap();
    let (mv_af_err, mv_af_egress) = *mv_af_pending
        .await
        .err()
        .expect("move_note_to AuthenticationFailed under narrowed consent must fail");
    assert_eq!(
        mv_af_err,
        PortError::Domain(DomainError::AuthenticationFailed)
    );
    assert!(mv_af_egress.is_empty());
    assert!(
        reads.fail_next_move_domain.lock().unwrap().is_none(),
        "move_note_to fault must have been consumed"
    );
    assert_eq!(
        mv_af_ctrl.select_calls.load(Ordering::SeqCst),
        mv_af_before,
        "AuthenticationFailed must short-circuit without post-failure select_provider RPCs"
    );

    // 25(a). `organize/folders.rs::map_folder_error`: a Space-wide `rename_folder` failing
    // with `SpaceReadOnly` due to a write-locked nested project must fail closed to
    // `ResourceNotFound` + empty egress when provider consent narrows to the parent project
    // `work` mid-call (executed_space_wide == true must not skip space_projects verification).
    let np_parent = case.folder("work/np-ro-parent").await;
    let np_child = case.folder("work/np-ro-parent/nested-ro").await;
    case.mark(&np_child, "nested-ro").await;
    let np_ro_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let np_ro_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: np_ro_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let np_ro_reg = ToolRegistry::new(
        np_ro_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (np_ro_arr, np_ro_rel) = reads.pause_folder_write();
    let mut np_ro_pending = Box::pin(
        np_ro_reg.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(11, 2),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 2),
            },
            "rename_folder",
            json!({
                "project": work_handle,
                "folder": "work/np-ro-parent",
                "name": "np-ro-parent-renamed",
            }),
        ),
    );
    tokio::select! {
        res = &mut np_ro_pending => panic!("rename_folder finished before pause_folder_write: {:?}", res.err()),
        arrived = np_ro_arr => { arrived.unwrap(); }
    }
    let np_ro_before = np_ro_ctrl.select_calls.load(Ordering::SeqCst);
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), np_child.folder_id.clone(), true)
        .await
        .unwrap();
    np_ro_active.store(true, Ordering::SeqCst);
    np_ro_rel.send(()).unwrap();
    let (np_ro_err, np_ro_egress) = *np_ro_pending
        .await
        .err()
        .expect("Space-wide rename_folder hitting locked nested project after narrowing to work must fail closed");
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), np_child.folder_id.clone(), false)
        .await
        .unwrap();
    let _ = np_parent;
    assert_eq!(np_ro_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        np_ro_egress.is_empty(),
        "narrowed Space-wide rename_folder failure must roll back egress: {np_ro_egress:?}"
    );
    assert!(
        np_ro_ctrl.select_calls.load(Ordering::SeqCst) > np_ro_before,
        "narrowing must occur during map_folder_error re-confine"
    );

    // 25(b). `note_tools.rs::witness_commit_note_error`: strictly revert-sensitive checks with
    // `space_metadata_probed == false` so `space_metadata_probed` cannot mask `base_allowed` or
    // `PathConflict` `target.parent`:
    //   (1) Space-wide `move_note` within `work` (`dest.base == None`, `space_metadata_probed == false`)
    //       hitting `RevisionConflict` must fail closed on `base_allowed` when narrowed to `work`.
    //   (2) Space-wide `move_note` into a folder that is ordinary at plan time (`space_metadata_probed
    //       == false`) and concurrently marked as a nested project before `move_note_to` hits
    //       `PathConflict` must fail closed with empty egress when narrowed to `work`.
    let _np_pc_same_dir = case.folder("work/np-pc-same-dir").await;
    let np_pc_rev_src = scoped_note(11, 2);
    case.note(
        work,
        np_pc_rev_src.clone(),
        "np-pc-rev-src",
        DocClass::UserDoc,
    )
    .await;
    let np_pc_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let np_pc_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: np_pc_active.clone(),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let np_pc_reg = ToolRegistry::new(
        np_pc_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (np_rev_arr, np_rev_rel) = reads.pause_note_move();
    let mut np_rev_pending = Box::pin(
        np_pc_reg.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(11, 2),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 2),
            },
            "move_note",
            json!({
                "ref": np_pc_rev_src,
                "toFolder": "work/np-pc-same-dir",
            }),
        ),
    );
    tokio::select! {
        res = &mut np_rev_pending => panic!("move_note finished before pause_note_move: {:?}", res.err()),
        arrived = np_rev_arr => { arrived.unwrap(); }
    }
    let np_rev_before = np_pc_ctrl.select_calls.load(Ordering::SeqCst);
    *reads.fail_next_move_domain.lock().unwrap() = Some(DomainError::RevisionConflict {
        current: RevisionId::from_bytes([99; 16]),
        lineage: None,
    });
    np_pc_active.store(true, Ordering::SeqCst);
    np_rev_rel.send(()).unwrap();
    let (np_rev_err, np_rev_egress) = *np_rev_pending
        .await
        .err()
        .expect("Space-wide move_note RevisionConflict (space_metadata_probed=false) narrowed to work must fail closed on base_allowed");
    assert_eq!(np_rev_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        np_rev_egress.is_empty(),
        "narrowed Space-wide move_note RevisionConflict must emit empty egress: {np_rev_egress:?}"
    );
    assert!(
        np_pc_ctrl.select_calls.load(Ordering::SeqCst) > np_rev_before,
        "narrowing must occur during witness_commit_note_error re-confine"
    );

    // #25(b)(2): keep `dest.base == Some(work)` valid under `primary_project: Some(work)`
    // so `base_allowed` passes, hit a real `PathConflict` whose `target.parent` is
    // `np_pc_nested`, then move `np_pc_nested` out to `peer` and recreate a fresh `work/np-pc-nested`
    // so nearest-live path lookup succeeds while checking `target.parent` by ID fails closed.
    let np_pc_nested = case.folder("work/np-pc-nested").await;
    case.note(
        &np_pc_nested,
        scoped_note(11, 22),
        "dup-nested-slug",
        DocClass::UserDoc,
    )
    .await;
    let np_pc_src = scoped_note(11, 3);
    case.note(
        work,
        np_pc_src.clone(),
        "dup-nested-slug",
        DocClass::UserDoc,
    )
    .await;
    let np_pc_pin_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let np_pc_pin_reg = make_settlement_reg(
        fixture,
        np_pc_pin_ctrl.clone(),
        default_settlement_catalog(fixture),
    );
    let (np_pc_arr, np_pc_rel) = reads.pause_after_note_write();
    let mut np_pc_pending = Box::pin(
        np_pc_pin_reg.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(11, 3),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: Some(work.clone()),
                },
                request_key: scoped_key(11, 3),
            },
            "move_note",
            json!({
                "ref": np_pc_src,
                "toFolder": "work/np-pc-nested",
            }),
        ),
    );
    tokio::select! {
        res = &mut np_pc_pending => panic!("move_note finished before pause_after_note_write: {:?}", res.err()),
        arrived = np_pc_arr => { arrived.unwrap(); }
    }
    let np_pc_before = np_pc_pin_ctrl.select_calls.load(Ordering::SeqCst);
    // Move original `target.parent` into `peer` and recreate a fresh `work/np-pc-nested`
    // in `work` so path re-resolution finds a live folder inside `work` while `target.parent`
    // points to the moved folder in `peer`.
    let orig_nested_snap = fixture
        .canonical
        .resolve_folder_path(
            case.scope.clone(),
            Some(np_pc_nested.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let mut move_nested_cmd = mutation(
        &case.scope,
        notarium_core::ports::MoveFolder {
            folder: np_pc_nested.folder_id.clone(),
            new_parent: Some(peer.folder_id.clone()),
        },
    );
    move_nested_cmd.preconditions.revision = Some(orig_nested_snap.revision);
    move_nested_cmd.identity.key = scoped_key(11, 23);
    fixture
        .canonical
        .move_folder(case.scope.clone(), move_nested_cmd)
        .await
        .unwrap();
    let _replacement_nested = case.folder("work/np-pc-nested").await;
    np_pc_rel.send(()).unwrap();
    let (np_pc_err, np_pc_egress) = *np_pc_pending
        .await
        .err()
        .expect("project-confined move_note hitting PathConflict whose target.parent moved to peer must fail closed");
    assert_eq!(np_pc_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        np_pc_egress.is_empty(),
        "move_note PathConflict with moved target.parent must emit empty egress: {np_pc_egress:?}"
    );
    assert!(
        np_pc_pin_ctrl.select_calls.load(Ordering::SeqCst) > np_pc_before,
        "witness_commit_note_error must re-confine while inspecting target.parent"
    );

    // 26(a). `organize/links.rs::many`: deferring `survived_egress` merge until the
    // `planning_failed` cut prevents a revoked `accepted_failed` UserDoc witness from
    // poisoning a committed AgentMemory item or surviving in output egress.
    let lm_def_plan_locked = case.folder("work/lm-def-plan-locked").await;
    let lm_def_ok = scoped_note(11, 4);
    let lm_def_fail = scoped_note(11, 5);
    let lm_def_plan_fail = scoped_note(11, 6);
    case.note(work, lm_def_ok.clone(), "lm-def-ok", DocClass::AgentMemory)
        .await;
    case.note(work, lm_def_fail.clone(), "lm-def-fail", DocClass::UserDoc)
        .await;
    case.note(
        &lm_def_plan_locked,
        lm_def_plan_fail.clone(),
        "lm-def-plan-fail",
        DocClass::AgentMemory,
    )
    .await;
    fixture
        .canonical
        .set_folder_write_lock(
            case.scope.clone(),
            lm_def_plan_locked.folder_id.clone(),
            true,
        )
        .await
        .unwrap();
    let lm_def_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((6, DocClass::UserDoc)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let lm_def_reg = ToolRegistry::new(
        lm_def_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let lm_def_spaces = std::collections::BTreeMap::from([(
        case.scope.scope().space_id.clone(),
        case.scope.auth().spaces()[&case.scope.scope().space_id].clone(),
    )]);
    *reads.fail_link_many_item_domain.lock().unwrap() = Some((1, DomainError::SpaceReadOnly));
    let lm_def_out = lm_def_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(11, 4),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            lm_def_spaces,
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 4),
            },
            "link_many",
            json!({
                "links": [
                    {"from": lm_def_ok, "relation": "references", "toTitle": "LmDefOkTarget"},
                    {"from": lm_def_fail, "relation": "references", "toTitle": "LmDefFailTarget"},
                    {"from": lm_def_plan_fail, "relation": "references", "toTitle": "LmDefPlanLocked"}
                ]
            }),
        )
        .await
        .expect("committed AgentMemory item must survive when UserDoc accepted_failed item collapses at planning_failed cut");
    fixture
        .canonical
        .set_folder_write_lock(
            case.scope.clone(),
            lm_def_plan_locked.folder_id.clone(),
            false,
        )
        .await
        .unwrap();
    assert!(
        reads.fail_link_many_item_domain.lock().unwrap().is_none(),
        "injected SpaceReadOnly for item 1 must have been consumed"
    );
    assert_eq!(
        lm_def_ctrl.select_calls.load(Ordering::SeqCst),
        7,
        "UserDoc strip must fire exactly at the final planning_failed batch cut (call 6 of 7)"
    );
    let lm_def_results = lm_def_out.structured_content["results"].as_array().unwrap();
    assert_eq!(lm_def_results[0]["ok"], json!(true));
    assert_eq!(lm_def_results[1]["ok"], json!(false));
    assert_eq!(lm_def_results[1]["error"], json!("resource_not_found"));
    assert_eq!(lm_def_results[2]["ok"], json!(false));
    assert_eq!(lm_def_results[2]["error"], json!("space_read_only"));
    assert!(
        lm_def_out
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == lm_def_ok),
        "committed AgentMemory witness must remain: {:?}",
        lm_def_out.egress
    );
    assert!(
        !lm_def_out
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == lm_def_fail),
        "collapsed UserDoc accepted_failed witness must not leak into egress: {:?}",
        lm_def_out.egress
    );

    // 26(b). `note_tools/create.rs::create_one` + `organize::resolve`: strictly revert-sensitive
    // test with `placement.space_metadata_probed == false` proving `create_one` propagates
    // `failed_scope.link_target_scopes` (recorded in `organize::resolve` BEFORE `metadata_snapshot`)
    // into `settle_pre_commit_error_delta_checked`, collapsing an empty-delta `BudgetExceeded`
    // when `AgentMemory` consent is stripped while `UserDoc` + `work` stay live.
    let co_am_target = scoped_note(11, 23);
    case.note(
        work,
        co_am_target.clone(),
        "co-am-target",
        DocClass::AgentMemory,
    )
    .await;
    let co_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: work.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((2, DocClass::AgentMemory)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let co_reg = ToolRegistry::new(
        co_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (co_meta_arr1, co_meta_rel1) = reads.pause_note_metadata();
    let mut co_pending = Box::pin(
        co_reg.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(11, 5),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 5),
            },
            "create_note",
            json!({
                "project": work_handle,
                "title": "Link Target Scope Draft",
                "body": "Body",
                "links": [{"relation": "references", "to": co_am_target}],
            }),
        ),
    );
    // Pause 1 is inside `placement` precheck; let it complete with `space_metadata_probed == false`.
    tokio::select! {
        res = &mut co_pending => panic!("create_note finished before placement link metadata pause: {:?}", res.err()),
        arrived = co_meta_arr1 => { arrived.unwrap(); }
    }
    let (co_meta_arr2, co_meta_rel2) = reads.pause_note_metadata();
    co_meta_rel1.send(()).unwrap();
    // Pause 2 is inside `prepare_links_journaled` right after `admit_provider_note_read` recorded
    // `(Some(work), AgentMemory)` in `failed_scope.link_target_scopes`.
    tokio::select! {
        res = &mut co_pending => panic!("create_note finished before prepare_links_journaled metadata pause: {:?}", res.err()),
        arrived = co_meta_arr2 => { arrived.unwrap(); }
    }
    *reads.fail_note_metadata_for.lock().unwrap() = Some((
        co_am_target.clone(),
        DomainError::validation(ValidationReason::BudgetExceeded),
    ));
    co_meta_rel2.send(()).unwrap();
    let (co_err, co_egress) = *co_pending
        .await
        .err()
        .expect("empty-delta BudgetExceeded on stripped AgentMemory link target must fail closed");
    assert!(
        reads.fail_note_metadata_for.lock().unwrap().is_none(),
        "fail_note_metadata_for must have fired in prepare_links_journaled"
    );
    assert_eq!(co_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        co_egress.is_empty(),
        "stripped AgentMemory link target settlement must emit empty egress: {co_egress:?}"
    );
    assert!(
        co_ctrl.select_calls.load(Ordering::SeqCst) >= 3,
        "settle_pre_commit_error_delta_checked must re-confine after AgentMemory strip"
    );

    // 27(a). `organize/links/proposal.rs`: O(S) provider selection across multi-item
    // `link_many` proposals targeting the same foreign Space (no O(N) invalidation amplification).
    let mut os_notes = Vec::new();
    for idx in 0..4u8 {
        let note_id = scoped_note(11, 10 + idx);
        let mut cmd = mutation(
            shared,
            CreateNote {
                note: note_id.clone(),
                parent: Some(shared_ok_dir.folder_id.clone()),
                slug: format!("shared-os-{idx}"),
                class: DocClass::AgentMemory,
                folder_page: false,
                carrier: format!("# Shared OS {idx}\n\nBody.\n"),
            },
        );
        cmd.identity.key = scoped_key(11, 10 + idx);
        fixture
            .canonical
            .create_note(shared.clone(), cmd)
            .await
            .unwrap();
        os_notes.push(note_id);
    }
    let os_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let os_reg = ToolRegistry::new(
        os_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let shared_two_spaces = || {
        let full = case.run(PROPOSAL);
        let spaces = std::collections::BTreeMap::from([
            (
                case.scope.scope().space_id.clone(),
                full.spaces()[&case.scope.scope().space_id].clone(),
            ),
            (
                shared.scope().space_id.clone(),
                full.spaces()[&shared.scope().space_id].clone(),
            ),
        ]);
        case.scope
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([PROPOSAL; 16]),
                case.scope.scope().space_id.clone(),
                ChatAudience::Personal,
                spaces,
            )
            .unwrap()
    };
    let os_out = os_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(shared_two_spaces(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 14),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": os_notes.iter().enumerate().map(|(i, id)| json!({
                    "from": id,
                    "relation": "references",
                    "toTitle": format!("Shared OS Target {i}")
                })).collect::<Vec<_>>()
            }),
        )
        .await
        .expect("4-item link_many proposal in one foreign Space must succeed");
    assert_eq!(
        os_out.structured_content["outcome"],
        json!("approvalRequired")
    );
    assert_eq!(
        os_ctrl.select_calls.load(Ordering::SeqCst),
        7,
        "4-item link_many in one foreign Space must select provider O(S) times (7 across foreign + primary binding.source, not O(N)=10)"
    );

    // 27(b). `organize/links/proposal.rs`: rejected item with non-empty AgentMemory-only
    // target delta and `item_required_scope = UserDoc` must still check `required_scope`
    // during `settle_batch_proposal_egress` and drop its target witness when `UserDoc`
    // is revoked (while keeping the Ready AgentMemory item).
    let lp_ud_src = scoped_note(11, 15);
    let lp_am_target = scoped_note(11, 16);
    for (k, id, slug, class, title) in [
        (15u8, &lp_ud_src, "lp-ud-src", DocClass::UserDoc, "LpUdSrc"),
        (
            16u8,
            &lp_am_target,
            "lp-am-target",
            DocClass::AgentMemory,
            "LpAmTarget",
        ),
    ] {
        let mut cmd = mutation(
            shared,
            CreateNote {
                note: id.clone(),
                parent: Some(shared_ok_dir.folder_id.clone()),
                slug: slug.into(),
                class,
                folder_page: false,
                carrier: format!("# {title}\n\nBody.\n"),
            },
        );
        cmd.identity.key = scoped_key(11, k);
        fixture
            .canonical
            .create_note(shared.clone(), cmd)
            .await
            .unwrap();
    }
    let lp_req_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: None,
        strip_class_after_selects: Some((4, DocClass::UserDoc)),
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let lp_req_reg = ToolRegistry::new(
        lp_req_ctrl.clone(),
        Arc::new(SystemAbilityCatalog::new(Arc::new(
            fixture.canonical.clone(),
        ))),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    *reads.fail_note_metadata_for.lock().unwrap() = Some((
        lp_ud_src.clone(),
        DomainError::validation(ValidationReason::BudgetExceeded),
    ));
    let lp_req_out = lp_req_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(shared_two_spaces(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 18),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [
                    {"from": os_notes[0], "relation": "references", "toTitle": "Ready Am Target"},
                    {"from": lp_ud_src, "relation": "references", "to": lp_am_target}
                ]
            }),
        )
        .await
        .expect(
            "Ready AgentMemory item must survive while UserDoc-sourced rejected item collapses",
        );
    assert!(
        reads.fail_note_metadata_for.lock().unwrap().is_none(),
        "injected BudgetExceeded on lp_ud_src metadata snapshot must have been consumed"
    );
    assert_eq!(
        lp_req_ctrl.select_calls.load(Ordering::SeqCst),
        7,
        "UserDoc strip must fire at settle_batch_proposal_egress (total 7 selects across foreign + primary binding.source)"
    );
    assert_eq!(
        lp_req_out.structured_content["outcome"],
        json!("approvalRequired")
    );
    assert!(
        lp_req_out
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == os_notes[0]),
        "Ready AgentMemory witness must remain: {:?}",
        lp_req_out.egress
    );
    assert!(
        !lp_req_out
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == lp_am_target),
        "target AgentMemory witness from revoked UserDoc-sourced rejected item must be dropped: {:?}",
        lp_req_out.egress
    );

    // 28(a). `mcp/mod.rs::RejectedKnownScope` + `read_tools/retrieval.rs`: same-Space
    // `project_only = peer` narrowing (keeping the Space itself live) must collapse an
    // empty-delta `FolderDisclosureBudget` `BudgetExceeded` on `work` to `ResourceNotFound`.
    let same_sp_ret_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(1),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let same_sp_ret_reg = ToolRegistry::new(
        same_sp_ret_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(work.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (same_sp_ret_err, same_sp_ret_egress) = *same_sp_ret_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(11, 19),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 19),
            },
            "search",
            json!({"query": "anything", "project": work_handle}),
        )
        .await
        .err()
        .expect("same-Space narrowing to peer must collapse work FolderDisclosureBudget failure");
    assert_eq!(
        same_sp_ret_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(same_sp_ret_egress.is_empty());
    assert!(
        same_sp_ret_ctrl.select_calls.load(Ordering::SeqCst) >= 2,
        "known_scope live verification must run on same-Space narrowing"
    );

    // 28(b). `mcp/ability_tools.rs`: empty-delta `FolderDisclosureBudget` on `list_abilities`
    // targeting `work` must collapse to `ResourceNotFound` when consent narrows to `peer`.
    let ab_bgt_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(1),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let ab_bgt_reg = ToolRegistry::new(
        ab_bgt_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(work.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let (ab_bgt_err, ab_bgt_egress) = *ab_bgt_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    case.scope
                        .auth()
                        .for_agent_run(
                            scoped_run(11, 20),
                            case.scope.scope().space_id.clone(),
                            ChatAudience::Personal,
                            case.scope.auth().spaces().clone(),
                        )
                        .unwrap(),
                    budget(),
                ),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(11, 20),
            },
            "list_abilities",
            json!({"project": work_handle}),
        )
        .await
        .err()
        .expect("same-Space narrowing to peer must collapse list_abilities FolderDisclosureBudget");
    assert_eq!(ab_bgt_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(ab_bgt_egress.is_empty());
    assert!(
        ab_bgt_ctrl.select_calls.load(Ordering::SeqCst) >= 2,
        "AbilityErrorWitnesses::finish_error must verify observed_scope on empty delta"
    );

    // 28(c). `mcp/session.rs::settle_catalog_list_error`: empty-delta `FolderDisclosureBudget`
    // in `get_my_projects` for a project-pinned caller (`work`) must collapse to
    // `ResourceNotFound` when provider consent narrows to `peer`.
    let sess_bgt_ctrl = Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(case.local.provider.clone())),
        project_only: peer.clone(),
        active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        flip_after_selects: Some(1),
        strip_class_after_selects: None,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let sess_bgt_reg = ToolRegistry::new(
        sess_bgt_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(work.clone()),
        ),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    );
    let sess_bgt_auth = case
        .scope
        .auth()
        .for_agent_run(
            scoped_run(11, 21),
            case.scope.scope().space_id.clone(),
            ChatAudience::Personal,
            case.scope.auth().spaces().clone(),
        )
        .unwrap()
        .restrict_to_project(work)
        .unwrap();
    let (sess_bgt_err, sess_bgt_egress) = *sess_bgt_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(sess_bgt_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: Some(work.clone()),
                },
                request_key: scoped_key(11, 21),
            },
            "get_my_projects",
            json!({}),
        )
        .await
        .err()
        .expect("empty-delta FolderDisclosureBudget in get_my_projects after narrowing must fail closed");
    assert_eq!(
        sess_bgt_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(sess_bgt_egress.is_empty());
    assert!(
        sess_bgt_ctrl.select_calls.load(Ordering::SeqCst) >= 2,
        "settle_catalog_list_error must verify failed_scope on empty delta"
    );
    let _ = peer_handle;
    let _ = shared_cp_work;
    kp_keeper_auth
}

fn make_settlement_ctx(
    case: &Case<'_>,
    ns: u8,
    id: u8,
    prov: &LoopbackProvider,
) -> McpInvocationContext {
    McpInvocationContext {
        account: AccountContext::new(
            case.scope
                .auth()
                .for_agent_run(
                    scoped_run(ns, id),
                    case.scope.scope().space_id.clone(),
                    ChatAudience::Personal,
                    case.scope.auth().spaces().clone(),
                )
                .unwrap(),
            budget(),
        ),
        target: EgressTarget::InAppProvider {
            provider: prov.resource.id.clone(),
            model: prov.model.clone(),
            primary_project: None,
        },
        request_key: scoped_key(ns, id),
    }
}

fn make_settlement_ctrl(
    prov: &LoopbackProvider,
    project_only: FolderRef,
    active: Arc<std::sync::atomic::AtomicBool>,
    flip_after_selects: Option<usize>,
    strip_class_after_selects: Option<(usize, DocClass)>,
) -> Arc<ProjectOnlySelectControl> {
    Arc::new(ProjectOnlySelectControl {
        inner: Arc::new(ControlPlane::new(prov.provider.clone())),
        project_only,
        active,
        flip_after_selects,
        strip_class_after_selects,
        select_calls: AtomicUsize::new(0),
        inspect_calls: Arc::new(AtomicUsize::new(0)),
        force_memory_readonly: false,
        force_readonly_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        restrict_project_on_fence: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    })
}

fn make_settlement_reg(
    fixture: &RuntimeFixture,
    ctrl: Arc<dyn ControlPort>,
    catalog: Arc<dyn ControlCatalogPort>,
) -> ToolRegistry {
    ToolRegistry::new(
        ctrl,
        catalog,
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        fixture.control.clone(),
    )
}

struct DelegatingControl {
    inner: Arc<dyn ControlPort>,
    second_space_fault: Option<(Arc<std::sync::Mutex<Vec<SpaceId>>>, bool)>,
    fail_memory_inspect_readonly: bool,
    fail_fence_space: Option<SpaceId>,
    fail_next_bootstrap_auth: Arc<std::sync::atomic::AtomicBool>,
    strip_skill_on: Option<Arc<std::sync::atomic::AtomicBool>>,
    select_space_fault: std::sync::Mutex<Option<(SpaceId, ValidationReason, bool)>>,
    override_select_scope: Option<notarium_core::model::HistoryScope>,
    swapped_select_calls: Arc<AtomicUsize>,
    list_spaces_calls: Arc<AtomicUsize>,
    select_calls: Arc<AtomicUsize>,
    get_episode_calls: Arc<AtomicUsize>,
    episode_project_hint_calls: Arc<AtomicUsize>,
    recorded_dedup: Arc<std::sync::Mutex<Vec<McpDedupKey>>>,
    aborted_dedup: Arc<std::sync::Mutex<Vec<CommandKey>>>,
    override_mcp_dedup_safe_result: std::sync::Mutex<Option<String>>,
}

impl DelegatingControl {
    fn new(inner: Arc<dyn ControlPort>) -> Self {
        Self {
            inner,
            second_space_fault: None,
            fail_memory_inspect_readonly: false,
            fail_fence_space: None,
            fail_next_bootstrap_auth: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            strip_skill_on: None,
            select_space_fault: std::sync::Mutex::new(None),
            override_select_scope: None,
            swapped_select_calls: Arc::new(AtomicUsize::new(0)),
            list_spaces_calls: Arc::new(AtomicUsize::new(0)),
            select_calls: Arc::new(AtomicUsize::new(0)),
            get_episode_calls: Arc::new(AtomicUsize::new(0)),
            episode_project_hint_calls: Arc::new(AtomicUsize::new(0)),
            recorded_dedup: Arc::new(std::sync::Mutex::new(Vec::new())),
            aborted_dedup: Arc::new(std::sync::Mutex::new(Vec::new())),
            override_mcp_dedup_safe_result: std::sync::Mutex::new(None),
        }
    }
}

impl ControlPort for DelegatingControl {
    delegate_control_port_common!();
    fn lookup_mcp_dedup(
        &self,
        ctx: AccountContext,
        key: McpDedupKey,
    ) -> PortFuture<'_, Option<McpDedupHit>> {
        let override_result = self.override_mcp_dedup_safe_result.lock().unwrap().take();
        let fut = self.inner.lookup_mcp_dedup(ctx, key);
        Box::pin(async move {
            let mut hit = fut.await?;
            if let (Some(h), Some(fake)) = (hit.as_mut(), override_result) {
                h.safe_result = fake;
            }
            Ok(hit)
        })
    }
    fn list_spaces(
        &self,
        ctx: AccountContext,
        page: ControlPageRequest,
    ) -> PortFuture<'_, ControlPage<AccessibleSpace>> {
        self.list_spaces_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list_spaces(ctx, page)
    }
    fn get_episode(&self, ctx: AccountContext, episode: EpisodeId) -> PortFuture<'_, AgentEpisode> {
        self.get_episode_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_episode(ctx, episode)
    }
    fn episode_project_hint(
        &self,
        ctx: AccountContext,
        episode: EpisodeId,
    ) -> PortFuture<'_, Option<FolderRef>> {
        self.episode_project_hint_calls
            .fetch_add(1, Ordering::SeqCst);
        self.inner.episode_project_hint(ctx, episode)
    }
    fn fence_canonical_effect(
        &self,
        auth: EngineAuthContext,
        scope: SpaceContext,
        effect: CanonicalEffect,
    ) -> PortFuture<'_, SpaceContext> {
        if self.fail_fence_space.as_ref() == Some(&scope.scope().space_id) {
            return Box::pin(async { Err(DomainError::AuthenticationFailed.into()) });
        }
        self.inner.fence_canonical_effect(auth, scope, effect)
    }
    fn revalidate_proposal_human(
        &self,
        ctx: AccountContext,
        access: notarium_core::auth::ProposalHumanAccess,
    ) -> PortFuture<'_, EngineAuthContext> {
        self.inner.revalidate_proposal_human(ctx, access)
    }
    fn bootstrap_context(
        &self,
        ctx: AccountContext,
        episode: EpisodeId,
        space: Option<SpaceId>,
        page: ControlPageRequest,
    ) -> PortFuture<'_, BootstrapContext> {
        if self.fail_next_bootstrap_auth.swap(false, Ordering::SeqCst) {
            return Box::pin(async { Err(DomainError::AuthenticationFailed.into()) });
        }
        self.inner.bootstrap_context(ctx, episode, space, page)
    }
    fn record_mcp_dedup(
        &self,
        ctx: AccountContext,
        record: McpDedupRecord,
    ) -> PortFuture<'_, McpDedupHit> {
        if record.tentative {
            self.recorded_dedup.lock().unwrap().push(record.key.clone());
        }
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
        self.aborted_dedup
            .lock()
            .unwrap()
            .extend(keys.iter().cloned());
        self.inner
            .abort_tentative_mcp_dedup(ctx, owner, actor, keys, owner_call)
    }
    fn inspect_memory_target(
        &self,
        ctx: AccountContext,
        target: MemoryTarget,
        category: String,
    ) -> PortFuture<'_, MemoryTargetSnapshot> {
        if self.fail_memory_inspect_readonly {
            return Box::pin(async { Err(DomainError::SpaceReadOnly.into()) });
        }
        self.inner.inspect_memory_target(ctx, target, category)
    }
    fn select_provider(
        &self,
        ctx: SpaceContext,
        request: SelectProvider,
    ) -> PortFuture<'_, ProviderSelection> {
        self.select_calls.fetch_add(1, Ordering::SeqCst);
        let fault_reason = {
            let mut slot = self.select_space_fault.lock().unwrap();
            match slot.as_ref() {
                Some((fault_space, reason, once)) if fault_space == &ctx.scope().space_id => {
                    let reason = *reason;
                    if *once {
                        *slot = None;
                    }
                    Some(reason)
                }
                _ => None,
            }
        };
        if let Some(reason) = fault_reason {
            return Box::pin(async move { Err(DomainError::validation(reason).into()) });
        }
        let ctx = match &self.override_select_scope {
            Some(scope) if scope.space_id == ctx.scope().space_id => {
                if ctx.scope() != scope {
                    self.swapped_select_calls.fetch_add(1, Ordering::SeqCst);
                }
                SpaceContext::new(ctx.auth().clone(), scope.clone(), ctx.budget.clone()).unwrap()
            }
            _ => ctx,
        };
        if let Some((visited_lock, revoke)) = &self.second_space_fault {
            let space_id = ctx.scope().space_id.clone();
            let mut visited = visited_lock.lock().unwrap();
            let call_idx = visited.len();
            visited.push(space_id.clone());
            let first = visited[0].clone();
            drop(visited);
            if call_idx == 0 {
                return Box::pin(async {
                    Err(DomainError::Provider {
                        error: notarium_core::ports::ProviderErrorCode::Unavailable,
                    }
                    .into())
                });
            }
            if call_idx == 1 {
                assert_ne!(
                    space_id, first,
                    "second try_narrowed_space must visit a distinct Space"
                );
                return Box::pin(async {
                    Err(DomainError::validation(ValidationReason::BudgetExceeded).into())
                });
            }
            if *revoke {
                return Box::pin(async {
                    Err(DomainError::Provider {
                        error: notarium_core::ports::ProviderErrorCode::Unavailable,
                    }
                    .into())
                });
            }
        }
        if let Some(strip) = self.strip_skill_on.clone() {
            let inner = self.inner.clone();
            return Box::pin(async move {
                let mut sel = inner.select_provider(ctx, request).await?;
                if strip.load(Ordering::SeqCst) {
                    sel.policy.allowed_classes.remove(&DocClass::Skill);
                }
                Ok(sel)
            });
        }
        self.inner.select_provider(ctx, request)
    }
}

fn default_settlement_catalog(fixture: &RuntimeFixture) -> Arc<dyn ControlCatalogPort> {
    Arc::new(SystemAbilityCatalog::new(Arc::new(
        fixture.canonical.clone(),
    )))
}

async fn auth_failed_regressions(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let work_handle = format!("{}/work", case.slug);

    // 29(a). Live-consent (un-narrowed) `AuthenticationFailed` across post-write handlers
    // (`move_note`, `edit_note` with body read, `rename_folder`, `link`, `remember_about_project`,
    // `create_note`, `delete_note`) must roll back uncommitted egress, emit zero post-auth
    // `select_provider` RPCs, and preserve `AuthenticationFailed`.
    let live_ctrl = make_settlement_ctrl(
        &case.local,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
    );
    let live_reg = make_settlement_reg(
        fixture,
        live_ctrl.clone(),
        default_settlement_catalog(fixture),
    );
    let af_note = scoped_note(12, 1);
    case.note(work, af_note.clone(), "af-live-note", DocClass::UserDoc)
        .await;
    let af_target = scoped_note(12, 2);
    case.note(work, af_target.clone(), "af-live-target", DocClass::UserDoc)
        .await;
    let _af_dir = case.folder("work/af-live-dir").await;

    // edit_note (had_body_read == true): must roll back body witness on AuthenticationFailed.
    let (ed_arr, ed_rel) = reads.pause_note_read();
    let mut ed_pending = Box::pin(live_reg.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 12, 1, &case.local),
        "edit_note",
        json!({"ref": af_note, "operation": "append", "content": "Uncommitted."}),
    ));
    tokio::select! {
        res = &mut ed_pending => panic!("edit_note finished before pause_note_read: {:?}", res.err()),
        arrived = ed_arr => { arrived.unwrap(); }
    }
    let ed_selects_before_af = live_ctrl.select_calls.load(Ordering::SeqCst);
    *reads.fail_next_edit_domain.lock().unwrap() = Some(DomainError::AuthenticationFailed);
    ed_rel.send(()).unwrap();
    let (ed_err, ed_egress) = *ed_pending
        .await
        .err()
        .expect("edit_note AuthenticationFailed");
    assert_eq!(ed_err, PortError::Domain(DomainError::AuthenticationFailed));
    assert!(
        ed_egress.is_empty(),
        "live-consent edit_note AuthenticationFailed must roll back body witness: {ed_egress:?}"
    );
    assert_eq!(
        live_ctrl.select_calls.load(Ordering::SeqCst),
        ed_selects_before_af + 2,
        "live-consent edit_note AuthenticationFailed must short-circuit after pre-commit admission without post-failure select_provider RPCs"
    );
    assert!(reads.fail_next_edit_domain.lock().unwrap().is_none());

    // move_note, rename_folder, link, remember_about_project, create_note, delete_note
    for (id, tool, args, arm) in [
        (
            2u8,
            "move_note",
            json!({"ref": af_note, "toFolder": "work/af-live-dir"}),
            "move",
        ),
        (
            3,
            "rename_folder",
            json!({"project": work_handle, "folder": "af-live-dir", "name": "af-live-dir-2"}),
            "folder",
        ),
        (
            4,
            "link",
            json!({"from": af_note, "relation": "references", "to": af_target}),
            "link",
        ),
        (
            5,
            "remember_about_project",
            json!({"project": work_handle, "observation": "Live auth fail."}),
            "memory",
        ),
        (
            6,
            "create_note",
            json!({"project": work_handle, "title": "AuthFail Live Create", "body": "Body"}),
            "create",
        ),
        (7, "delete_note", json!({"ref": af_note}), "delete"),
    ] {
        match arm {
            "move" => {
                *reads.fail_next_move_domain.lock().unwrap() =
                    Some(DomainError::AuthenticationFailed)
            }
            "folder" => {
                *reads.fail_next_folder_domain.lock().unwrap() =
                    Some(DomainError::AuthenticationFailed)
            }
            "link" => {
                *reads.fail_next_link_domain.lock().unwrap() =
                    Some(DomainError::AuthenticationFailed)
            }
            "memory" => {
                *reads.fail_next_memory_domain.lock().unwrap() =
                    Some(DomainError::AuthenticationFailed)
            }
            "create" => {
                *reads.fail_next_create_domain.lock().unwrap() =
                    Some(DomainError::AuthenticationFailed)
            }
            "delete" => {
                *reads.fail_next_delete_domain.lock().unwrap() =
                    Some(DomainError::AuthenticationFailed)
            }
            _ => unreachable!(),
        }
        let at_fault = Arc::new(AtomicUsize::new(usize::MAX));
        {
            let ctrl_snap = live_ctrl.clone();
            let slot = at_fault.clone();
            *reads.on_domain_fault.lock().unwrap() = Some(Box::new(move || {
                slot.store(
                    ctrl_snap.select_calls.load(Ordering::SeqCst),
                    Ordering::SeqCst,
                );
            }));
        }
        let ctx = make_settlement_ctx(case, 12, id, &case.local);
        let auth_ref = ctx.account.auth().clone();
        let (err, egress) = *live_reg
            .call_tool_with_egress_for_test(ctx, tool, args)
            .await
            .err()
            .unwrap_or_else(|| panic!("{tool} live-consent AuthenticationFailed must fail"));
        assert_eq!(
            err,
            PortError::Domain(DomainError::AuthenticationFailed),
            "{tool}"
        );
        assert!(
            egress.is_empty(),
            "{tool} live-consent AuthenticationFailed must emit empty egress: {egress:?}"
        );
        assert!(
            !auth_ref.taint().is_tainted(),
            "{tool} live-consent AuthenticationFailed must not commit taint"
        );
        let snap = at_fault.load(Ordering::SeqCst);
        assert_ne!(snap, usize::MAX, "{tool} fault hook must have fired");
        assert_eq!(
            live_ctrl.select_calls.load(Ordering::SeqCst),
            snap,
            "{tool} live-consent AuthenticationFailed must emit zero post-fault select_provider RPCs"
        );
    }

    // 29(b). `ToolRegistry::call`: `record_agent_retrieval` failing with `AuthenticationFailed`
    // must NOT preserve search egress via `preserve_egress_on_transient_error`.
    struct AuthFailRetrievalEvents {
        inner: Arc<dyn notarium_core::ports::AgentTelemetryPort>,
    }
    impl notarium_core::ports::AgentTelemetryPort for AuthFailRetrievalEvents {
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
            self.inner
                .finish_external_agent_call(account, maintenance, request)
        }
        fn record_agent_retrieval(
            &self,
            _ctx: AccountContext,
            _request: notarium_core::ports::AgentRetrieval,
        ) -> PortFuture<'_, ()> {
            Box::pin(async { Err(DomainError::AuthenticationFailed.into()) })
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
    let ret_af_reg = ToolRegistry::new(
        Arc::new(ControlPlane::new(case.local.provider.clone())),
        default_settlement_catalog(fixture),
        Arc::new(TestEngine(
            fixture.canonical.clone(),
            fixture.projections.clone(),
        )),
        Arc::new(AuthFailRetrievalEvents {
            inner: fixture.control.clone(),
        }),
    );
    let (ret_af_err, ret_af_egress) = *ret_af_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 8, &case.local),
            "search",
            json!({"query": "af-live-note", "project": work_handle}),
        )
        .await
        .err()
        .expect("record_agent_retrieval AuthenticationFailed must fail");
    assert_eq!(
        ret_af_err,
        PortError::Domain(DomainError::AuthenticationFailed)
    );
    assert!(
        ret_af_egress.is_empty(),
        "record_agent_retrieval AuthenticationFailed must not preserve egress: {ret_af_egress:?}"
    );

    // 29(c). Confirmed batch proposals (`create_notes` and `link_many`): `AuthenticationFailed`
    // on item 1 after item 0 commits must return raw `AuthenticationFailed`, NOT wrapped into
    // `OperationalFailure` by `finish_commit_receipt_error`.
    let confirm_batch_prop = |tag: u8, tool: &'static str, args: Value| async move {
        let thread =
            ChatThreadId::from_bytes([0x44, 12, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9]);
        let run_id = scoped_run(12, tag + 100);
        let run_auth = case
            .scope
            .auth()
            .for_agent_run(
                run_id.clone(),
                case.scope.scope().space_id.clone(),
                ChatAudience::Personal,
                case.scope.auth().spaces().clone(),
            )
            .unwrap();
        let mut create_chat_cmd = mutation(
            &case.scope,
            CreateChat {
                thread: thread.clone(),
                kind: ChatThreadKind::Personal,
                owner: case.scope.auth().principal().clone(),
                project_folder: None,
                title: "Settlement Batch AF".into(),
            },
        );
        create_chat_cmd.identity.key = scoped_key(12, tag + 90);
        fixture
            .canonical
            .create_chat(case.scope.clone(), create_chat_cmd)
            .await
            .unwrap();
        let run_scope =
            SpaceContext::new(run_auth.clone(), case.scope.scope().clone(), budget()).unwrap();
        let outcome = fixture
            .canonical
            .claim_active_run(
                run_scope.clone(),
                ClaimChatRun {
                    thread: thread.clone(),
                    run: run_id,
                    expected_leaf: ThreadEntrySeq::ZERO,
                    previous_run: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(outcome, ClaimChatRunOutcome::Claimed);
        let mut local_binding = PersonalToolInvocation {
            owner: fixture.human.clone(),
            source: case.scope.scope().clone(),
            thread,
            leaf: ThreadEntrySeq::ZERO,
        };
        let key = scoped_key(12, tag);
        let mut model_cmd = mutation(
            &run_scope,
            AppendChat {
                thread: local_binding.thread.clone(),
                parent: ThreadEntrySeq::ZERO,
                kind: ChatEntryKind::Model,
                body: ChatInputBody::Text("Propose batch.".into()),
                tool_calls: vec![ProviderToolCall {
                    id: ProviderToolCallId::new(key.as_str().into()).unwrap(),
                    name: tool.into(),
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
        );
        model_cmd.identity.key = scoped_key(12, tag + 80);
        let model = fixture
            .canonical
            .append_chat(run_scope.clone(), model_cmd)
            .await
            .unwrap();
        local_binding.leaf = model.value.seq;
        run_auth.taint().mark_external_read();
        let prop_res = case
            .local
            .registry
            .call_personal_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(run_auth, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: case.local.resource.id.clone(),
                        model: case.local.model.clone(),
                        primary_project: None,
                    },
                    request_key: key.clone(),
                },
                local_binding.clone(),
                tool,
                args,
            )
            .await
            .unwrap();
        assert_eq!(
            prop_res.structured_content["outcome"],
            json!("approvalRequired")
        );
        let proposal = prop_res.proposal().expect("typed proposal");
        let mut append_cmd = mutation(
            &run_scope,
            AppendChat {
                thread: local_binding.thread.clone(),
                parent: model.value.seq,
                kind: ChatEntryKind::Tool { call_id: key },
                body: ChatInputBody::Text(prop_res.content[0].text.clone()),
                tool_calls: vec![],
                compacts_through: None,
                egress_delta: Some(prop_res.egress.clone()),
                interruption: None,
                proposed_diff: Some(proposal.envelope().to_owned()),
                proposed_effect: Some(proposal.effect()),
                referenced_notes: vec![],
                tainted: true,
            },
        );
        append_cmd.identity.key = scoped_key(12, tag + 81);
        let entry = fixture
            .canonical
            .append_chat(run_scope, append_cmd)
            .await
            .unwrap();
        notarium_agents::mcp::ConfirmProposedDiff {
            source: local_binding.source,
            thread: local_binding.thread,
            entry: entry.value.seq,
            proposal: proposal.id(),
        }
    };
    let cm_confirm = confirm_batch_prop(
        10,
        "create_notes",
        json!({
            "project": work_handle,
            "notes": [
                {"title": "Confirmed AF 0", "body": "B0"},
                {"title": "Confirmed AF 1", "body": "B1"},
            ]
        }),
    )
    .await;
    let (cm_after_arr, cm_after_rel) = reads.pause_after_note_write();
    let mut cm_apply = Box::pin(
        case.local
            .registry
            .apply_proposed_diff(fixture.human.clone(), cm_confirm),
    );
    tokio::select! {
        res = &mut cm_apply => panic!("confirmed create_notes finished before item 0 pause: {:?}", res.err()),
        arrived = cm_after_arr => { arrived.unwrap(); }
    }
    *reads.fail_next_create_domain.lock().unwrap() = Some(DomainError::AuthenticationFailed);
    cm_after_rel.send(()).unwrap();
    let cm_apply_err = cm_apply
        .await
        .expect_err("confirmed create_notes item 1 AuthenticationFailed must fail");
    assert_eq!(
        cm_apply_err,
        PortError::Domain(DomainError::AuthenticationFailed)
    );

    let lm_confirm = confirm_batch_prop(
        12,
        "link_many",
        json!({
            "links": [
                {"from": af_note, "relation": "references", "to": af_target},
                {"from": af_target, "relation": "references", "to": af_note},
            ]
        }),
    )
    .await;
    let (lm_after_arr, lm_after_rel) = reads.pause_after_note_write();
    let mut lm_apply = Box::pin(
        case.local
            .registry
            .apply_proposed_diff(fixture.human.clone(), lm_confirm),
    );
    tokio::select! {
        res = &mut lm_apply => panic!("confirmed link_many finished before item 0 pause: {:?}", res.err()),
        arrived = lm_after_arr => { arrived.unwrap(); }
    }
    *reads.fail_next_link_domain.lock().unwrap() = Some(DomainError::AuthenticationFailed);
    lm_after_rel.send(()).unwrap();
    let lm_apply_err = lm_apply
        .await
        .expect_err("confirmed link_many item 1 AuthenticationFailed must fail");
    assert_eq!(
        lm_apply_err,
        PortError::Domain(DomainError::AuthenticationFailed)
    );
}

async fn tree_and_prefix_regressions(case: &Case<'_>, work: &FolderRef, peer: &FolderRef) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let space_id = case.scope.scope().space_id.clone();
    let work_handle = format!("{}/work", case.slug);

    // 30. `contains_project` on Space-wide `rename_folder` (`applied`, concurrent mark, and
    // `unchanged` + mid-call narrowing to `project_only = work`).
    let _cp_parent = case.folder("work/cp-sub-parent").await;
    let cp_nested = case.folder("work/cp-sub-parent/cp-sub-nested").await;
    case.mark(&cp_nested, "cp-sub-nested").await;
    let cp_applied = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 20, &case.local),
            "rename_folder",
            json!({"project": work_handle, "folder": "cp-sub-parent", "name": "cp-sub-parent-r"}),
        )
        .await
        .unwrap();
    assert_eq!(cp_applied.structured_content["outcome"], "applied");
    assert!(
        cp_applied.egress.space_projects.contains(&space_id)
            && cp_applied.egress.space_metadata.contains(&space_id),
        "Space-wide rename_folder over nested project must emit space_projects + space_metadata: {:?}",
        cp_applied.egress
    );

    // Concurrent project mark between plan and rename_folder commit:
    let _cp_conc_parent = case.folder("work/cp-conc-parent").await;
    let cp_conc_child = case.folder("work/cp-conc-parent/cp-conc-child").await;
    let (cp_fw_arr, cp_fw_rel) = reads.pause_folder_write();
    let mut cp_conc_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 12, 21, &case.local),
        "rename_folder",
        json!({"project": work_handle, "folder": "cp-conc-parent", "name": "cp-conc-parent-2"}),
    ));
    tokio::select! {
        res = &mut cp_conc_pending => panic!("rename_folder finished before pause_folder_write: {:?}", res.err()),
        arrived = cp_fw_arr => { arrived.unwrap(); }
    }
    case.mark(&cp_conc_child, "cp-conc-child").await;
    cp_fw_rel.send(()).unwrap();
    let cp_conc_ok = cp_conc_pending.await.unwrap();
    assert_eq!(cp_conc_ok.structured_content["outcome"], "applied");
    assert!(
        cp_conc_ok.egress.space_projects.contains(&space_id),
        "concurrently marked nested project during rename_folder must emit space_projects: {:?}",
        cp_conc_ok.egress
    );

    // Unchanged no-op settled when subtree had NO project, then a nested project is
    // marked BEFORE replay: replay must re-authorize via `FolderWriteCheck::Replay`,
    // emit `space_projects` for Space-wide callers, and fail closed for project-confined.
    let _cp_grow_dir = case.folder("work/cp-noop-grow").await;
    let cp_grow_child = case.folder("work/cp-noop-grow/sub").await;
    let cp_grow_args =
        json!({"project": work_handle, "folder": "cp-noop-grow", "name": "cp-noop-grow"});
    let cp_grow_first = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 24, &case.local),
            "rename_folder",
            cp_grow_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(cp_grow_first.structured_content["outcome"], "unchanged");
    assert!(
        cp_grow_first.egress.space_projects.is_empty(),
        "initial no-op without nested project must not emit space_projects: {:?}",
        cp_grow_first.egress
    );
    case.mark(&cp_grow_child, "cp-noop-grow-sub").await;
    let cp_grow_replay_wide = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 24, &case.local),
            "rename_folder",
            cp_grow_args.clone(),
        )
        .await
        .unwrap();
    assert_eq!(
        cp_grow_replay_wide.structured_content["outcome"],
        "unchanged"
    );
    assert!(
        cp_grow_replay_wide
            .egress
            .space_projects
            .contains(&space_id),
        "replay_folder_unchanged after nested project mark must emit space_projects: {:?}",
        cp_grow_replay_wide.egress
    );
    let cp_grow_pin_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let cp_grow_pin_reg = make_settlement_reg(
        fixture,
        cp_grow_pin_ctrl,
        default_settlement_catalog(fixture),
    );
    let (cp_grow_pin_err, cp_grow_pin_egress) = *cp_grow_pin_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 24, &case.local),
            "rename_folder",
            cp_grow_args,
        )
        .await
        .err()
        .expect(
            "project-confined replay_folder_unchanged after nested project mark must fail closed",
        );
    assert_eq!(
        cp_grow_pin_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(cp_grow_pin_egress.is_empty());

    // ExternalMcp replay: `contains_project` discovered between preflight and commit must
    // still enforce Space-wide authority after the nested project moves out and the caller
    // retries with a `work`-restricted credential.
    let _ext_cp_box = case.folder("work/ext-cp-box").await;
    let ext_cp_child = case.folder("work/ext-cp-box/sub").await;
    let ext_cp_args =
        json!({"project": work_handle, "folder": "ext-cp-box", "name": "ext-cp-box-r"});
    let (ext_fw_arr, ext_fw_rel) = reads.pause_folder_write();
    let ext_wide_auth = fixture.human.auth().clone();
    let mut ext_cp_pending = Box::pin(fixture.registry.call_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(ext_wide_auth, budget()),
            target: EgressTarget::ExternalMcp,
            request_key: scoped_key(12, 25),
        },
        "rename_folder",
        ext_cp_args.clone(),
    ));
    tokio::select! {
        res = &mut ext_cp_pending => panic!("ExternalMcp rename_folder finished before pause_folder_write: {:?}", res.err()),
        arrived = ext_fw_arr => { arrived.unwrap(); }
    }
    case.mark(&ext_cp_child, "ext-cp-child").await;
    ext_fw_rel.send(()).unwrap();
    let ext_cp_ok = ext_cp_pending.await.unwrap();
    assert_eq!(ext_cp_ok.structured_content["outcome"], "applied");
    let ext_child_snap = fixture
        .canonical
        .resolve_folder_path(
            case.scope.clone(),
            Some(ext_cp_child.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let mut move_ext_child = mutation(
        &case.scope,
        notarium_core::ports::MoveFolder {
            folder: ext_cp_child.folder_id.clone(),
            new_parent: None,
        },
    );
    move_ext_child.preconditions.revision = Some(ext_child_snap.revision);
    move_ext_child.identity.key = scoped_key(12, 26);
    fixture
        .canonical
        .move_folder(case.scope.clone(), move_ext_child)
        .await
        .unwrap();
    let ext_narrow_auth = fixture.human.auth().restrict_to_project(work).unwrap();
    let (ext_narrow_err, _) = *fixture
        .registry
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(ext_narrow_auth, budget()),
                target: EgressTarget::ExternalMcp,
                request_key: scoped_key(12, 25),
            },
            "rename_folder",
            ext_cp_args,
        )
        .await
        .err()
        .expect("ExternalMcp replay with historical contains_project == true must fail closed when narrowed to work");
    assert_eq!(
        ext_narrow_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );

    // 31. `leaf_prefix_digest` in `resolve_create_project_path_suffix` / `witness_create_prefix_probe`
    // and `probes_prefix` in `resolve_existing_project_folder`:
    // nested project `work/leaf-proj` (`count == 2`) with `path = "leaf-proj"` (`parts.len() == 1`)
    // must witness `space_metadata` on fresh create, persist per-item `space_metadata_probed`,
    // and reject narrowed batch `create_notes` replay on item 1 while preserving safe item 0.
    // (`probes_create_prefix` / `probes_prefix` are also pinned directly in `corpus.rs` unit tests.)
    // Also verify `rename_folder` leaf-alias probe under `probes_prefix`.
    let leaf_proj = case.folder("work/leaf-proj").await;
    case.mark(&leaf_proj, "leaf-proj").await;
    let leaf_handle = format!("{}/leaf-proj", case.slug);
    let leaf_non = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 30, &case.local),
            "create_note",
            json!({"project": leaf_handle, "path": "docs", "title": "Non Leaf", "body": "B"}),
        )
        .await
        .unwrap();
    assert!(
        leaf_non.egress.space_metadata.is_empty(),
        "non-leaf 1-segment path in nested project must not spuriously witness space_metadata: {:?}",
        leaf_non.egress
    );
    let leaf_batch_args = json!({
        "project": leaf_handle,
        "notes": [
            {"path": "docs", "title": "Leaf Batch Safe", "body": "Body"},
            {"path": "leaf-proj", "title": "Leaf Batch Probe", "body": "Body"},
        ]
    });
    let leaf_batch_fresh = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 31, &case.local),
            "create_notes",
            leaf_batch_args.clone(),
        )
        .await
        .unwrap();
    assert!(
        leaf_batch_fresh.egress.space_metadata.contains(&space_id),
        "leaf-named 1-segment path in nested create_notes must witness space_metadata: {:?}",
        leaf_batch_fresh.egress
    );
    let leaf_pin_ctrl = make_settlement_ctrl(
        &case.local,
        leaf_proj.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let leaf_pin_reg =
        make_settlement_reg(fixture, leaf_pin_ctrl, default_settlement_catalog(fixture));
    let leaf_batch_replay = leaf_pin_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 31, &case.local),
            "create_notes",
            leaf_batch_args,
        )
        .await
        .expect("batch replay succeeds for safe item 0 while rejecting leaf-probe item 1 via witness_create_prefix_probe");
    assert_eq!(
        leaf_batch_replay.structured_content["results"][0]["outcome"],
        json!("created")
    );
    assert_eq!(
        leaf_batch_replay.structured_content["results"][1]["ok"],
        json!(false)
    );
    assert_eq!(
        leaf_batch_replay.structured_content["results"][1]["error"],
        json!("resource_not_found")
    );
    assert!(
        leaf_batch_replay.egress.space_metadata.is_empty(),
        "narrowed replay must not emit space_metadata: {:?}",
        leaf_batch_replay.egress
    );
    // `probes_prefix` in `resolve_existing_project_folder` (paired control via 1-segment
    // historical aliases inside a fresh nested project `work/leaf-dir-proj`, avoiding the
    // missing-folder fallback):
    //   - non-leaf alias `"old-plain"` -> resolves `"unchanged"` with EMPTY `space_metadata`;
    //   - leaf-named alias `"leaf-dir-proj"` -> resolves `"unchanged"` WITH `space_metadata`
    //     solely because `probes_prefix("work/leaf-dir-proj", "leaf-dir-proj") == true`, and
    //     replaying that same command under `project_only = leaf_dir_proj` fails closed.
    let leaf_dir_proj = case.folder("work/leaf-dir-proj").await;
    case.mark(&leaf_dir_proj, "leaf-dir-proj").await;
    let leaf_dir_handle = format!("{}/leaf-dir-proj", case.slug);
    let plain_alias_dir = case.folder("work/leaf-dir-proj/old-plain").await;
    let leaf_alias_dir = case.folder("work/leaf-dir-proj/leaf-dir-proj").await;
    for (idx, (dir, new_name)) in [
        (27u8, (&plain_alias_dir, "new-plain")),
        (28u8, (&leaf_alias_dir, "new-leaf-child")),
    ] {
        let snap = fixture
            .canonical
            .resolve_folder_path(
                case.scope.clone(),
                Some(dir.folder_id.clone()),
                String::new(),
            )
            .await
            .unwrap()
            .unwrap();
        let mut ren = mutation(
            &case.scope,
            RenameFolder {
                folder: dir.folder_id.clone(),
                name: new_name.into(),
            },
        );
        ren.preconditions.revision = Some(snap.revision);
        ren.identity.key = scoped_key(12, idx);
        fixture
            .canonical
            .rename_folder(case.scope.clone(), ren)
            .await
            .unwrap();
    }
    let non_leaf_alias_args = json!({
        "project": leaf_dir_handle,
        "folder": "old-plain",
        "name": "new-plain"
    });
    let non_leaf_alias_ok = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 127, &case.local),
            "rename_folder",
            non_leaf_alias_args.clone(),
        )
        .await
        .expect("non-leaf 1-segment historical alias resolves cleanly");
    assert_eq!(
        non_leaf_alias_ok.structured_content["outcome"],
        json!("unchanged")
    );
    let leaf_dir_pin_reg = make_settlement_reg(
        fixture,
        make_settlement_ctrl(
            &case.local,
            leaf_dir_proj.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
            None,
            None,
        ),
        default_settlement_catalog(fixture),
    );
    let non_leaf_pin_ok = leaf_dir_pin_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 127, &case.local),
            "rename_folder",
            non_leaf_alias_args,
        )
        .await
        .expect("project-pinned replay of non-leaf 1-segment alias must survive (space_metadata_probed == false)");
    assert_eq!(
        non_leaf_pin_ok.structured_content["outcome"],
        json!("unchanged")
    );
    assert!(
        non_leaf_pin_ok.egress.space_metadata.is_empty(),
        "project-pinned replay of non-leaf alias must emit empty space_metadata: {:?}",
        non_leaf_pin_ok.egress
    );
    let leaf_alias_args = json!({
        "project": leaf_dir_handle,
        "folder": "leaf-dir-proj",
        "name": "new-leaf-child"
    });
    let leaf_alias_wide_ok = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 128, &case.local),
            "rename_folder",
            leaf_alias_args.clone(),
        )
        .await
        .expect("Space-wide leaf-named 1-segment historical alias resolves cleanly");
    assert_eq!(
        leaf_alias_wide_ok.structured_content["outcome"],
        json!("unchanged")
    );
    assert!(
        leaf_alias_wide_ok.egress.space_metadata.contains(&space_id),
        "Space-wide probes_prefix on leaf-named 1-segment historical alias must witness space_metadata: {:?}",
        leaf_alias_wide_ok.egress
    );
    let (leaf_alias_pin_err, leaf_alias_pin_egress) = *leaf_dir_pin_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 128, &case.local),
            "rename_folder",
            leaf_alias_args,
        )
        .await
        .err()
        .expect(
            "project-pinned replay of leaf-named historical alias probe must fail ResourceNotFound",
        );
    assert_eq!(
        leaf_alias_pin_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(leaf_alias_pin_egress.space_metadata.is_empty());

    // 32. `executed_wide` in `create.rs::execute` (`SpaceReadOnly` via `witness_nearest_live_folder_readonly`
    // and `PathConflict` with non-empty `tail`), plus `create.rs` `PathConflict` `target.parent` drift:
    // obtain the real canonical write error BEFORE marking/moving, then flip tree + consent on
    // `pause_after_note_write()` so `execute` actually enters the `SpaceReadOnly` / `PathConflict` arms.
    let exw_ro_dir = case.folder("work/exw-ro-sub").await;
    let exw_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let exw_ctrl = make_settlement_ctrl(&case.local, work.clone(), exw_active.clone(), None, None);
    let exw_reg = make_settlement_reg(fixture, exw_ctrl, default_settlement_catalog(fixture));
    let (exw_ro_before_arr, exw_ro_before_rel) = reads.pause_before_note_write();
    let (exw_ro_after_arr, exw_ro_after_rel) = reads.pause_after_note_write();
    let mut exw_ro_pending = Box::pin(exw_reg.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 12, 32, &case.local),
        "create_note",
        json!({"project": work_handle, "path": "exw-ro-sub", "title": "Exw RO", "body": "B"}),
    ));
    tokio::select! {
        res = &mut exw_ro_pending => panic!("create_note finished before pause_before_note_write: {:?}", res.err()),
        arrived = exw_ro_before_arr => { arrived.unwrap(); }
    }
    // Lock `exw-ro-sub` (still an ordinary folder inside `work`) so `create_note_at` returns real `SpaceReadOnly`.
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), exw_ro_dir.folder_id.clone(), true)
        .await
        .unwrap();
    exw_ro_before_rel.send(()).unwrap();
    tokio::select! {
        res = &mut exw_ro_pending => panic!("create_note finished before pause_after_note_write: {:?}", res.err()),
        arrived = exw_ro_after_arr => { arrived.unwrap(); }
    }
    assert_eq!(
        *reads.last_create_at_domain_error.lock().unwrap(),
        Some(DomainError::SpaceReadOnly),
        "canonical create_note_at must have returned real SpaceReadOnly before marking"
    );
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), exw_ro_dir.folder_id.clone(), false)
        .await
        .unwrap();
    case.mark(&exw_ro_dir, "exw-ro-sub").await;
    exw_active.store(true, Ordering::SeqCst);
    exw_ro_after_rel.send(()).unwrap();
    let (exw_ro_err, exw_ro_egress) = *exw_ro_pending.await.err().expect(
        "executed_wide SpaceReadOnly on hidden nested subfolder after narrowing must fail closed",
    );
    assert_eq!(exw_ro_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(exw_ro_egress.is_empty());

    exw_active.store(false, Ordering::SeqCst);
    let exw_pc_dir = case.folder("work/exw-pc-sub").await;
    case.note(
        &exw_pc_dir,
        scoped_note(12, 33),
        "exw-pc-dup",
        DocClass::UserDoc,
    )
    .await;
    let (exw_pc_after_arr, exw_pc_after_rel) = reads.pause_after_note_write();
    let mut exw_pc_pending = Box::pin(exw_reg.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 12, 33, &case.local),
        "create_note",
        json!({
            "project": work_handle,
            "path": "exw-pc-sub",
            "fileName": "exw-pc-dup",
            "title": "Exw PC",
            "body": "B"
        }),
    ));
    tokio::select! {
        res = &mut exw_pc_pending => panic!("create_note finished before pause_after_note_write: {:?}", res.err()),
        arrived = exw_pc_after_arr => { arrived.unwrap(); }
    }
    assert!(
        matches!(
            *reads.last_create_at_domain_error.lock().unwrap(),
            Some(DomainError::PathConflict { .. })
        ),
        "canonical create_note_at must have returned real PathConflict before renaming parent"
    );
    // Rename `work/exw-pc-sub` -> `work/exw-pc-sub-moved` inside `work` so `target.parent`
    // (`exw_pc_dir`) stays accessible in `work` (passing `target.parent` check) while
    // `resolve_nearest_live_folder(work, "exw-pc-sub")` returns non-empty `tail = "exw-pc-sub"`.
    let exw_pc_snap = fixture
        .canonical
        .resolve_folder_path(
            case.scope.clone(),
            Some(exw_pc_dir.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let mut rename_exw_pc = mutation(
        &case.scope,
        notarium_core::ports::RenameFolder {
            folder: exw_pc_dir.folder_id.clone(),
            name: "exw-pc-sub-moved".into(),
        },
    );
    rename_exw_pc.preconditions.revision = Some(exw_pc_snap.revision);
    rename_exw_pc.identity.key = scoped_key(12, 133);
    fixture
        .canonical
        .rename_folder(case.scope.clone(), rename_exw_pc)
        .await
        .unwrap();
    exw_active.store(true, Ordering::SeqCst);
    exw_pc_after_rel.send(()).unwrap();
    let (exw_pc_err, exw_pc_egress) = *exw_pc_pending
        .await
        .err()
        .expect("executed_wide PathConflict with non-empty tail after narrowing must fail closed");
    assert_eq!(exw_pc_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(exw_pc_egress.is_empty());

    // `create.rs` `PathConflict` `target.parent` check: move conflicting `cr-pc-orig` into
    // `peer` and create a fresh `work/cr-pc-orig` (empty `tail` inside `work`), then narrow to `work`.
    exw_active.store(false, Ordering::SeqCst);
    let cr_pc_orig = case.folder("work/cr-pc-orig").await;
    case.note(
        &cr_pc_orig,
        scoped_note(12, 34),
        "cr-pc-dup",
        DocClass::UserDoc,
    )
    .await;
    let (cr_pc_arr, cr_pc_rel) = reads.pause_after_note_write();
    let mut cr_pc_pending = Box::pin(exw_reg.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 12, 34, &case.local),
        "create_note",
        json!({
            "project": work_handle,
            "path": "cr-pc-orig",
            "fileName": "cr-pc-dup",
            "title": "Cr PC Parent",
            "body": "B"
        }),
    ));
    tokio::select! {
        res = &mut cr_pc_pending => panic!("create_note finished before pause_after_note_write: {:?}", res.err()),
        arrived = cr_pc_arr => { arrived.unwrap(); }
    }
    assert!(
        matches!(
            *reads.last_create_at_domain_error.lock().unwrap(),
            Some(DomainError::PathConflict { ref target })
                if target.parent.as_ref() == Some(&cr_pc_orig.folder_id)
        ),
        "canonical create_note_at must have returned PathConflict with target.parent == cr_pc_orig"
    );
    let cr_orig_snap = fixture
        .canonical
        .resolve_folder_path(
            case.scope.clone(),
            Some(cr_pc_orig.folder_id.clone()),
            String::new(),
        )
        .await
        .unwrap()
        .unwrap();
    let mut move_cr_orig = mutation(
        &case.scope,
        notarium_core::ports::MoveFolder {
            folder: cr_pc_orig.folder_id.clone(),
            new_parent: Some(peer.folder_id.clone()),
        },
    );
    move_cr_orig.preconditions.revision = Some(cr_orig_snap.revision);
    move_cr_orig.identity.key = scoped_key(12, 35);
    fixture
        .canonical
        .move_folder(case.scope.clone(), move_cr_orig)
        .await
        .unwrap();
    let _replacement_cr_pc = case.folder("work/cr-pc-orig").await;
    exw_active.store(true, Ordering::SeqCst);
    cr_pc_rel.send(()).unwrap();
    let (cr_pc_err, cr_pc_egress) = *cr_pc_pending
        .await
        .err()
        .expect("create_note PathConflict with moved target.parent and recreated work folder must fail closed");
    assert_eq!(cr_pc_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(cr_pc_egress.is_empty());
}

async fn foreign_skill_and_narrowing_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    shared_cp_work: &FolderRef,
    foreign_prov: &LoopbackProvider,
    work: &FolderRef,
    _peer: &FolderRef,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let space_id = case.scope.scope().space_id.clone();
    let shared_space = fixture
        .canonical
        .read_space(&shared.scope().space_id)
        .await
        .unwrap();
    let work_handle = format!("{}/work", case.slug);
    let shared_work_handle = format!("{}/cp-work", shared_space.slug);

    // 33(a). Deferred foreign `Skill` normalization: a primary-Space role attaches both a
    // foreign `Skill` (`fsk_id`, present ONLY in `delta.notes`, NEVER in `NoteFacts`) and a
    // second primary `Skill` (`fsk_second`, which triggers `BudgetExceeded`). Trashing ONLY
    // `fsk_id` on `pause_note_metadata_batch` must cause `verify_egress_batch_fresh` to fail
    // closed (`ResourceNotFound`) instead of prematurely stripping `fsk_id` into `skill_spaces`.
    let fsk_created = call(
        fixture,
        &fixture.human,
        118,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "project", "project": shared_work_handle},
            "name": "deferred-norm-trash-skill",
            "instructions": "Skill trashed mid-read."
        }),
    )
    .await
    .unwrap();
    let fsk_id = NoteId::parse(fsk_created.structured_content["noteId"].as_str().unwrap()).unwrap();
    let fsk_second_created = call(
        fixture,
        &fixture.human,
        117,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "project", "project": shared_work_handle},
            "name": "deferred-norm-second-skill",
            "instructions": "Second skill failing get_note."
        }),
    )
    .await
    .unwrap();
    let fsk_second = NoteId::parse(
        fsk_second_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let _fsk_host_role = call(
        fixture,
        &fixture.human,
        116,
        "create_ability",
        json!({
            "kind": "role",
            "scope": {"kind": "project", "project": shared_work_handle},
            "name": "deferred-norm-host-role",
            "instructions": "Host role attaching foreign skill then failing second foreign skill.",
            "skills": [
                format!("note:{}:{}", shared.scope().space_id, fsk_id),
                format!("note:{}:{}", shared.scope().space_id, fsk_second),
            ]
        }),
    )
    .await
    .unwrap();
    *reads.fail_get_note_for.lock().unwrap() = Some((
        fsk_second.clone(),
        DomainError::validation(ValidationReason::CursorStale),
    ));
    let (fsk_arr, fsk_rel) = reads.pause_note_metadata_batch();
    let mut fsk_pending = Box::pin(foreign_prov.registry.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 12, 40, foreign_prov),
        "use_role",
        json!({"role": "deferred-norm-host-role", "project": shared_work_handle}),
    ));
    tokio::select! {
        res = &mut fsk_pending => panic!("use_role finished without pause_note_metadata_batch (foreign Skill was stripped before live metadata verification!): {:?}", res.err()),
        arrived = fsk_arr => { arrived.unwrap(); }
    }
    assert!(
        reads.fail_get_note_for.lock().unwrap().is_none(),
        "second skill get_note CursorStale must have triggered error settlement after foreign Skill read"
    );
    let mut trash_fsk = mutation(
        shared,
        DeleteNote {
            note: fsk_id.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    trash_fsk.identity.key = scoped_key(12, 40);
    fixture
        .canonical
        .delete_note(shared.clone(), trash_fsk)
        .await
        .unwrap();
    fsk_rel.send(()).unwrap();
    let (fsk_err, _fsk_egress) = *fsk_pending
        .await
        .err()
        .expect("trashed foreign Skill during use_role error settlement must fail closed");
    assert_eq!(fsk_err, PortError::Domain(DomainError::ResourceNotFound));

    // 33(b). Foreign `Skill` mid-call narrowing (`sel.project_only` on secondary `shared` is
    // forbidden by `provider_selection`, so narrowing fails closed with empty egress) +
    // primary project-pinned oversized `Skill` (`get_ability` / `use_role`) +
    // `witness_scanned_instance_space` when `Skill` class is stripped.
    let mut sh_ab_dir_cmd = mutation(
        shared,
        EnsureFolderPath {
            base: Some(shared_cp_work.folder_id.clone()),
            path: ".abilities".into(),
        },
    );
    sh_ab_dir_cmd.identity.key = scoped_key(12, 41);
    let sh_ab_dir = fixture
        .canonical
        .ensure_folder_path(shared.clone(), sh_ab_dir_cmd)
        .await
        .unwrap()
        .folder;
    let sh_big_skill = scoped_note(12, 42);
    let mut sh_big_cmd = mutation(
        shared,
        CreateNote {
            note: sh_big_skill.clone(),
            parent: Some(sh_ab_dir.folder_id.clone()),
            slug: "dyn-pin-big".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: format!(
                "---\nkind: skill\nname: dyn-pin-big\ndescription: Oversized foreign skill\n---\n{}\n",
                "z".repeat(33 * 1024)
            ),
        },
    );
    sh_big_cmd.identity.key = scoped_key(12, 42);
    fixture
        .canonical
        .create_note(shared.clone(), sh_big_cmd)
        .await
        .unwrap();
    for (idx, slug) in [(43u8, "dyn-ambig-a"), (44u8, "dyn-ambig-b")] {
        let mut amb_cmd = mutation(
            shared,
            CreateNote {
                note: scoped_note(12, idx),
                parent: Some(sh_ab_dir.folder_id.clone()),
                slug: slug.into(),
                class: DocClass::Skill,
                folder_page: false,
                carrier: "---\nkind: skill\nname: dyn-ambig\ndescription: Ambiguous\n---\nBody\n"
                    .into(),
            },
        );
        amb_cmd.identity.key = scoped_key(12, idx);
        fixture
            .canonical
            .create_note(shared.clone(), amb_cmd)
            .await
            .unwrap();
    }
    // (1) Non-instance foreign `get_note` hitting non-optional `query_graph` `InvalidState` when
    //     secondary `shared` narrows to `sel.project_only` mid-call must fail closed
    //     (`ResourceNotFound`) with empty egress instead of promoting `sh_big_skill` into
    //     `skill_spaces(shared)`.
    let gn_narrow_ctrl = make_settlement_ctrl(
        foreign_prov,
        shared_cp_work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let gn_narrow_reg =
        make_settlement_reg(fixture, gn_narrow_ctrl, default_settlement_catalog(fixture));
    *reads.fail_next_query_graph.lock().unwrap() =
        Some(DomainError::validation(ValidationReason::InvalidState));
    let (gn_pin_err, gn_pin_egress) = *gn_narrow_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 45, foreign_prov),
            "get_note",
            json!({"ref": sh_big_skill}),
        )
        .await
        .err()
        .expect("mid-call project-pinned foreign Skill get_note must fail closed");
    assert!(reads.fail_next_query_graph.lock().unwrap().is_none());
    assert_eq!(gn_pin_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        gn_pin_egress.is_empty(),
        "mid-call narrowed foreign Skill get_note must emit empty egress: {gn_pin_egress:?}"
    );

    // (2) `witness_scanned_instance_space`: create a real skill note in `Instance` Space and
    //     exercise `get_ability` + `list_abilities` as a normal `AgentRun` carrying `Instance`
    //     Space admission from `narrow_auth_for_provider`:
    //     - Positive control (`Skill` allowed): both `get_ability` and `list_abilities` SUCCEED,
    //       return `inst-witness-skill`, and emit `skill_spaces(Instance)`.
    //     - Stripped policy (`select_provider` strips `Skill` while keeping `UserDoc`, after
    //       `narrow_auth_for_provider` admitted `Instance` Space): `get_ability` MUST fail
    //       `ResourceNotFound` with zero `skill_spaces(Instance)` (`select_calls >= 1` proves
    //       the Instance provider policy check ran), and `list_abilities` MUST succeed
    //       without `inst-witness-skill` and with zero `skill_spaces(Instance)` (`select_calls >= 2`).
    let inst_space_id = case
        .scope
        .auth()
        .instance_space()
        .expect("fixture has Instance Space")
        .clone();
    let inst_rec = fixture.canonical.read_space(&inst_space_id).await.unwrap();
    let inst_owner_ctx = SpaceContext::new(
        fixture.human.auth().clone(),
        inst_rec.scope.clone(),
        budget(),
    )
    .unwrap();
    let mut inst_ab_dir_cmd = mutation(
        &inst_owner_ctx,
        EnsureFolderPath {
            base: None,
            path: ".abilities".into(),
        },
    );
    inst_ab_dir_cmd.identity.key = scoped_key(12, 147);
    let inst_ab_dir = fixture
        .canonical
        .ensure_folder_path(inst_owner_ctx.clone(), inst_ab_dir_cmd)
        .await
        .unwrap()
        .folder;
    let inst_skill_id = scoped_note(12, 148);
    let mut inst_skill_cmd = mutation(
        &inst_owner_ctx,
        CreateNote {
            note: inst_skill_id.clone(),
            parent: Some(inst_ab_dir.folder_id),
            slug: "inst-witness-skill".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: "---\nkind: skill\nname: inst-witness-skill\ndescription: Instance skill\n---\nBody.\n".into(),
        },
    );
    inst_skill_cmd.identity.key = scoped_key(12, 148);
    fixture
        .canonical
        .create_note(inst_owner_ctx, inst_skill_cmd)
        .await
        .unwrap();
    let inst_ref_arg = format!("note:{inst_space_id}:{inst_skill_id}");
    let inst_ctrl_ok = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 148, &case.local),
            "get_ability",
            json!({"ref": inst_ref_arg}),
        )
        .await
        .expect("positive control: get_ability on Instance skill with Skill policy succeeds");
    assert_eq!(
        inst_ctrl_ok.structured_content["name"],
        "inst-witness-skill"
    );
    assert!(
        inst_ctrl_ok.egress.skill_spaces.contains(&inst_space_id),
        "positive control get_ability on Instance skill must emit skill_spaces(Instance): {:?}",
        inst_ctrl_ok.egress
    );
    let inst_ctrl_list = case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 147, &case.local),
            "list_abilities",
            json!({"project": work_handle}),
        )
        .await
        .expect("positive control: list_abilities with Skill policy succeeds");
    assert!(
        inst_ctrl_list.egress.skill_spaces.contains(&inst_space_id),
        "positive control list_abilities must emit skill_spaces(Instance): {:?}",
        inst_ctrl_list.egress
    );
    assert!(
        inst_ctrl_list.structured_content["items"]
            .as_array()
            .expect("list_abilities positive control must return items array")
            .iter()
            .any(|entry| {
                entry["name"] == "inst-witness-skill"
                    && entry["noteId"].as_str() == Some(inst_skill_id.as_str())
            }),
        "positive control list_abilities must include Instance skill: {}",
        inst_ctrl_list.structured_content
    );

    let mut inst_strip_del =
        DelegatingControl::new(Arc::new(ControlPlane::new(case.local.provider.clone())));
    inst_strip_del.strip_skill_on = Some(Arc::new(std::sync::atomic::AtomicBool::new(true)));
    let inst_select_calls = inst_strip_del.select_calls.clone();
    let inst_strip_reg = make_settlement_reg(
        fixture,
        Arc::new(inst_strip_del),
        default_settlement_catalog(fixture),
    );
    let (inst_get_err, inst_get_egress) = *inst_strip_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 48, &case.local),
            "get_ability",
            json!({"ref": inst_ref_arg}),
        )
        .await
        .err()
        .expect("witness_scanned_instance_space must reject Instance skill when Skill is stripped");
    assert_eq!(
        inst_get_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        inst_select_calls.load(Ordering::SeqCst) >= 1,
        "unscoped get_ability on Instance skill must evaluate Instance provider policy"
    );
    assert!(
        !inst_get_egress.skill_spaces.contains(&inst_space_id),
        "witness_scanned_instance_space must not emit skill_spaces(Instance) without Skill policy: {inst_get_egress:?}"
    );
    inst_select_calls.store(0, Ordering::SeqCst);
    let inst_list = inst_strip_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 149, &case.local),
            "list_abilities",
            json!({"project": work_handle}),
        )
        .await
        .expect(
            "list_abilities with Skill stripped must still succeed without Instance skill_spaces",
        );
    assert!(
        inst_select_calls.load(Ordering::SeqCst) >= 2,
        "list_abilities must evaluate provider policy for Instance Space before witnessing it"
    );
    assert!(
        !inst_list.egress.skill_spaces.contains(&inst_space_id),
        "witness_scanned_instance_space must not emit skill_spaces(Instance) on list_abilities: {:?}",
        inst_list.egress
    );
    assert!(
        inst_list.structured_content["items"]
            .as_array()
            .expect("list_abilities stripped run must return items array")
            .iter()
            .all(|entry| {
                entry["name"] != "inst-witness-skill"
                    && entry["noteId"].as_str() != Some(inst_skill_id.as_str())
            }),
        "list_abilities with Skill stripped must omit Instance skills: {}",
        inst_list.structured_content
    );

    // (3) Primary project-pinned (`sel.project_only = Some(work)`) oversized `Skill` in
    //     `work/.abilities`: `get_ability` fails with `BudgetExceeded` + exact `NoteEgressWitness`
    //     (zero `skill_spaces`), and `use_role` attaching it omits it with exact `NoteEgressWitness`.
    let mut pr_ab_dir_cmd = mutation(
        &case.scope,
        EnsureFolderPath {
            base: Some(work.folder_id.clone()),
            path: ".abilities".into(),
        },
    );
    pr_ab_dir_cmd.identity.key = scoped_key(12, 49);
    let pr_ab_dir = fixture
        .canonical
        .ensure_folder_path(case.scope.clone(), pr_ab_dir_cmd)
        .await
        .unwrap()
        .folder;
    let pr_big_skill = scoped_note(12, 49);
    let mut pr_big_cmd = mutation(
        &case.scope,
        CreateNote {
            note: pr_big_skill.clone(),
            parent: Some(pr_ab_dir.folder_id.clone()),
            slug: "prim-pin-big".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: format!(
                "---\nkind: skill\nname: prim-pin-big\ndescription: Oversized primary skill\n---\n{}\n",
                "z".repeat(33 * 1024)
            ),
        },
    );
    pr_big_cmd.identity.key = scoped_key(12, 56);
    fixture
        .canonical
        .create_note(case.scope.clone(), pr_big_cmd)
        .await
        .unwrap();
    let prim_pin_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let prim_pin_reg =
        make_settlement_reg(fixture, prim_pin_ctrl, default_settlement_catalog(fixture));
    let (pr_big_err, pr_big_egress) = *prim_pin_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 57, &case.local),
            "get_ability",
            json!({"ref": pr_big_skill, "project": work_handle}),
        )
        .await
        .err()
        .expect("project-pinned primary oversized get_ability must fail with BudgetExceeded");
    assert_eq!(
        pr_big_err,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(
        pr_big_egress.skill_spaces.is_empty()
            && pr_big_egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == pr_big_skill),
        "project-pinned primary oversized get_ability must retain exact NoteEgressWitness without skill_spaces: {pr_big_egress:?}"
    );
    let _host_role = call(
        fixture,
        &fixture.human,
        119,
        "create_ability",
        json!({
            "kind": "role",
            "scope": {"kind": "project", "project": work_handle},
            "name": "dyn-pin-host-role",
            "instructions": "Host role attaching oversized primary skill.",
            "skills": [format!("note:{}:{}", space_id, pr_big_skill)]
        }),
    )
    .await
    .unwrap();
    let host_role_res = prim_pin_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 58, &case.local),
            "use_role",
            json!({"role": "dyn-pin-host-role", "project": work_handle}),
        )
        .await
        .expect("use_role with oversized project-pinned attached skill must omit it cleanly");
    assert!(
        !host_role_res.structured_content["omittedSkills"]
            .as_array()
            .unwrap()
            .is_empty(),
        "oversized attached skill must degrade into omittedSkills"
    );
    assert!(
        !host_role_res.egress.skill_spaces.contains(&space_id)
            && host_role_res
                .egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == pr_big_skill),
        "use_role omitting oversized project-pinned skill must retain exact NoteEgressWitness without primary skill_spaces: {:?}",
        host_role_res.egress
    );

    // (4) `use_skill` hitting `witness_ambiguous_abilities` on foreign `shared` when consent
    //     narrows mid-call after pre-admit must fail closed with empty egress.
    let amb_narrow_ctrl = make_settlement_ctrl(
        foreign_prov,
        shared_cp_work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let amb_narrow_reg = make_settlement_reg(
        fixture,
        amb_narrow_ctrl,
        default_settlement_catalog(fixture),
    );
    let (dp_amb_err, dp_amb_egress) = *amb_narrow_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 46, foreign_prov),
            "use_skill",
            json!({"skill": "dyn-ambig", "project": shared_work_handle}),
        )
        .await
        .err()
        .expect("mid-call narrowed foreign ambiguous use_skill must fail closed");
    assert_eq!(dp_amb_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(dp_amb_egress.is_empty());

    // 33(c). `collect_candidates_in_scope`: `list_abilities(view: "authoring")` without
    // `DocClass::Skill` in `read_classes` must skip `catalog.projects` completely (no `ProjectsBudget`).
    let mut no_skill_grants = case.scope.auth().spaces().clone();
    for grant in no_skill_grants.values_mut() {
        grant.read_classes.remove(&DocClass::Skill);
    }
    let no_skill_auth = case
        .scope
        .auth()
        .for_agent_run(
            scoped_run(12, 47),
            space_id.clone(),
            ChatAudience::Personal,
            no_skill_grants,
        )
        .unwrap();
    let no_skill_reg = make_settlement_reg(
        fixture,
        Arc::new(ControlPlane::new(case.local.provider.clone())),
        super::boundary_invariants::settlement_catalog(fixture, SettlementFault::ProjectsBudget),
    );
    let no_skill_ok = no_skill_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(no_skill_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(12, 47),
            },
            "list_abilities",
            json!({"view": "authoring"}),
        )
        .await
        .expect("authoring list_abilities without Skill read_class must skip catalog.projects");
    assert!(no_skill_ok.structured_content["items"].is_array());
}

#[allow(clippy::too_many_lines)]
async fn space_wide_and_proposal_scope_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    foreign_prov: &LoopbackProvider,
    work: &FolderRef,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
    kp_keeper_auth: &EngineAuthContext,
) {
    let fixture = case.fixture;
    let shared_space = fixture
        .canonical
        .read_space(&shared.scope().space_id)
        .await
        .unwrap();
    let work_handle = format!("{}/work", case.slug);
    let shared_work_handle = format!("{}/cp-work", shared_space.slug);
    let shared_cp_work = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(3, 1),
    };

    // 34(a). Space-wide `search(project = work)` hitting empty-delta `FolderDisclosureBudget(work)`
    // BEFORE recording any folder witness: control run with preserved consent returns `BudgetExceeded`,
    // while narrowing mid-call to `project_only = Some(work)` (SAME project!) must fail closed.
    let sw_ret_ctrl_ok = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
    );
    let sw_ret_reg_ok = make_settlement_reg(
        fixture,
        sw_ret_ctrl_ok,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(work.clone()),
        ),
    );
    let (sw_ret_ok_err, sw_ret_ok_egress) = *sw_ret_reg_ok
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 150, &case.local),
            "search",
            json!({"query": "anything", "project": work_handle}),
        )
        .await
        .err()
        .expect("control search FolderDisclosureBudget(work) must fail with BudgetExceeded");
    assert_eq!(
        sw_ret_ok_err,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(
        sw_ret_ok_egress.is_empty(),
        "FolderDisclosureBudget(work) must fail before recording any witness: {sw_ret_ok_egress:?}"
    );
    let sw_ret_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let sw_ret_reg = make_settlement_reg(
        fixture,
        sw_ret_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(work.clone()),
        ),
    );
    let (sw_ret_err, sw_ret_egress) = *sw_ret_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 50, &case.local),
            "search",
            json!({"query": "anything", "project": work_handle}),
        )
        .await
        .err()
        .expect("Space-wide search(project=work) narrowed to project_only=work must fail closed");
    assert_eq!(sw_ret_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(sw_ret_egress.is_empty());
    assert!(sw_ret_ctrl.select_calls.load(Ordering::SeqCst) >= 2);

    // 34(b). Space-wide `list_notes(project = work)` hitting empty-delta `FolderDisclosureBudget(work)`
    // BEFORE recording any folder witness (without triggering `stale_child_cursor`):
    // control run pinned to `work` preserves `BudgetExceeded`, while Space-wide narrowed mid-call
    // to `project_only = Some(work)` must fail closed via `executed_space_wide`.
    let sw_dir_pin_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let sw_dir_pin_reg = make_settlement_reg(
        fixture,
        sw_dir_pin_ctrl,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(work.clone()),
        ),
    );
    let (sw_dir_pin_err, sw_dir_pin_egress) = *sw_dir_pin_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 151, &case.local),
            "list_notes",
            json!({"project": work_handle}),
        )
        .await
        .err()
        .expect(
            "project-pinned list_notes FolderDisclosureBudget(work) must fail with BudgetExceeded",
        );
    assert_eq!(
        sw_dir_pin_err,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(sw_dir_pin_egress.is_empty());
    let sw_dir_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let sw_dir_reg = make_settlement_reg(
        fixture,
        sw_dir_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(work.clone()),
        ),
    );
    let (sw_dir_err, sw_dir_egress) = *sw_dir_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 51, &case.local),
            "list_notes",
            json!({"project": work_handle}),
        )
        .await
        .err()
        .expect(
            "Space-wide list_notes(project=work) narrowed to project_only=work must fail closed",
        );
    assert_eq!(sw_dir_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(sw_dir_egress.is_empty());
    assert!(sw_dir_ctrl.select_calls.load(Ordering::SeqCst) >= 2);

    // 34(c). Space-wide `Keeper` `list_abilities(scope = "project")` with pre-resolved
    // `primary_project = Some(work)` (NO explicit `"project"` handle so `resolve_project_in`
    // does NOT register a Space-wide scope beforehand, and `skills_allowed == false` so ZERO
    // `skill_spaces` is recorded): control run preserves `BudgetExceeded` with empty egress;
    // narrowing mid-call to `project_only = Some(work)` must fail closed solely via
    // `scans_space_root` recording a `SpaceWide` observed scope in `list_with_project`.
    let make_keeper_ctx = |id: u8| McpInvocationContext {
        account: AccountContext::new(kp_keeper_auth.clone(), budget()),
        target: EgressTarget::InAppProvider {
            provider: case.local.resource.id.clone(),
            model: case.local.model.clone(),
            primary_project: Some(work.clone()),
        },
        request_key: scoped_key(12, id),
    };
    let sw_ab_ok_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
    );
    let sw_ab_ok_reg = make_settlement_reg(
        fixture,
        sw_ab_ok_ctrl,
        super::boundary_invariants::settlement_catalog(fixture, SettlementFault::SkillsBudget),
    );
    let (sw_ab_ok_err, sw_ab_ok_egress) = *sw_ab_ok_reg
        .call_tool_with_egress_for_test(
            make_keeper_ctx(152),
            "list_abilities",
            json!({"scope": "project"}),
        )
        .await
        .err()
        .expect("Keeper control list_abilities SkillsBudget must fail with BudgetExceeded");
    assert_eq!(
        sw_ab_ok_err,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(
        sw_ab_ok_egress.is_empty(),
        "Keeper SkillsBudget with implicit primary_project must emit empty egress: {sw_ab_ok_egress:?}"
    );
    let sw_ab_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let sw_ab_reg = make_settlement_reg(
        fixture,
        sw_ab_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(fixture, SettlementFault::SkillsBudget),
    );
    let (sw_ab_err, sw_ab_egress) = *sw_ab_reg
        .call_tool_with_egress_for_test(
            make_keeper_ctx(52),
            "list_abilities",
            json!({"scope": "project"}),
        )
        .await
        .err()
        .expect("Space-wide Keeper list_abilities(implicit primary_project=work) narrowed to project_only=work must fail closed");
    assert_eq!(sw_ab_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(sw_ab_egress.is_empty());
    assert!(sw_ab_ctrl.select_calls.load(Ordering::SeqCst) >= 2);

    // 34(d). `proposals.rs::plan_memory` (`RememberAboutProject`): narrowing to `peer` between
    // `inspect_memory_target` and post-inspect `admit_folder_boundary` must fail closed BEFORE
    // any `disclosure(Folder(work))` call (`inspect_calls == 1`, `work_disclosures == 0`).
    let pm_ctrl = make_settlement_ctrl(
        &case.local,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let pm_disclosures = Arc::new(AtomicUsize::new(0));
    let pm_reg = make_settlement_reg(
        fixture,
        pm_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::CountFolderDisclosure(work.clone(), pm_disclosures.clone()),
        ),
    );
    let pm_auth = case.run(PROPOSAL);
    pm_auth.taint().mark_external_read();
    let (pm_err, pm_egress) = *pm_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(pm_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(12, 53),
            },
            binding.clone(),
            "remember_about_project",
            json!({"project": work_handle, "observation": "Narrowed before plan_memory boundary."}),
        )
        .await
        .err()
        .expect("plan_memory RememberAboutProject narrowed to peer must fail closed");
    assert_eq!(pm_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(pm_egress.is_empty());
    assert_eq!(
        pm_ctrl.inspect_calls.load(Ordering::SeqCst),
        1,
        "inspect_memory_target must have run once before admit_folder_boundary rejected"
    );
    assert_eq!(
        pm_disclosures.load(Ordering::SeqCst),
        0,
        "admit_folder_boundary must reject before record_folder_origin calls disclosure(Folder(work))"
    );
    assert!(pm_ctrl.select_calls.load(Ordering::SeqCst) >= 2);

    // 34(e). `session/address.rs`: `AuthenticationFailed` in `project_by_slug` (explicit foreign
    // project) and `project` (`project_for_folder`) must preserve `AuthenticationFailed` with
    // empty egress, zero external taint, and ZERO post-error `select_provider` re-checks.
    let pbs_ctrl = make_settlement_ctrl(
        foreign_prov,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
    );
    let pbs_af_reg = make_settlement_reg(
        fixture,
        pbs_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::ProjectBySlugAuthFailed(shared.scope().space_id.clone()),
        ),
    );
    let pbs_ctx = make_settlement_ctx(case, 12, 54, foreign_prov);
    let pbs_auth = pbs_ctx.account.auth().clone();
    let (pbs_err, pbs_egress) = *pbs_af_reg
        .call_tool_with_egress_for_test(
            pbs_ctx,
            "list_notes",
            json!({"project": shared_work_handle}),
        )
        .await
        .err()
        .expect("ProjectBySlugAuthFailed on foreign project must fail");
    assert_eq!(
        pbs_err,
        PortError::Domain(DomainError::AuthenticationFailed)
    );
    assert!(pbs_egress.is_empty());
    assert!(!pbs_auth.taint().is_tainted());
    assert_eq!(
        pbs_ctrl.select_calls.load(Ordering::SeqCst),
        1,
        "AuthenticationFailed in project_by_slug must not trigger post-error select_provider re-confinement"
    );

    let pf_ctrl = make_settlement_ctrl(
        foreign_prov,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
    );
    let pf_af_reg = make_settlement_reg(
        fixture,
        pf_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::ProjectAuthFailed(shared_cp_work.clone()),
        ),
    );
    let pf_ctx = make_settlement_ctx(case, 12, 154, foreign_prov);
    let pf_auth = pf_ctx.account.auth().clone();
    let (pf_err, pf_egress) = *pf_af_reg
        .call_tool_with_egress_for_test(
            pf_ctx,
            "list_notes",
            json!({"project": shared_work_handle}),
        )
        .await
        .err()
        .expect("ProjectAuthFailed in project_for_folder must fail");
    assert_eq!(pf_err, PortError::Domain(DomainError::AuthenticationFailed));
    assert!(pf_egress.is_empty());
    assert!(!pf_auth.taint().is_tainted());
    assert_eq!(
        pf_ctrl.select_calls.load(Ordering::SeqCst),
        1,
        "AuthenticationFailed in project_for_folder must not trigger post-error select_provider re-confinement"
    );
}

async fn batch_os_and_journal_plan_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    shared_cp_work: &FolderRef,
    foreign_prov: &LoopbackProvider,
    work: &FolderRef,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let work_handle = format!("{}/work", case.slug);

    // 34(f). `resolve_batch_links` tentative abort: `create_notes` item 0 references item 1 by
    // `toTitle`:
    //   - Attempt 1 (fresh creates committed): `edit_note` fails with `AuthenticationFailed`,
    //     mapped to `Unavailable(Unknown, RetrySameCommand)` because notes 0 & 1 committed.
    //   - Attempt 2 (replayed creates, `!has_real_commit()`): `edit_note` fails with
    //     `AuthenticationFailed`, returned directly and aborting tentative `create_link_bindings`.
    //   - Attempt 3 (retry): cleanly re-plans and upgrades the authored link.
    let rbl_args = json!({
        "project": work_handle,
        "notes": [
            {
                "title": "RBL Source",
                "body": "Body.",
                "links": [{"relation": "references", "toTitle": "RBL Sibling"}]
            },
            {"title": "RBL Sibling", "body": "Target."}
        ]
    });
    let rbl_ctrl = Arc::new(DelegatingControl::new(Arc::new(ControlPlane::new(
        case.local.provider.clone(),
    ))));
    let rbl_reg = make_settlement_reg(
        fixture,
        rbl_ctrl.clone(),
        default_settlement_catalog(fixture),
    );
    *reads.fail_next_edit_domain.lock().unwrap() = Some(DomainError::AuthenticationFailed);
    let (rbl_err_1, _rbl_egress_1) = *rbl_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 55, &case.local),
            "create_notes",
            rbl_args.clone(),
        )
        .await
        .err()
        .expect("resolve_batch_links AuthenticationFailed after fresh creates must fail attempt 1");
    assert!(
        matches!(
            rbl_err_1,
            PortError::Unavailable(ref f)
                if f.effect() == CommitEffect::Unknown
                    && f.retry() == RetryAdvice::RetrySameCommand
        ),
        "attempt 1 after fresh note creates must map to Unavailable(Unknown, RetrySameCommand): {rbl_err_1:?}"
    );
    let rbl_key_1 = rbl_ctrl
        .recorded_dedup
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("create_link_bindings journal key must be recorded before edit_note");
    assert!(
        rbl_ctrl
            .aborted_dedup
            .lock()
            .unwrap()
            .contains(&rbl_key_1.request_key),
        "attempt 1 failure must have aborted tentative create_link_bindings"
    );
    assert!(
        fixture
            .control
            .lookup_mcp_dedup(
                make_settlement_ctx(case, 12, 55, &case.local).account,
                rbl_key_1.clone(),
            )
            .await
            .unwrap()
            .is_none(),
        "attempt 1 failure must have deleted create_link_bindings from mcp_dedup"
    );
    rbl_ctrl.aborted_dedup.lock().unwrap().clear();
    *reads.fail_next_edit_domain.lock().unwrap() = Some(DomainError::AuthenticationFailed);
    let (rbl_err_2, _rbl_egress_2) = *rbl_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 55, &case.local),
            "create_notes",
            rbl_args.clone(),
        )
        .await
        .err()
        .expect("resolve_batch_links AuthenticationFailed on replay must fail attempt 2");
    assert_eq!(
        rbl_err_2,
        PortError::Domain(DomainError::AuthenticationFailed)
    );
    assert!(
        rbl_ctrl
            .aborted_dedup
            .lock()
            .unwrap()
            .contains(&rbl_key_1.request_key),
        "attempt 2 failure must have aborted tentative create_link_bindings"
    );
    assert!(
        fixture
            .control
            .lookup_mcp_dedup(
                make_settlement_ctx(case, 12, 55, &case.local).account,
                rbl_key_1,
            )
            .await
            .unwrap()
            .is_none(),
        "attempt 2 failure must have deleted create_link_bindings from mcp_dedup"
    );
    let rbl_retry = rbl_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 55, &case.local),
            "create_notes",
            rbl_args,
        )
        .await
        .expect("retry after resolve_batch_links tentative abort must succeed cleanly");
    assert_eq!(
        rbl_retry.structured_content["results"][0]["outcome"],
        json!("created")
    );
    assert_eq!(
        rbl_retry.structured_content["results"][1]["outcome"],
        json!("created")
    );
    assert!(
        rbl_retry.structured_content["results"][0]
            .get("linkError")
            .is_none(),
        "upgraded sibling link must not report linkError: {:?}",
        rbl_retry.structured_content
    );
    let rbl_src_id = NoteId::parse(
        rbl_retry.structured_content["results"][0]["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let rbl_sib_id = rbl_retry.structured_content["results"][1]["noteId"]
        .as_str()
        .unwrap();
    let rbl_src_doc = fixture
        .canonical
        .get_note(
            case.scope.clone(),
            GetNote {
                note: rbl_src_id,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let rbl_src_body = rbl_src_doc
        .document
        .explicit_read(case.scope.auth())
        .unwrap();
    assert!(
        rbl_src_body.contains(rbl_sib_id),
        "upgraded sibling link must reference sibling note ID {rbl_sib_id}: {rbl_src_body}"
    );

    // 35(a). O(S) `select_calls` in `create_many`:
    //   (1) 12 items all failing in `prepare_links_journaled` (before any `corpus_writer`
    //       acquisition): every item must report `ok: false, error: "resource_not_found"`,
    //       zero canonical creates, and `select_calls <= 6`.
    //   (2) 10 items where item 0 succeeds (setting `needs_reconfine = true`) and consent
    //       narrows to `peer` before item 1: failed re-confine must cache the error and reset
    //       `needs_reconfine` so items 2..10 perform zero additional `select_provider` RPCs.
    let os_cm_ctrl = make_settlement_ctrl(
        &case.local,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
    );
    let os_cm_reg = make_settlement_reg(
        fixture,
        os_cm_ctrl.clone(),
        default_settlement_catalog(fixture),
    );
    let missing_link_target = scoped_note(12, 250);
    let os_cm_notes: Vec<Value> = (0..12)
        .map(|i| {
            json!({
                "title": format!("OS Missing Link {i}"),
                "body": "Body",
                "links": [{"relation": "references", "to": missing_link_target}],
            })
        })
        .collect();
    let creates_before = reads.create_note_at_calls.load(Ordering::SeqCst);
    let os_cm_res = os_cm_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 60, &case.local),
            "create_notes",
            json!({"project": work_handle, "notes": os_cm_notes}),
        )
        .await
        .unwrap();
    let os_cm_results = os_cm_res.structured_content["results"].as_array().unwrap();
    assert_eq!(os_cm_results.len(), 12);
    for (idx, row) in os_cm_results.iter().enumerate() {
        assert_eq!(row["ok"], json!(false), "item {idx} must fail");
        assert_eq!(
            row["error"],
            json!("resource_not_found"),
            "item {idx} must report resource_not_found"
        );
    }
    assert_eq!(
        reads.create_note_at_calls.load(Ordering::SeqCst),
        creates_before,
        "failing items in prepare_links_journaled must perform zero canonical creates"
    );
    assert!(
        os_cm_ctrl.select_calls.load(Ordering::SeqCst) <= 6,
        "create_many failing items without writer acquisition must stay O(S), got {} select_calls for 12 items",
        os_cm_ctrl.select_calls.load(Ordering::SeqCst)
    );

    let os_rec_ctrl = make_settlement_ctrl(
        &case.local,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(3),
        None,
    );
    let os_rec_reg = make_settlement_reg(
        fixture,
        os_rec_ctrl.clone(),
        default_settlement_catalog(fixture),
    );
    let os_rec_notes: Vec<Value> = (0..10)
        .map(|i| json!({"title": format!("OS Reconfine Cache {i}"), "body": "Body"}))
        .collect();
    let rec_creates_before = reads.create_note_at_calls.load(Ordering::SeqCst);
    let work_notes_before: std::collections::BTreeSet<_> = fixture
        .canonical
        .vault_folder_notes(&case.scope, &work.folder_id, None, 256)
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let os_rec_outcome = os_rec_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 160, &case.local),
            "create_notes",
            json!({"project": work_handle, "notes": os_rec_notes}),
        )
        .await;
    let rec_creates_delta = reads.create_note_at_calls.load(Ordering::SeqCst) - rec_creates_before;
    assert!(
        (1..10).contains(&rec_creates_delta),
        "create_many must commit at least item 0 before narrowing and stop creating later items, got {rec_creates_delta} creates"
    );
    let work_notes_after = fixture
        .canonical
        .vault_folder_notes(&case.scope, &work.folder_id, None, 256)
        .await
        .unwrap();
    let newly_created: Vec<_> = work_notes_after
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| !work_notes_before.contains(id))
        .collect();
    assert!(
        (1..10).contains(&newly_created.len()),
        "at least item 0 (and fewer than all 10) must actually exist in work after mid-batch narrowing, got {}",
        newly_created.len()
    );
    let mut found_item_0 = false;
    for note_id in &newly_created {
        let meta = fixture
            .canonical
            .get_note_metadata(
                case.scope.clone(),
                GetNote {
                    note: note_id.clone(),
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .unwrap();
        if meta.provenance.as_ref().map(|p| p.title.as_str()) == Some("OS Reconfine Cache 0") {
            found_item_0 = true;
            break;
        }
    }
    assert!(
        found_item_0,
        "item 0 (\"OS Reconfine Cache 0\") must actually exist among the created notes in work"
    );
    let (os_rec_err, _) = *os_rec_outcome
        .err()
        .expect("batch with committed item 0 followed by mid-batch narrowing must fail closed on receipt re-confinement");
    assert!(
        matches!(
            os_rec_err,
            PortError::Unavailable(ref failure)
                if failure.effect() == notarium_core::error::CommitEffect::Unknown
                    && failure.retry() == notarium_core::error::RetryAdvice::RetrySameCommand
        ),
        "committed create_many failing receipt re-confinement must return Unavailable(Unknown, RetrySameCommand), got {os_rec_err:?}"
    );
    let rec_selects = os_rec_ctrl.select_calls.load(Ordering::SeqCst);
    assert!(
        (4..=8).contains(&rec_selects),
        "create_many failed re-confine must cache failure instead of O(N) select_provider calls, got {rec_selects}"
    );

    // 35(b). O(S) `select_calls` and `locate_notes` dedup in `LinkMany` proposal with 6 colliding
    // `NoteId` items across 2 unique `from` IDs: assert exact `ResourceNotFound`, foreign
    // `space_metadata` witness, external taint, `select_calls <= 6` (`S` in `needs_proposal` +
    // `2*S` pre+post cross-Space cut in `settle_proposal_fatal_error`), and `locate_notes == 4`
    // (2 in `needs_proposal` + 2 in `plan_links` cache).
    let os_col_a = scoped_note(12, 61);
    let os_col_b = scoped_note(12, 62);
    for (idx, note_id) in [(61u8, &os_col_a), (62u8, &os_col_b)] {
        case.note(
            work,
            note_id.clone(),
            &format!("os-col-{idx}"),
            DocClass::UserDoc,
        )
        .await;
        let mut sh_cmd = mutation(
            shared,
            CreateNote {
                note: note_id.clone(),
                parent: Some(shared_cp_work.folder_id.clone()),
                slug: format!("os-col-{idx}"),
                class: DocClass::UserDoc,
                folder_page: false,
                carrier: "# Colliding\n".into(),
            },
        );
        sh_cmd.identity.key = scoped_key(12, idx);
        fixture
            .canonical
            .create_note(shared.clone(), sh_cmd)
            .await
            .unwrap();
    }
    let os_lm_ctrl = make_settlement_ctrl(
        foreign_prov,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        None,
    );
    let os_lm_locates = Arc::new(AtomicUsize::new(0));
    let os_lm_reg = make_settlement_reg(
        fixture,
        os_lm_ctrl.clone(),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::CountLocateNotes(os_lm_locates.clone()),
        ),
    );
    let os_lm_auth = case.run(PROPOSAL);
    let (os_lm_err, os_lm_egress) = *os_lm_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(os_lm_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(12, 63),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [
                    {"from": os_col_a, "relation": "references", "toTitle": "T0"},
                    {"from": os_col_a, "relation": "references", "toTitle": "T1"},
                    {"from": os_col_b, "relation": "references", "toTitle": "T2"},
                    {"from": os_col_b, "relation": "references", "toTitle": "T3"},
                    {"from": os_col_a, "relation": "references", "toTitle": "T4"},
                    {"from": os_col_b, "relation": "references", "toTitle": "T5"},
                ]
            }),
        )
        .await
        .err()
        .expect("all-colliding link_many proposal must fail with ResourceNotFound");
    assert_eq!(os_lm_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        os_lm_egress
            .space_metadata
            .contains(&shared.scope().space_id),
        "all-colliding foreign LinkMany must preserve foreign space_metadata witness: {os_lm_egress:?}"
    );
    assert!(
        os_lm_auth.taint().has_external_read(),
        "all-colliding foreign LinkMany must commit external read taint"
    );
    assert!(
        os_lm_ctrl.select_calls.load(Ordering::SeqCst) <= 6,
        "LinkMany colliding items must stay O(S), got {} select_calls",
        os_lm_ctrl.select_calls.load(Ordering::SeqCst)
    );
    assert_eq!(
        os_lm_locates.load(Ordering::SeqCst),
        4,
        "6 colliding links over 2 unique `from` IDs must call locate_notes exactly 4 times (2 in needs_proposal + 2 cached in plan_links)"
    );
}

#[allow(clippy::too_many_lines)]
async fn journal_plan_and_session_fault_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    shared_cp_work: &FolderRef,
    foreign_prov: &LoopbackProvider,
    work: &FolderRef,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let work_handle = format!("{}/work", case.slug);

    // 36(a). `note_tools.rs::route_inner` `journal_plan("note_route")` empty-delta
    // `BudgetExceeded` (from `fail_note_metadata_for` after `observe_note_with_class` found the
    // note) must fail closed when narrowed mid-call to `peer` (`observed_scope`, not `None`).
    let rt_note = scoped_note(12, 70);
    case.note(work, rt_note.clone(), "rt-jp-note", DocClass::UserDoc)
        .await;
    let rt_ctrl = make_settlement_ctrl(
        &case.local,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let rt_reg = make_settlement_reg(
        fixture,
        rt_ctrl.clone(),
        default_settlement_catalog(fixture),
    );
    *reads.fail_note_metadata_for.lock().unwrap() = Some((
        rt_note.clone(),
        DomainError::validation(ValidationReason::BudgetExceeded),
    ));
    let (rt_err, rt_egress) = *rt_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 70, &case.local),
            "delete_note",
            json!({"ref": rt_note}),
        )
        .await
        .err()
        .expect("narrowed journal_plan note_route empty-delta BudgetExceeded must fail closed");
    assert!(reads.fail_note_metadata_for.lock().unwrap().is_none());
    assert_eq!(rt_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(rt_egress.is_empty());
    assert!(rt_ctrl.select_calls.load(Ordering::SeqCst) >= 2);

    // 36(b). `proposals.rs::prepare`: inject `BudgetExceeded` on the OWNER `catalog.note` lookup
    // AFTER `observed_scope` is recorded at `proposals.rs:214` (skip = 1 passes the provider
    // preflight lookup, fails the owner lookup). Control run without stripping `UserDoc` preserves
    // `BudgetExceeded` (`fired == true`); stripping `UserDoc` mid-call collapses it to
    // `ResourceNotFound` via observed target `NoteFacts` scope (while `fired == true`).
    let pr_target = scoped_note(12, 71);
    let mut pr_t_cmd = mutation(
        shared,
        CreateNote {
            note: pr_target.clone(),
            parent: Some(shared_cp_work.folder_id.clone()),
            slug: "pr-target-scope".into(),
            class: DocClass::UserDoc,
            folder_page: false,
            carrier: "# Target Scope\n".into(),
        },
    );
    pr_t_cmd.identity.key = scoped_key(12, 71);
    fixture
        .canonical
        .create_note(shared.clone(), pr_t_cmd)
        .await
        .unwrap();
    // Exercise BOTH `skip = 0` (early `admit_proposal_targets` owner lookup at
    // `proposals.rs:204 -> 435`) and `skip = 1` (later draft planning at `note_tools/proposal.rs:1886`).
    for (skip_n, strip_at, ok_key, strip_key) in [(0usize, 2usize, 171u8, 71u8), (1, 3, 172, 72)] {
        let pr_ok_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pr_ok_reg = make_settlement_reg(
            fixture,
            make_settlement_ctrl(
                foreign_prov,
                work.clone(),
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
                None,
                None,
            ),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::NoteBudgetAfterN {
                    note: pr_target.clone(),
                    skip: Arc::new(AtomicUsize::new(skip_n)),
                    fired: pr_ok_fired.clone(),
                },
            ),
        );
        let (pr_ok_err, _) = *pr_ok_reg
            .call_personal_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(12, ok_key),
                },
                binding.clone(),
                "edit_note",
                json!({"ref": pr_target, "operation": "append", "content": "Edited."}),
            )
            .await
            .err()
            .expect("control proposals::prepare owner lookup BudgetExceeded must fail");
        assert!(
            pr_ok_fired.load(Ordering::SeqCst),
            "skip={skip_n}: owner catalog.note BudgetExceeded injection must fire on control run"
        );
        assert_eq!(
            pr_ok_err,
            PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
        );

        let pr_strip_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pr_ctrl = make_settlement_ctrl(
            foreign_prov,
            work.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
            Some((strip_at, DocClass::UserDoc)),
        );
        let pr_reg = make_settlement_reg(
            fixture,
            pr_ctrl.clone(),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::NoteBudgetAfterN {
                    note: pr_target.clone(),
                    skip: Arc::new(AtomicUsize::new(skip_n)),
                    fired: pr_strip_fired.clone(),
                },
            ),
        );
        let pr_auth = case.run(PROPOSAL);
        let (pr_err, pr_egress) = *pr_reg
            .call_personal_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(pr_auth, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(12, strip_key),
                },
                binding.clone(),
                "edit_note",
                json!({"ref": pr_target, "operation": "append", "content": "Edited."}),
            )
            .await
            .err()
            .expect("proposals::prepare with stripped target UserDoc consent must fail closed");
        assert!(
            pr_strip_fired.load(Ordering::SeqCst),
            "skip={skip_n}: owner catalog.note BudgetExceeded injection must fire BEFORE UserDoc strip settles"
        );
        assert_eq!(pr_err, PortError::Domain(DomainError::ResourceNotFound));
        assert!(
            pr_egress.notes.is_empty()
                && pr_egress.space_metadata.contains(&shared.scope().space_id),
            "skip={skip_n}: proposals::prepare with stripped UserDoc must drop note witnesses while retaining live foreign space_metadata witness: {pr_egress:?}"
        );
    }

    // 36(c). `session.rs` (`whoami` & `get_my_projects`): verify exact Space visit order and fail
    // INSIDE the second Space's `try_narrowed_space` BEFORE `narrowed` is returned (so `failed_scope`
    // must already hold the second Space, not the skipped first Space). With consent preserved on
    // Space #2 -> `BudgetExceeded`; with consent revoked on Space #2 on settlement recheck ->
    // `ResourceNotFound` with empty egress.
    for (tool, id_base) in [("whoami", 73u8), ("get_my_projects", 173u8)] {
        let visited_ok = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut ctrl_ok =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        ctrl_ok.second_space_fault = Some((visited_ok.clone(), false));
        let reg_ok = make_settlement_reg(
            fixture,
            Arc::new(ctrl_ok),
            default_settlement_catalog(fixture),
        );
        let (ok_err, _) = *reg_ok
            .call_tool_with_egress_for_test(
                make_settlement_ctx(case, 12, id_base, foreign_prov),
                tool,
                json!({}),
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("{tool} failing in 2nd try_narrowed_space must fail"));
        assert_eq!(
            ok_err,
            PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded)),
            "{tool} with live 2nd Space must preserve BudgetExceeded"
        );
        {
            let v = visited_ok.lock().unwrap();
            assert!(
                v.len() >= 3 && v[0] != v[1] && v[2] == v[1],
                "{tool} recheck must verify 2nd Space: {v:?}"
            );
        }
        let visited_rev = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut ctrl_rev =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        ctrl_rev.second_space_fault = Some((visited_rev.clone(), true));
        let reg_rev = make_settlement_reg(
            fixture,
            Arc::new(ctrl_rev),
            default_settlement_catalog(fixture),
        );
        let (rev_err, rev_egress) = *reg_rev
            .call_tool_with_egress_for_test(
                make_settlement_ctx(case, 12, id_base + 1, foreign_prov),
                tool,
                json!({}),
            )
            .await
            .err()
            .unwrap_or_else(|| {
                panic!("{tool} failing in 2nd try_narrowed_space with revoked consent must fail")
            });
        assert_eq!(
            rev_err,
            PortError::Domain(DomainError::ResourceNotFound),
            "{tool} with revoked 2nd Space must collapse BudgetExceeded to ResourceNotFound"
        );
        assert!(rev_egress.is_empty());
        {
            let v = visited_rev.lock().unwrap();
            assert!(
                v.len() >= 3 && v[0] != v[1] && v[2] == v[1],
                "{tool} revoked recheck must verify 2nd Space: {v:?}"
            );
        }
    }

    // 36(d). `organize/folders.rs::handle` `journal_plan("folder-route")` empty-delta
    // `BudgetExceeded` injected DIRECTLY in `address.resolve` (`organize/folders.rs:805`, right
    // after setting `observed_scope` and BEFORE any witness or `map_folder_error` runs):
    // control run preserves `BudgetExceeded`; narrowing mid-call to `peer` collapses to
    // `ResourceNotFound` solely via `observed_scope`.
    let _fr_plain = case.folder("work/fr-jp-plain").await;
    let fr_ok_reg = make_settlement_reg(
        fixture,
        make_settlement_ctrl(
            &case.local,
            peer.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
            None,
        ),
        default_settlement_catalog(fixture),
    );
    *reads.fail_next_resolve_folder_domain.lock().unwrap() =
        Some(DomainError::validation(ValidationReason::BudgetExceeded));
    let (fr_ok_err, fr_ok_egress) = *fr_ok_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 175, &case.local),
            "move_folder",
            json!({"project": work_handle, "folder": "fr-jp-plain", "toFolder": "fr-jp-plain"}),
        )
        .await
        .err()
        .expect("control folder-route resolve_folder_path BudgetExceeded must fail");
    assert!(
        reads
            .fail_next_resolve_folder_domain
            .lock()
            .unwrap()
            .is_none()
    );
    assert_eq!(
        fr_ok_err,
        PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
    );
    assert!(
        fr_ok_egress.is_empty(),
        "empty-delta resolve_folder_path BudgetExceeded must emit empty egress: {fr_ok_egress:?}"
    );
    let fr_jp_ctrl = make_settlement_ctrl(
        &case.local,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let fr_jp_reg = make_settlement_reg(
        fixture,
        fr_jp_ctrl.clone(),
        default_settlement_catalog(fixture),
    );
    *reads.fail_next_resolve_folder_domain.lock().unwrap() =
        Some(DomainError::validation(ValidationReason::BudgetExceeded));
    let (fr_jp_err, fr_jp_egress) = *fr_jp_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 12, 75, &case.local),
            "move_folder",
            json!({"project": work_handle, "folder": "fr-jp-plain", "toFolder": "fr-jp-plain"}),
        )
        .await
        .err()
        .expect("narrowed journal_plan folder-route resolve_folder_path BudgetExceeded must fail closed");
    assert!(
        reads
            .fail_next_resolve_folder_domain
            .lock()
            .unwrap()
            .is_none()
    );
    assert_eq!(fr_jp_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(fr_jp_egress.is_empty());
    assert!(fr_jp_ctrl.select_calls.load(Ordering::SeqCst) >= 2);
}

#[allow(clippy::too_many_lines)]
async fn multi_scope_drift_and_proposal_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    shared_cp_work: &FolderRef,
    foreign_prov: &LoopbackProvider,
    work: &FolderRef,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
) -> NoteId {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let space_id = case.scope.scope().space_id.clone();
    let shared_space = fixture
        .canonical
        .read_space(&shared.scope().space_id)
        .await
        .unwrap();
    let shared_work_handle = format!("{}/cp-work", shared_space.slug);

    // 37(a). `note_tools.rs` `SpaceReadOnly` project drift:
    // 37(a). `record_known_or_id_note_witness` (`note_tools.rs:422-438`):
    // Lock `work` BEFORE invoking `delete_note` so `authorize_note_write_with_witness` fails
    // pre-write with `SpaceReadOnly` (canonical `delete_note` is NEVER called!), then unlock
    // and move `drift_note` to `peer` while `record_known_or_id_note_witness` is paused before
    // reading live metadata. Control run returns `SpaceReadOnly` with `space_metadata`;
    // narrowing mid-call to `peer` collapses `SpaceReadOnly` to `ResourceNotFound`.
    for (narrow, id_byte) in [(false, 80u8), (true, 81u8)] {
        let drift_note = scoped_note(13, id_byte);
        case.note(
            work,
            drift_note.clone(),
            &format!("ro-drift-{id_byte}"),
            DocClass::UserDoc,
        )
        .await;
        let drift_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drift_ctrl =
            make_settlement_ctrl(&case.local, peer.clone(), drift_active.clone(), None, None);
        let drift_reg =
            make_settlement_reg(fixture, drift_ctrl, default_settlement_catalog(fixture));
        fixture
            .canonical
            .set_folder_write_lock(case.scope.clone(), work.folder_id.clone(), true)
            .await
            .unwrap();
        let deletes_before = reads.note_delete_calls.load(Ordering::SeqCst);
        let (meta_arr, meta_rel) = reads.pause_note_metadata_for(drift_note.clone());
        let mut pending = Box::pin(drift_reg.call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, id_byte, &case.local),
            "delete_note",
            json!({"ref": drift_note}),
        ));
        tokio::select! {
            res = &mut pending => panic!("delete_note finished before pre-write SpaceReadOnly metadata lookup: {:?}", res.err()),
            arrived = meta_arr => { arrived.unwrap(); }
        }
        assert_eq!(
            reads.note_delete_calls.load(Ordering::SeqCst),
            deletes_before,
            "pre-write authorize_note_write_with_witness must trigger BEFORE canonical delete_note"
        );
        fixture
            .canonical
            .set_folder_write_lock(case.scope.clone(), work.folder_id.clone(), false)
            .await
            .unwrap();
        let mut mv_cmd = mutation(
            &case.scope,
            MoveNote {
                note: drift_note.clone(),
                parent: Some(peer.folder_id.clone()),
                slug: format!("ro-drift-moved-{id_byte}"),
            },
        );
        mv_cmd.identity.key = scoped_key(13, id_byte + 10);
        fixture
            .canonical
            .move_note(case.scope.clone(), mv_cmd)
            .await
            .unwrap();
        if narrow {
            drift_active.store(true, Ordering::SeqCst);
        }
        meta_rel.send(()).unwrap();
        let (err, egress) = *pending
            .await
            .err()
            .expect("pre-write SpaceReadOnly after write lock must fail");
        assert_eq!(
            reads.note_delete_calls.load(Ordering::SeqCst),
            deletes_before,
            "canonical delete_note must never run when pre-write lock triggers"
        );
        if narrow {
            assert_eq!(
                err,
                PortError::Domain(DomainError::ResourceNotFound),
                "SpaceReadOnly project drift under project_only=peer must collapse via space_metadata"
            );
            assert!(
                egress.is_empty(),
                "collapsed SpaceReadOnly drift must emit empty egress: {egress:?}"
            );
        } else {
            assert_eq!(err, PortError::Domain(DomainError::SpaceReadOnly));
            assert!(
                egress.space_metadata.contains(&space_id),
                "SpaceReadOnly project drift must emit space_metadata witness: {egress:?}"
            );
        }
    }

    // 37(b). `proposals.rs` `LinkMany` multi-collision aggregation:
    //   (1) Clean Personal session with two colliding items: `col_inst` (Personal + Instance
    //       `Skill`) and `col_sh` (Personal + Shared `UserDoc`). Both orderings `[col_inst, col_sh]`
    //       and `[col_sh, col_inst]` must detect the foreign non-Instance collision and route to
    //       proposal (emitting foreign `space_metadata` witness and external taint).
    //   (2) `[col_sh, col_sh_sk]` where `col_sh_sk` collides in Shared as `Skill` and `Skill`
    //       consent is stripped on the settlement recheck: `needs_proposal` must NOT leak
    //       `approvalRequired` or revoked foreign witnesses.
    let instance_space_id = case.scope.auth().instance_space().unwrap().clone();
    let inst_rec = fixture
        .canonical
        .read_space(&instance_space_id)
        .await
        .unwrap();
    let inst_ctx = SpaceContext::new(
        fixture.human.auth().clone(),
        inst_rec.scope.clone(),
        budget(),
    )
    .unwrap();
    let col_inst = scoped_note(13, 20);
    let col_sh = scoped_note(13, 21);
    let col_sh_sk = scoped_note(13, 22);
    for (note, slug) in [
        (&col_inst, "col-inst-pers"),
        (&col_sh, "col-sh-pers"),
        (&col_sh_sk, "col-sh-sk-pers"),
    ] {
        case.note(work, note.clone(), slug, DocClass::UserDoc).await;
    }
    let inst_ab_folder = FolderId::from_bytes([13, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let _ = fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: inst_rec.scope.clone(),
            active_epoch: inst_rec.active_epoch,
            folder_id: inst_ab_folder.clone(),
            parent: Some(inst_rec.root_folder_id.clone()),
            slug: ".abilities".into(),
            display_name: ".abilities".into(),
            is_project: false,
            project_slug: None,
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await;
    let inst_ab_parent = fixture
        .canonical
        .resolve_folder_path(inst_ctx.clone(), None, ".abilities".into())
        .await
        .unwrap()
        .map(|f| f.reference.folder_id)
        .unwrap_or(inst_ab_folder);
    let mut inst_sk_cmd = mutation(
        &inst_ctx,
        CreateNote {
            note: col_inst.clone(),
            parent: Some(inst_ab_parent),
            slug: "col-inst-skill".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: "---\nkind: skill\nname: col-inst-skill\n---\nInstance skill.\n".into(),
        },
    );
    inst_sk_cmd.identity.key = scoped_key(13, 20);
    fixture
        .canonical
        .create_note(inst_ctx.clone(), inst_sk_cmd)
        .await
        .unwrap();
    let mut sh_ud_cmd = mutation(
        shared,
        CreateNote {
            note: col_sh.clone(),
            parent: Some(shared_cp_work.folder_id.clone()),
            slug: "col-sh-ud".into(),
            class: DocClass::UserDoc,
            folder_page: false,
            carrier: "# Shared Colliding UserDoc\n".into(),
        },
    );
    sh_ud_cmd.identity.key = scoped_key(13, 21);
    fixture
        .canonical
        .create_note(shared.clone(), sh_ud_cmd)
        .await
        .unwrap();
    let sh_ab_parent = fixture
        .canonical
        .resolve_folder_path(shared.clone(), None, "cp-work/.abilities".into())
        .await
        .unwrap()
        .expect("shared cp-work/.abilities created earlier")
        .reference
        .folder_id;
    let mut sh_sk_cmd = mutation(
        shared,
        CreateNote {
            note: col_sh_sk.clone(),
            parent: Some(sh_ab_parent),
            slug: "col-sh-skill".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: "---\nkind: skill\nname: col-sh-skill\n---\nShared skill.\n".into(),
        },
    );
    sh_sk_cmd.identity.key = scoped_key(13, 22);
    fixture
        .canonical
        .create_note(shared.clone(), sh_sk_cmd)
        .await
        .unwrap();
    let solo_inst_auth = case.run(PROPOSAL);
    assert!(!solo_inst_auth.taint().is_tainted());
    let (solo_inst_err, solo_inst_egress) = *foreign_prov
        .registry
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(solo_inst_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, 122),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [
                    {"from": col_inst, "relation": "references", "toTitle": "Solo Inst"}
                ]
            }),
        )
        .await
        .err()
        .expect("solo Personal+Instance collision must fail ScopeMismatch");
    assert_eq!(
        solo_inst_err,
        PortError::Domain(DomainError::validation(ValidationReason::ScopeMismatch))
    );
    assert!(
        solo_inst_egress.skill_spaces.contains(&instance_space_id),
        "solo Personal+Instance collision must witness Instance skill_spaces (proving col_inst really collides): {solo_inst_egress:?}"
    );
    assert!(
        !solo_inst_auth.taint().has_external_read(),
        "solo Personal+Instance collision must not mark external read taint"
    );

    // Bare `NoteId` miss under `InAppProvider` with `Instance` `Skill` consent must still
    // witness `skill_spaces(Instance)` because the Instance Space was actually scanned.
    let missing_skill_id = NoteId::from_bytes([0xE9; 16]);
    let (bare_miss_err, bare_miss_egress) = *foreign_prov
        .registry
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(PROPOSAL), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, 129),
            },
            binding.clone(),
            "get_ability",
            json!({"ref": missing_skill_id}),
        )
        .await
        .err()
        .expect("missing bare NoteId ability lookup must return ResourceNotFound");
    assert_eq!(
        bare_miss_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        bare_miss_egress.skill_spaces.contains(&instance_space_id),
        "bare NoteId miss after scanning Instance Space must witness skill_spaces(Instance): {bare_miss_egress:?}"
    );

    // `use_skill` with a bound episode carrying a foreign `project_hint` in `shared`
    // under a provider with `UserDoc` consent on `shared` (but no `Skill` consent)
    // must reject fail-closed via `ControlPort::episode_project_hint` without ever
    // calling `get_episode`, emitting egress, or committing external-read taint.
    let foreign_ep_res = call(
        fixture,
        &AccountContext::new(case.scope.auth().clone(), budget()),
        239,
        "start_session",
        json!({"project": shared_work_handle}),
    )
    .await
    .unwrap();
    let foreign_ep_id = foreign_ep_res.structured_content["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let fh_ep_parsed = notarium_core::ids::EpisodeId::parse(&foreign_ep_id).unwrap();
    // Positive control: with `[UserDoc, Skill, AgentMemory]` consent on `shared`,
    // `use_skill("col-sh-skill")` resolves the bound foreign episode via
    // `episode_project_hint` (never `get_episode`) and succeeds.
    let fh_ok_auth = case.run(PROPOSAL).with_chat_episode(fh_ep_parsed.clone());
    assert!(!fh_ok_auth.taint().has_external_read());
    let fh_ok_del =
        DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
    let fh_ok_hint_calls = fh_ok_del.episode_project_hint_calls.clone();
    let fh_ok_get_ep_calls = fh_ok_del.get_episode_calls.clone();
    let fh_ok_reg = make_settlement_reg(
        fixture,
        Arc::new(fh_ok_del),
        default_settlement_catalog(fixture),
    );
    let fh_ok_res = fh_ok_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(fh_ok_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, 130),
            },
            binding.clone(),
            "use_skill",
            json!({"skill": "col-sh-skill", "session": foreign_ep_id}),
        )
        .await
        .expect(
            "positive control use_skill(col-sh-skill) with consented foreign episode must succeed",
        );
    assert_eq!(fh_ok_res.structured_content["name"], "col-sh-skill");
    assert!(
        fh_ok_hint_calls.load(Ordering::SeqCst) >= 1,
        "positive control InAppProvider use_skill must resolve bound episode via episode_project_hint"
    );
    assert_eq!(
        fh_ok_get_ep_calls.load(Ordering::SeqCst),
        0,
        "positive control InAppProvider use_skill must never call get_episode"
    );
    assert!(
        fh_ok_res
            .egress
            .skill_spaces
            .contains(&shared.scope().space_id),
        "positive control must witness shared skill_spaces: {:?}",
        fh_ok_res.egress
    );
    assert!(
        fh_ok_auth.taint().has_external_read(),
        "positive control must mark external-read taint"
    );

    // Narrow ONLY `shared` in-place to real `UserDoc`-only disclosure (no `Skill`, no `AgentMemory`)
    // and verify the exact same `use_skill("col-sh-skill")` fails closed via
    // `episode_project_hint` with zero `get_episode` calls, zero egress, and zero taint.
    let set_shared_classes = |base_tag: u8, classes: BTreeSet<DocClass>| async move {
        let existing = foreign_prov
            .provider
            .list_attachments(
                fixture.human.clone(),
                foreign_prov.resource.id.clone(),
                ControlPageRequest::new(50, None).unwrap(),
            )
            .await
            .unwrap()
            .items;
        let targets = [
            ProviderAttachmentTarget::Space(shared.scope().space_id.clone()),
            ProviderAttachmentTarget::Personal {
                owner: fixture.human.auth().principal().clone(),
                space: shared.scope().space_id.clone(),
            },
        ];
        for (idx, target) in targets.into_iter().enumerate() {
            let att = existing
                .iter()
                .find(|att| att.target == target && att.state == ProviderAttachmentState::Approved)
                .expect("approved shared attachment")
                .clone();
            let req_tag = base_tag + (idx as u8) * 2;
            let consent = ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                classes: classes.clone(),
            });
            let mut req_id = identity(fixture, &fixture.human, 0).await;
            req_id.key = scoped_key(13, req_tag);
            let updated = foreign_prov
                .provider
                .request_attachment(
                    fixture.human.clone(),
                    AccountMutation {
                        identity: req_id,
                        input: RequestProviderAttachment {
                            id: att.id,
                            expected: Some(att.revision),
                            resource: foreign_prov.resource.id.clone(),
                            resource_consent_epoch: foreign_prov.resource.consent_epoch,
                            credential_consent_epoch: None,
                            target,
                            consent: consent.clone(),
                            expires_at_ms: None,
                        },
                    },
                )
                .await
                .unwrap()
                .value;
            if updated.state != ProviderAttachmentState::Approved {
                let mut app_id = identity(fixture, &fixture.human, 0).await;
                app_id.key = scoped_key(13, req_tag + 1);
                foreign_prov
                    .provider
                    .approve_attachment(
                        fixture.human.clone(),
                        AccountMutation {
                            identity: app_id,
                            input: ApproveProviderAttachment {
                                id: updated.id,
                                expected: updated.revision,
                                resource_consent_epoch: updated.resource_consent_epoch,
                                credential_consent_epoch: updated.credential_consent_epoch,
                                consent,
                            },
                        },
                    )
                    .await
                    .unwrap();
            }
        }
    };
    set_shared_classes(140, BTreeSet::from([DocClass::UserDoc])).await;
    let fh_auth = case.run(PROPOSAL).with_chat_episode(fh_ep_parsed);
    assert!(!fh_auth.taint().has_external_read());
    let fh_del = DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
    let fh_hint_calls = fh_del.episode_project_hint_calls.clone();
    let fh_get_ep_calls = fh_del.get_episode_calls.clone();
    let fh_shared_calls = Arc::new(AtomicUsize::new(0));
    let fh_shared_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fh_reg = make_settlement_reg(
        fixture,
        Arc::new(fh_del),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::SpaceBudgetOnCall {
                space: shared.scope().space_id.clone(),
                target_call: 0,
                calls: fh_shared_calls.clone(),
                fired: fh_shared_fired.clone(),
            },
        ),
    );
    let (fh_err, fh_egress) = *fh_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(fh_auth.clone(), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, 131),
            },
            binding.clone(),
            "use_skill",
            json!({"skill": "col-sh-skill", "session": foreign_ep_id}),
        )
        .await
        .err()
        .expect("use_skill with UserDoc-only foreign episode project_hint must fail closed");
    set_shared_classes(
        144,
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory]),
    )
    .await;
    assert_eq!(fh_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        fh_hint_calls.load(Ordering::SeqCst) >= 1,
        "InAppProvider use_skill must resolve bound episode via episode_project_hint"
    );
    assert_eq!(
        fh_get_ep_calls.load(Ordering::SeqCst),
        0,
        "InAppProvider use_skill must never call get_episode"
    );
    assert_eq!(
        fh_shared_calls.load(Ordering::SeqCst),
        0,
        "UserDoc-only foreign episode project_hint must fail before catalog.space(shared)"
    );
    assert!(!fh_shared_fired.load(Ordering::SeqCst));
    assert!(
        fh_egress.is_empty(),
        "unconsented foreign episode project_hint must emit zero egress: {fh_egress:?}"
    );
    assert!(
        !fh_auth.taint().has_external_read(),
        "unconsented foreign episode project_hint must not commit external-read taint"
    );
    for (perm_idx, pair) in [(23u8, [&col_inst, &col_sh]), (24u8, [&col_sh, &col_inst])] {
        let perm_auth = case.run(PROPOSAL);
        assert!(!perm_auth.taint().is_tainted());
        let (perm_err, perm_egress) = *foreign_prov
            .registry
            .call_personal_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(perm_auth.clone(), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(13, perm_idx),
                },
                binding.clone(),
                "link_many",
                json!({
                    "links": [
                        {"from": pair[0], "relation": "references", "toTitle": "Perm A"},
                        {"from": pair[1], "relation": "references", "toTitle": "Perm B"},
                    ]
                }),
            )
            .await
            .err()
            .expect("both LinkMany collision permutations must route to proposal and fail ResourceNotFound");
        assert_eq!(perm_err, PortError::Domain(DomainError::ResourceNotFound));
        assert!(
            perm_egress
                .space_metadata
                .contains(&shared.scope().space_id),
            "permutation {perm_idx} must witness foreign shared space_metadata: {perm_egress:?}"
        );
        assert!(
            perm_auth.taint().has_external_read(),
            "permutation {perm_idx} must commit external read taint via proposal path"
        );
    }
    let clean_valid_sh = scoped_note(13, 25);
    let mut sh_val_cmd = mutation(
        shared,
        CreateNote {
            note: clean_valid_sh.clone(),
            parent: Some(shared_cp_work.folder_id.clone()),
            slug: "col-sh-valid".into(),
            class: DocClass::UserDoc,
            folder_page: false,
            carrier: "# Valid Shared Note\n".into(),
        },
    );
    sh_val_cmd.identity.key = scoped_key(13, 25);
    fixture
        .canonical
        .create_note(shared.clone(), sh_val_cmd)
        .await
        .unwrap();
    let strip_skill_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut rev_sk_ctrl =
        DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
    rev_sk_ctrl.strip_skill_on = Some(strip_skill_flag.clone());
    let rev_seen_locates = Arc::new(std::sync::Mutex::new(Vec::new()));
    let rev_sk_reg = make_settlement_reg(
        fixture,
        Arc::new(rev_sk_ctrl),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::TrackLocateNotes(rev_seen_locates.clone()),
        ),
    );
    // Test BOTH `[col_sh, col_sh_sk, clean_valid_sh]` AND `[col_sh, clean_valid_sh, col_sh_sk]`
    // (where a writable foreign `Single` appears BEFORE the 2nd `Skill` collision, proving
    // `needs_proposal` does not early-return before scanning all unique `from` items).
    for (key_byte, links_payload) in [
        (
            26u8,
            json!([
                {"from": col_sh, "relation": "references", "toTitle": "First Collision"},
                {"from": col_sh_sk, "relation": "references", "toTitle": "Second Skill Collision"},
                {"from": clean_valid_sh, "relation": "references", "toTitle": "Valid Proposal Target"},
            ]),
        ),
        (
            126u8,
            json!([
                {"from": col_sh, "relation": "references", "toTitle": "First Collision"},
                {"from": clean_valid_sh, "relation": "references", "toTitle": "Valid Proposal Target"},
                {"from": col_sh_sk, "relation": "references", "toTitle": "Second Skill Collision"},
            ]),
        ),
    ] {
        strip_skill_flag.store(false, Ordering::SeqCst);
        rev_seen_locates.lock().unwrap().clear();
        let (rev_meta_arr, rev_meta_rel) = reads.pause_note_metadata_for(clean_valid_sh.clone());
        let mut rev_sk_pending = Box::pin(rev_sk_reg.call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(PROPOSAL), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, key_byte),
            },
            binding.clone(),
            "link_many",
            json!({ "links": links_payload }),
        ));
        tokio::select! {
            res = &mut rev_sk_pending => panic!("key={key_byte}: link_many finished before pause_note_metadata_for(clean_valid_sh): {:?}", res.err()),
            arrived = rev_meta_arr => { arrived.unwrap(); }
        }
        {
            let seen = rev_seen_locates.lock().unwrap();
            assert!(
                seen.contains(&col_sh) && seen.contains(&col_sh_sk),
                "key={key_byte}: BOTH collisions must have been located before Skill is stripped: {seen:?}"
            );
        }
        strip_skill_flag.store(true, Ordering::SeqCst);
        rev_meta_rel.send(()).unwrap();
        let (rev_sk_err, rev_sk_egress) = *rev_sk_pending
            .await
            .err()
            .expect("LinkMany proposal with Skill revoked after merging 2nd collision must NOT return approvalRequired");
        assert_eq!(rev_sk_err, PortError::Domain(DomainError::ResourceNotFound));
        assert!(
            !rev_sk_egress
                .skill_spaces
                .contains(&shared.scope().space_id),
            "key={key_byte}: collapsed LinkMany proposal must not leak shared skill_spaces: {rev_sk_egress:?}"
        );
    }

    // 37(c). `mcp/mod.rs::settle_proposal_fatal_error` + `links/proposal.rs` `item_known_notes`:
    //   (1) `create_notes` proposal where item 0 fails with a `Skill` link witness in
    //       `rejected.delta` (linking to an active `Skill` note + second missing link) and
    //       `Skill` class is stripped before fatal `FolderDisclosureBudget` at the end of
    //       `prepare`: `settle_proposal_fatal_error` must check `self.foreign_error_spaces(&rejected.delta)`
    //       and drop the revoked `Skill` witness (collapsing to `ResourceNotFound`).
    //   (2) `link_many` proposal where a single item fails with fatal `BudgetExceeded` on
    //       `get_note_metadata` AFTER resolving a `UserDoc` target note: stripping `UserDoc`
    //       must collapse via `item_known_notes` (`RejectedKnownScope::NoteFacts`).
    let spf_skill_created = call(
        fixture,
        &fixture.human,
        130,
        "create_ability",
        json!({
            "kind": "skill",
            "scope": {"kind": "project", "project": shared_work_handle},
            "name": "spf-fatal-skill",
            "instructions": "Skill witnessed in rejected create_notes delta."
        }),
    )
    .await
    .unwrap();
    let spf_skill_id = NoteId::parse(
        spf_skill_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let spf_ctrl = make_settlement_ctrl(
        foreign_prov,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        Some((4, DocClass::Skill)),
    );
    let spf_reg = make_settlement_reg(
        fixture,
        spf_ctrl,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::FolderDisclosureBudget(shared_cp_work.clone()),
        ),
    );
    let (spf_err, spf_egress) = *spf_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(PROPOSAL), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, 30),
            },
            binding.clone(),
            "create_notes",
            json!({
                "project": shared_work_handle,
                "notes": [
                    {
                        "title": "Rejected With Skill Witness",
                        "body": "Body",
                        "links": [
                            {"relation": "references", "to": spf_skill_id},
                            {"relation": "references", "to": scoped_note(13, 254)}
                        ]
                    },
                    {"title": "Ready Triggering FolderDisclosureBudget", "body": "Body"}
                ]
            }),
        )
        .await
        .err()
        .expect("create_notes proposal hitting FolderDisclosureBudget must fail");
    assert_eq!(spf_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        spf_egress.notes.is_empty() && !spf_egress.skill_spaces.contains(&shared.scope().space_id),
        "settle_proposal_fatal_error must drop revoked Skill witness from rejected delta: {spf_egress:?}"
    );

    // (2) Real colliding source `[col_sh, col_sh, clean_valid_sh]` in `link_many` proposal:
    //     Control run (no move) returns `approvalRequired` with items 0 and 1 rejected as
    //     `"validation_failed"` (`ScopeMismatch`) and `col_sh` witnessed in `egress.notes`;
    //     moving `col_sh`'s Shared copy from `shared_cp_work` -> `shared_cp_peer` mid-batch
    //     (while keeping wide consent to Shared Space so the Shared copy is NOT in `delta.notes`
    //     and only `RejectedProposalDelta.known_notes` tracks its project) collapses BOTH
    //     colliding items to `"resource_not_found"` and drops `col_sh` from `egress.notes`.
    let shared_cp_peer = FolderRef {
        space_id: shared.scope().space_id.clone(),
        folder_id: scoped_folder(13, 29),
    };
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: shared.scope().clone(),
            active_epoch: fixture
                .canonical
                .read_space(&shared.scope().space_id)
                .await
                .unwrap()
                .active_epoch,
            folder_id: shared_cp_peer.folder_id.clone(),
            parent: None,
            slug: "cp-peer-km".into(),
            display_name: "cp-peer-km".into(),
            is_project: true,
            project_slug: Some("cp-peer-km".into()),
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();

    // Also exercise `note_tools.rs::record_known_or_id_note_witness` on the `Some(meta)`
    // branch on the PRIMARY Space (`case.scope`, where narrowing to `work` (A) keeps
    // `confine_scope` passing!) with both a control `A -> A` case (proving `SpaceReadOnly`
    // survives `confine_scope`) and a drifting `A -> B -> A` case (proving ONLY
    // `witness_folder_project_change` inside `record_known_or_id_note_witness` collapses
    // `SpaceReadOnly` to `ResourceNotFound` and drops the note witness).
    for (drift, tag) in [(false, 33u8), (true, 34u8)] {
        let km_note = scoped_note(13, tag);
        case.note(
            work,
            km_note.clone(),
            &format!("km-primary-{tag}"),
            DocClass::UserDoc,
        )
        .await;
        let km_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let km_ctrl =
            make_settlement_ctrl(foreign_prov, work.clone(), km_active.clone(), None, None);
        let (km_note_tx, km_note_arr) = tokio::sync::oneshot::channel();
        let (km_note_rel, km_note_rx) = tokio::sync::oneshot::channel();
        let km_reg = make_settlement_reg(
            fixture,
            km_ctrl.clone(),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::PauseOnNthNoteRead {
                    note: km_note.clone(),
                    skip: Arc::new(AtomicUsize::new(1)),
                    entered: std::sync::Mutex::new(Some(km_note_tx)),
                    release: std::sync::Mutex::new(Some(km_note_rx)),
                },
            ),
        );
        let (km_arr, km_rel) = reads.pause_note_metadata_for(km_note.clone());
        let km_auth = case.run(PROPOSAL);
        km_auth.taint().mark_external_read();
        let mut km_pending = Box::pin(km_reg.call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(km_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, tag),
            },
            binding.clone(),
            "delete_note",
            json!({"ref": km_note}),
        ));
        tokio::select! {
            res = &mut km_pending => panic!("delete_note proposal finished before PauseOnNthNoteRead: {:?}", res.err()),
            arrived = km_note_arr => { arrived.unwrap(); }
        }
        if drift {
            let mut mv_to_peer = mutation(
                &case.scope,
                MoveNote {
                    note: km_note.clone(),
                    parent: Some(peer.folder_id.clone()),
                    slug: format!("km-primary-peer-{tag}"),
                },
            );
            mv_to_peer.identity.key = scoped_key(13, tag + 110);
            fixture
                .canonical
                .move_note(case.scope.clone(), mv_to_peer)
                .await
                .unwrap();
        }
        km_note_rel.send(()).unwrap();
        tokio::select! {
            res = &mut km_pending => panic!("delete_note proposal finished before pause_note_metadata_for: {:?}", res.err()),
            arrived = km_arr => { arrived.unwrap(); }
        }
        if drift {
            let mut mv_back = mutation(
                &case.scope,
                MoveNote {
                    note: km_note.clone(),
                    parent: Some(work.folder_id.clone()),
                    slug: format!("km-primary-back-{tag}"),
                },
            );
            mv_back.identity.key = scoped_key(13, tag + 120);
            fixture
                .canonical
                .move_note(case.scope.clone(), mv_back)
                .await
                .unwrap();
        }
        fixture
            .canonical
            .set_folder_write_lock(case.scope.clone(), work.folder_id.clone(), true)
            .await
            .unwrap();
        km_active.store(true, Ordering::SeqCst);
        km_ctrl.select_calls.store(0, Ordering::SeqCst);
        km_rel.send(()).unwrap();
        let (km_err, km_egress) = *km_pending
            .await
            .err()
            .expect("delete_note proposal on write-locked primary note must fail");
        let post_pause_selects = km_ctrl.select_calls.load(Ordering::SeqCst);
        fixture
            .canonical
            .set_folder_write_lock(case.scope.clone(), work.folder_id.clone(), false)
            .await
            .unwrap();
        if drift {
            assert_eq!(km_err, PortError::Domain(DomainError::ResourceNotFound));
            assert_eq!(
                post_pause_selects, 1,
                "witness_folder_project_change inside record_known_or_id_note_witness must reject BEFORE reconfine_note_readonly_witness runs (otherwise select_calls >= 2)"
            );
            assert!(
                km_egress.notes.is_empty(),
                "narrowed primary A->B->A drift must collapse via witness_folder_project_change and drop note witness: {km_egress:?}"
            );
        } else {
            assert_eq!(
                km_err,
                PortError::Domain(DomainError::SpaceReadOnly),
                "control primary A->A under narrowed work consent must still reach SpaceReadOnly (proving confine_scope did not mask the drift check)"
            );
            assert_eq!(
                post_pause_selects, 4,
                "control primary A->A must run confine_post_write_scope (1) + reconfine_note_readonly_witness (1) + verify_egress_batch_fresh (2) = 4 selects (removing reconfine_note_readonly_witness drops this to 3)"
            );
            assert!(
                km_egress
                    .notes
                    .iter()
                    .any(|w| w.reference.note_id == km_note),
                "control primary A->A must retain km_note witness: {km_egress:?}"
            );
        }
    }

    // Wide consent A->B->A drift on `shared` must emit both `space_metadata` and `space_projects`.
    {
        let tag = 37u8;
        let km_note = scoped_note(13, tag);
        let mut km_cmd = mutation(
            shared,
            CreateNote {
                note: km_note.clone(),
                parent: Some(shared_cp_work.folder_id.clone()),
                slug: format!("known-meta-drift-{tag}"),
                class: DocClass::UserDoc,
                folder_page: false,
                carrier: "# Known Meta Drift\n".into(),
            },
        );
        km_cmd.identity.key = scoped_key(13, tag + 100);
        fixture
            .canonical
            .create_note(shared.clone(), km_cmd)
            .await
            .unwrap();
        let km_ctrl = make_settlement_ctrl(
            foreign_prov,
            shared_cp_work.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            None,
            None,
        );
        let (km_note_tx, km_note_arr) = tokio::sync::oneshot::channel();
        let (km_note_rel, km_note_rx) = tokio::sync::oneshot::channel();
        let km_reg = make_settlement_reg(
            fixture,
            km_ctrl,
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::PauseOnNthNoteRead {
                    note: km_note.clone(),
                    skip: Arc::new(AtomicUsize::new(1)),
                    entered: std::sync::Mutex::new(Some(km_note_tx)),
                    release: std::sync::Mutex::new(Some(km_note_rx)),
                },
            ),
        );
        let (km_arr, km_rel) = reads.pause_note_metadata_for(km_note.clone());
        let km_auth = case.run(PROPOSAL);
        km_auth.taint().mark_external_read();
        let mut km_pending = Box::pin(km_reg.call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(km_auth, budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, tag),
            },
            binding.clone(),
            "delete_note",
            json!({"ref": km_note}),
        ));
        tokio::select! {
            res = &mut km_pending => panic!("delete_note proposal finished before PauseOnNthNoteRead: {:?}", res.err()),
            arrived = km_note_arr => { arrived.unwrap(); }
        }
        let mut mv_to_peer = mutation(
            shared,
            MoveNote {
                note: km_note.clone(),
                parent: Some(shared_cp_peer.folder_id.clone()),
                slug: format!("known-meta-peer-{tag}"),
            },
        );
        mv_to_peer.identity.key = scoped_key(13, tag + 110);
        fixture
            .canonical
            .move_note(shared.clone(), mv_to_peer)
            .await
            .unwrap();
        km_note_rel.send(()).unwrap();
        tokio::select! {
            res = &mut km_pending => panic!("delete_note proposal finished before pause_note_metadata_for: {:?}", res.err()),
            arrived = km_arr => { arrived.unwrap(); }
        }
        let mut mv_back = mutation(
            shared,
            MoveNote {
                note: km_note.clone(),
                parent: Some(shared_cp_work.folder_id.clone()),
                slug: format!("known-meta-back-{tag}"),
            },
        );
        mv_back.identity.key = scoped_key(13, tag + 120);
        fixture
            .canonical
            .move_note(shared.clone(), mv_back)
            .await
            .unwrap();
        fixture
            .canonical
            .set_folder_write_lock(shared.clone(), shared_cp_work.folder_id.clone(), true)
            .await
            .unwrap();
        km_rel.send(()).unwrap();
        let (km_err, km_egress) = *km_pending
            .await
            .err()
            .expect("delete_note proposal on moved write-locked note must fail");
        fixture
            .canonical
            .set_folder_write_lock(shared.clone(), shared_cp_work.folder_id.clone(), false)
            .await
            .unwrap();
        assert_eq!(km_err, PortError::Domain(DomainError::SpaceReadOnly));
        assert!(
            km_egress.space_metadata.contains(&shared.scope().space_id)
                && km_egress.space_projects.contains(&shared.scope().space_id),
            "wide Some(meta) drift must emit both space_metadata and space_projects: {km_egress:?}"
        );
    }

    let col_prop_reg = make_settlement_reg(
        fixture,
        Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
        default_settlement_catalog(fixture),
    );
    let col_prop_ctrl_res = col_prop_reg
        .call_personal_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(PROPOSAL), budget()),
                target: EgressTarget::InAppProvider {
                    provider: foreign_prov.resource.id.clone(),
                    model: foreign_prov.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(13, 31),
            },
            binding.clone(),
            "link_many",
            json!({
                "links": [
                    {"from": col_sh, "relation": "references", "toTitle": "Colliding Source 1"},
                    {"from": col_sh, "relation": "references", "toTitle": "Colliding Source 2"},
                    {"from": clean_valid_sh, "relation": "references", "toTitle": "Ready Shared"},
                ]
            }),
        )
        .await
        .expect("control mixed collision + ready link_many proposal must return approvalRequired");
    assert_eq!(
        col_prop_ctrl_res.structured_content["outcome"],
        "approvalRequired"
    );
    let ctrl_env = col_prop_ctrl_res.proposal().unwrap().envelope();
    assert_eq!(
        ctrl_env.matches("validation_failed").count(),
        2,
        "both duplicate colliding items must record validation_failed in control envelope: {ctrl_env}"
    );
    assert!(
        col_prop_ctrl_res
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == col_sh && w.reference.space_id == space_id),
        "control colliding item must retain col_sh Personal note witness"
    );
    assert!(
        !col_prop_ctrl_res
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == col_sh
                && w.reference.space_id == shared.scope().space_id),
        "Shared copy of col_sh must NOT be in egress.notes (only tracked via known_notes)"
    );

    let (lpf_arr, lpf_rel) = reads.pause_note_metadata_for(clean_valid_sh.clone());
    let mut lpf_pending = Box::pin(col_prop_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(case.run(PROPOSAL), budget()),
            target: EgressTarget::InAppProvider {
                provider: foreign_prov.resource.id.clone(),
                model: foreign_prov.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(13, 32),
        },
        binding.clone(),
        "link_many",
        json!({
            "links": [
                {"from": col_sh, "relation": "references", "toTitle": "Colliding Source 1"},
                {"from": col_sh, "relation": "references", "toTitle": "Colliding Source 2"},
                {"from": clean_valid_sh, "relation": "references", "toTitle": "Ready Shared"},
            ]
        }),
    ));
    tokio::select! {
        res = &mut lpf_pending => panic!("link_many finished before pause_note_metadata_for(clean_valid_sh): {:?}", res.err()),
        arrived = lpf_arr => { arrived.unwrap(); }
    }
    let mut mv_col_sh = mutation(
        shared,
        MoveNote {
            note: col_sh.clone(),
            parent: Some(shared_cp_peer.folder_id.clone()),
            slug: "col-sh-moved-shared-peer".into(),
        },
    );
    mv_col_sh.identity.key = scoped_key(13, 132);
    fixture
        .canonical
        .move_note(shared.clone(), mv_col_sh)
        .await
        .unwrap();
    lpf_rel.send(()).unwrap();
    let lpf_ok = lpf_pending
        .await
        .expect("mixed collision + ready link_many proposal with moved Shared collision must still return approvalRequired");
    assert_eq!(lpf_ok.structured_content["outcome"], "approvalRequired");
    let lpf_env = lpf_ok.proposal().unwrap().envelope();
    assert!(
        !lpf_env.contains("validation_failed")
            && lpf_env.matches("resource_not_found").count() == 2,
        "both duplicate colliding items must collapse from validation_failed to resource_not_found solely via Shared-copy RejectedProposalDelta.known_notes: {lpf_env}"
    );
    assert!(
        !lpf_ok
            .egress
            .notes
            .iter()
            .any(|w| w.reference.note_id == col_sh),
        "moved Shared colliding source must drop stale col_sh witness from egress.notes: {:?}",
        lpf_ok.egress
    );

    // (3) `links/proposal.rs` `Ready`-item incarnation drift: plan a 2-Space `link_many`
    //     proposal `[clean_valid_sh, ready_personal]`, pause while item 1 (`ready_personal`)
    //     reads its metadata (so item 0 `clean_valid_sh` is already `ProposalLink::Ready(plan)`
    //     with the original `plan.scope = shared.scope()`), then arm `SwapSpaceIncarnationAfterN`
    //     on the non-source `shared` Space so `check_personal_source` does not short-circuit and
    //     `settle_batch_proposal_egress` sees a fresh incarnation for `shared` while
    //     `ProposalLink::Ready(plan)` still carries the old `plan.scope`:
    //     must reject with `ResourceNotFound` instead of returning `approvalRequired`.
    let ready_personal = scoped_note(13, 135);
    case.note(
        work,
        ready_personal.clone(),
        "ready-personal-inc",
        DocClass::UserDoc,
    )
    .await;
    let ready_inc_skip = Arc::new(AtomicUsize::new(usize::MAX));
    let mut ready_inc_del =
        DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
    ready_inc_del.override_select_scope = Some(shared.scope().clone());
    let ready_inc_reg = make_settlement_reg(
        fixture,
        Arc::new(ready_inc_del),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::SwapSpaceIncarnationAfterN {
                space: shared.scope().space_id.clone(),
                skip: ready_inc_skip.clone(),
            },
        ),
    );
    let (ri_arr, ri_rel) = reads.pause_note_metadata_for(ready_personal.clone());
    // Pre-taint the caller so `needs_proposal` produces empty `trigger_histories`
    // and ONLY `ready_scopes_ok` rejects the stale `plan.scope` at settlement.
    let ri_auth = case.run(PROPOSAL);
    ri_auth.taint().mark_external_read();
    let mut ri_pending = Box::pin(ready_inc_reg.call_personal_tool_with_egress_for_test(
        McpInvocationContext {
            account: AccountContext::new(ri_auth, budget()),
            target: EgressTarget::InAppProvider {
                provider: foreign_prov.resource.id.clone(),
                model: foreign_prov.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(13, 135),
        },
        binding.clone(),
        "link_many",
        json!({
            "links": [
                {"from": clean_valid_sh, "relation": "references", "toTitle": "Ready Shared"},
                {"from": ready_personal, "relation": "references", "toTitle": "Ready Personal"},
            ]
        }),
    ));
    tokio::select! {
        res = &mut ri_pending => panic!("link_many finished before pause_note_metadata_for(ready_personal): {:?}", res.err()),
        arrived = ri_arr => { arrived.unwrap(); }
    }
    ready_inc_skip.store(0, Ordering::SeqCst);
    reads
        .override_metadata_batch_hits
        .store(0, Ordering::SeqCst);
    *reads.override_metadata_batch_scope.lock().unwrap() = Some((
        shared.scope().space_id.clone(),
        clean_valid_sh.clone(),
        shared.scope().clone(),
    ));
    ri_rel.send(()).unwrap();
    let ri_out = ri_pending.await;
    *reads.override_metadata_batch_scope.lock().unwrap() = None;
    let (ri_err, _) = *ri_out
        .err()
        .expect("Ready-item Space incarnation drift must reject proposal instead of returning stale plan.scope");
    assert_eq!(ri_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        reads.override_metadata_batch_hits.load(Ordering::SeqCst) > 0,
        "get_note_metadata_batch must succeed under the swapped incarnation so ONLY ready_scopes_ok rejects stale plan.scope"
    );

    clean_valid_sh
}

#[allow(clippy::too_many_lines)]
async fn multi_scope_links_and_memory_regressions(
    case: &Case<'_>,
    work: &FolderRef,
    peer: &FolderRef,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let space_id = case.scope.scope().space_id.clone();
    let work_handle = format!("{}/work", case.slug);

    // 37(d). `organize/links.rs` `hydrate_journaled` upfront `observed_targets` seeding for
    // BOTH single `link` AND `link_many`:
    // `source` is in `work`, `target` is in `peer`. Attempt 1 journals the plan and fails with
    // `NotCommitted`; attempt 2 replays through `hydrate_journaled`, narrows consent to `work`
    // (which STILL admits `source`), and injects `BudgetExceeded` inside `authorize_source`
    // (on `lt_src`, BEFORE `authorize_target` ever runs!). Only `hydrate_journaled`'s upfront
    // seeding of `journaled.target` into `observed_targets` collapses `BudgetExceeded` to
    // `ResourceNotFound`.
    let lt_src = scoped_note(13, 35);
    let lt_dst = scoped_note(13, 36);
    case.note(work, lt_src.clone(), "lt-src-work", DocClass::UserDoc)
        .await;
    case.note(peer, lt_dst.clone(), "lt-dst-peer", DocClass::UserDoc)
        .await;
    // (1) Single `link` replay through `hydrate_journaled`:
    reads.fail_next_link_not_committed();
    let lts_args = json!({"from": lt_src, "relation": "references", "to": lt_dst});
    let (lts_err_1, _) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, 35, &case.local),
            "link",
            lts_args.clone(),
        )
        .await
        .err()
        .expect("single link attempt 1 must fail NotCommitted after journaling link-route");
    assert!(matches!(lts_err_1, PortError::DeadlineExceeded(_)));
    let lts_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let lts_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let lts_reg = make_settlement_reg(
        fixture,
        lts_ctrl,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::NoteBudgetAfterN {
                note: lt_src.clone(),
                skip: Arc::new(AtomicUsize::new(0)),
                fired: lts_fired.clone(),
            },
        ),
    );
    let (lts_err, lts_egress) = *lts_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, 35, &case.local),
            "link",
            lts_args,
        )
        .await
        .err()
        .expect("replayed single link failing authorize_source after narrowing to work must fail");
    assert!(
        lts_fired.load(Ordering::SeqCst),
        "single link replay must fail in authorize_source BEFORE authorize_target runs"
    );
    assert_eq!(lts_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(lts_egress.is_empty());

    // (2) Batch `link_many` replay through `hydrate_journaled`:
    reads.fail_nth_link_many_not_committed(1);
    let ltm_args = json!({
        "links": [{"from": lt_src, "relation": "references", "to": lt_dst}]
    });
    let (ltm_err_1, _) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, 36, &case.local),
            "link_many",
            ltm_args.clone(),
        )
        .await
        .err()
        .expect("attempt 1 must fail NotCommitted after journaling link-route-0");
    assert!(matches!(ltm_err_1, PortError::DeadlineExceeded(_)));
    let ltm_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ltm_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let ltm_reg = make_settlement_reg(
        fixture,
        ltm_ctrl,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::NoteBudgetAfterN {
                note: lt_src.clone(),
                skip: Arc::new(AtomicUsize::new(0)),
                fired: ltm_fired.clone(),
            },
        ),
    );
    let ltm_res_2 = ltm_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, 36, &case.local),
            "link_many",
            ltm_args,
        )
        .await
        .expect("replayed link_many item failing BudgetExceeded maps to per-item batch result");
    assert!(
        ltm_fired.load(Ordering::SeqCst),
        "link_many replay must fail in authorize_source BEFORE authorize_target runs"
    );
    assert_eq!(
        ltm_res_2.structured_content["results"][0],
        json!({"index": 0, "ok": false, "error": "resource_not_found"}),
        "hydrate_journaled must seed observed_targets before authorize_source and collapse under project_only=work"
    );
    assert!(
        ltm_res_2.egress.is_empty(),
        "collapsed replayed link_many must emit empty egress: {:?}",
        ltm_res_2.egress
    );

    // 37(e). `get_note.rs` `record_observed_query_scope` for BOTH `query_graph` AND `query_view`:
    //   (1) Space-wide `query_graph` `InvalidState` narrowed to SAME project `work`:
    //       ONLY `RejectedKnownScope::Classes` with `SpaceWide` collapses `InvalidState` to
    //       `ResourceNotFound` with empty egress.
    //   (2) `query_view` `InvalidState` on a note with a ready `nota` view block when an extra
    //       readable class (`Skill`) is stripped while `UserDoc` + `work` stay readable:
    //       ONLY `describe_view`'s `record_observed_query_scope` collapses `InvalidState` to
    //       `ResourceNotFound` with empty egress.
    let gn_note = scoped_note(13, 40);
    case.note(
        work,
        gn_note.clone(),
        "gn-graph-same-proj",
        DocClass::UserDoc,
    )
    .await;
    let gn_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let gn_reg = make_settlement_reg(fixture, gn_ctrl, default_settlement_catalog(fixture));
    *reads.fail_next_query_graph.lock().unwrap() =
        Some(DomainError::validation(ValidationReason::InvalidState));
    let (gn_err, gn_egress) = *gn_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, 40, &case.local),
            "get_note",
            json!({"ref": gn_note}),
        )
        .await
        .err()
        .expect("get_note Space-wide query_graph InvalidState after narrowing to same project work must fail");
    assert!(reads.fail_next_query_graph.lock().unwrap().is_none());
    assert_eq!(gn_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        gn_egress.is_empty(),
        "narrowed get_note Space-wide query_graph failure must emit empty egress: {gn_egress:?}"
    );

    let gn_view_key = ViewKey::from_bytes([13; 16]);
    let gn_view_note = scoped_note(13, 41);
    let mut gn_view_cmd = mutation(
        &case.scope,
        CreateNote {
            note: gn_view_note.clone(),
            parent: Some(work.folder_id.clone()),
            slug: "gn-view-scope".into(),
            class: DocClass::UserDoc,
            folder_page: false,
            carrier: format!(
                "# View Note\n\n```nota\nid: {gn_view_key}\ntype: table\nsource: {{scope: space}}\n```\n"
            ),
        },
    );
    gn_view_cmd.identity.key = scoped_key(13, 41);
    fixture
        .canonical
        .create_note(case.scope.clone(), gn_view_cmd)
        .await
        .unwrap();
    let gnv_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        None,
        Some((2, DocClass::Skill)),
    );
    let gnv_reg = make_settlement_reg(fixture, gnv_ctrl, default_settlement_catalog(fixture));
    *reads.fail_next_query_view.lock().unwrap() =
        Some(DomainError::validation(ValidationReason::InvalidState));
    let (gnv_err, gnv_egress) = *gnv_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, 41, &case.local),
            "get_note",
            json!({"ref": gn_view_note}),
        )
        .await
        .err()
        .expect("get_note query_view InvalidState after stripping Skill must fail");
    assert!(reads.fail_next_query_view.lock().unwrap().is_none());
    assert_eq!(gnv_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        gnv_egress.is_empty(),
        "get_note query_view InvalidState after stripping extra class must collapse via describe_view observed_query_scopes: {gnv_egress:?}"
    );

    // 37(f). `memory.rs` non-static `SpaceReadOnly` (archived Space) on BOTH fresh (`memory.rs:529`)
    // AND replay (`memory.rs:569`): `ArchiveSpaceOnCall(target_call = 1)` returns
    // `SpaceLifecycle::Archived` ONLY for `witness_memory_readonly`'s `catalog.space` call (call 1)
    // so `witness_memory_readonly` emits an EMPTY egress delta and completes cleanly (`select_calls == 3`);
    // `verify_egress_batch_fresh` then sees `Active` on call 2 and `ProjectOnlySelectControl` narrows
    // to `peer` on select #3 (`flip_after_selects = Some(3)`), so ONLY `settle_pre_commit_error_delta`
    // (`static_space_readonly == false`) verifies `RequiredProjectScope::Project(work)` and collapses
    // `SpaceReadOnly` to `ResourceNotFound`.
    //   (1) Fresh path (`memory.rs:529`):
    let mem_ctrl = make_settlement_ctrl(
        &case.local,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(3),
        None,
    );
    let mut mem_del = DelegatingControl::new(mem_ctrl.clone());
    mem_del.fail_memory_inspect_readonly = true;
    let mem_space_calls = Arc::new(AtomicUsize::new(0));
    let mem_reg = make_settlement_reg(
        fixture,
        Arc::new(mem_del),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::ArchiveSpaceOnCall {
                space: space_id.clone(),
                target_call: 1,
                calls: mem_space_calls.clone(),
            },
        ),
    );
    let (mem_err, mem_egress) = *mem_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, 45, &case.local),
            "remember_about_project",
            json!({"project": work_handle, "category": "facts", "observation": "Archived fresh test."}),
        )
        .await
        .err()
        .expect("archived inspect_memory_target SpaceReadOnly after narrowing to peer must fail");
    assert_eq!(mem_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        mem_egress.is_empty(),
        "narrowed archived memory SpaceReadOnly must emit empty egress: {mem_egress:?}"
    );
    assert_eq!(
        mem_space_calls.load(Ordering::SeqCst),
        3,
        "fresh archived memory path must hit catalog.space in resolve_project (Active), witness_memory_readonly (Archived), and verify_egress_batch_fresh (Active)"
    );
    assert!(
        mem_ctrl.select_calls.load(Ordering::SeqCst) >= 4,
        "fresh archived memory path must complete witness_memory_readonly before settle_pre_commit_error_delta narrows, got {} selects",
        mem_ctrl.select_calls.load(Ordering::SeqCst)
    );
    //   (2) Replay path (`memory.rs:569`): attempt 1 journals `memory-route` and fails
    //       with `RateLimited` (preserving the tentative journal); attempt 2 replays
    //       `inspect_direct` under archived Space and narrows to `peer` only on
    //       `settle_pre_commit_error_delta`.
    let mem_rep_args = json!({
        "project": work_handle,
        "category": "facts-replay",
        "observation": "Archived replay test."
    });
    let (mem_rep_p_arr, mem_rep_p_rel) = reads.pause_memory_append();
    let mut mem_rep_p1 = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 13, 46, &case.local),
        "remember_about_project",
        mem_rep_args.clone(),
    ));
    tokio::select! {
        res = &mut mem_rep_p1 => panic!("remember_about_project finished before pause_memory_append: {:?}", res.err()),
        arrived = mem_rep_p_arr => { arrived.unwrap(); }
    }
    *reads.fail_next_memory_domain.lock().unwrap() = Some(DomainError::RateLimited {
        retry_after_ms: 1_000,
        budget: notarium_core::error::BudgetKind::Requests,
    });
    mem_rep_p_rel.send(()).unwrap();
    let (mem_rep_e1, _) = *mem_rep_p1
        .await
        .err()
        .expect("attempt 1 must fail after journaling memory-route");
    assert!(
        matches!(
            mem_rep_e1,
            PortError::Domain(DomainError::RateLimited { .. })
        ),
        "attempt 1 must preserve tentative memory-route journal plan via RateLimited: {mem_rep_e1:?}"
    );
    let mem_rep_ctrl = make_settlement_ctrl(
        &case.local,
        peer.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(3),
        None,
    );
    let mut mem_rep_del = DelegatingControl::new(mem_rep_ctrl.clone());
    mem_rep_del.fail_memory_inspect_readonly = true;
    let mem_rep_space_calls = Arc::new(AtomicUsize::new(0));
    let mem_rep_reg = make_settlement_reg(
        fixture,
        Arc::new(mem_rep_del),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::ArchiveSpaceOnCall {
                space: space_id.clone(),
                target_call: 0,
                calls: mem_rep_space_calls.clone(),
            },
        ),
    );
    let (mem_rep_err, mem_rep_egress) = *mem_rep_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 13, 46, &case.local),
            "remember_about_project",
            mem_rep_args,
        )
        .await
        .err()
        .expect("replayed archived memory SpaceReadOnly after narrowing to peer must fail");
    assert_eq!(
        mem_rep_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(
        mem_rep_egress.is_empty(),
        "narrowed replayed archived memory SpaceReadOnly must emit empty egress: {mem_rep_egress:?}"
    );
    assert_eq!(
        mem_rep_space_calls.load(Ordering::SeqCst),
        2,
        "replayed archived memory path must hit catalog.space once in witness_memory_readonly (Archived) and once in verify_egress_batch_fresh (Active)"
    );
    assert!(
        mem_rep_ctrl.select_calls.load(Ordering::SeqCst) >= 4,
        "replayed archived memory path must complete witness_memory_readonly before settle_pre_commit_error_delta narrows, got {} selects",
        mem_rep_ctrl.select_calls.load(Ordering::SeqCst)
    );

    // 37(g). `ability_tools.rs` `witness_ambiguous_abilities` records `observed_notes`:
    // Create two colliding active project skills in a dedicated project `amb_proj/.abilities`.
    // Move `amb_proj/.abilities` to `peer` AFTER `witness_ambiguous_abilities` witnesses them
    // (without changing either note's revision) and BEFORE `finish_error` verifies live note
    // metadata: `InvalidState` must collapse to `ResourceNotFound`.
    let amb_proj_id = scoped_folder(13, 50);
    let amb_ab_id = scoped_folder(13, 51);
    let amb_peer_id = scoped_folder(13, 56);
    let personal_rec = fixture.canonical.read_space(&space_id).await.unwrap();
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal_rec.scope.clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: amb_proj_id.clone(),
            parent: Some(personal_rec.root_folder_id.clone()),
            slug: "amb-proj".into(),
            display_name: "Amb Proj".into(),
            is_project: true,
            project_slug: Some("amb-proj".into()),
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal_rec.scope.clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: amb_peer_id.clone(),
            parent: Some(personal_rec.root_folder_id.clone()),
            slug: "amb-peer".into(),
            display_name: "Amb Peer".into(),
            is_project: true,
            project_slug: Some("amb-peer".into()),
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: personal_rec.scope.clone(),
            active_epoch: personal_rec.active_epoch,
            folder_id: amb_ab_id.clone(),
            parent: Some(amb_proj_id.clone()),
            slug: ".abilities".into(),
            display_name: ".abilities".into(),
            is_project: false,
            project_slug: None,
            actor: fixture.human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    for (idx, slug) in [(52u8, "amb-a"), (53u8, "amb-b")] {
        let mut cmd = mutation(
            &case.scope,
            CreateNote {
                note: scoped_note(13, idx),
                parent: Some(amb_ab_id.clone()),
                slug: slug.into(),
                class: DocClass::Skill,
                folder_page: false,
                carrier: "---\nkind: skill\nname: dup-amb-skill\n---\nAmbiguous body.\n".into(),
            },
        );
        cmd.identity.key = scoped_key(13, idx);
        fixture
            .canonical
            .create_note(case.scope.clone(), cmd)
            .await
            .unwrap();
    }
    let amb_ab_snap = fixture
        .canonical
        .resolve_folder_path(case.scope.clone(), Some(amb_ab_id.clone()), String::new())
        .await
        .unwrap()
        .unwrap();
    let (amb_arr, amb_rel) = reads.pause_note_metadata_batch();
    let amb_handle = format!("{}/amb-proj", case.slug);
    let mut amb_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 13, 54, &case.local),
        "get_ability",
        json!({"ref": "dup-amb-skill", "project": amb_handle}),
    ));
    tokio::select! {
        res = &mut amb_pending => panic!("get_ability finished before pause_note_metadata_batch (witness_ambiguous_abilities did not record observed_notes!): {:?}", res.err()),
        arrived = amb_arr => { arrived.unwrap(); }
    }
    let mut mv_amb = mutation(
        &case.scope,
        notarium_core::ports::MoveFolder {
            folder: amb_ab_id.clone(),
            new_parent: Some(amb_peer_id),
        },
    );
    mv_amb.preconditions.revision = Some(amb_ab_snap.revision);
    mv_amb.identity.key = scoped_key(13, 55);
    fixture
        .canonical
        .move_folder(case.scope.clone(), mv_amb)
        .await
        .unwrap();
    amb_rel.send(()).unwrap();
    let (amb_err, amb_egress) = *amb_pending
        .await
        .err()
        .expect("ambiguous ability whose container moved to peer must fail closed");
    assert_eq!(amb_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        amb_egress.notes.is_empty()
            && amb_egress.folders.is_empty()
            && !amb_egress.skill_spaces.contains(&space_id),
        "ambiguous ability project drift must drop primary witnesses: {amb_egress:?}"
    );
}

#[allow(clippy::too_many_lines)]
async fn multi_scope_replay_and_abort_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    shared_cp_work: &FolderRef,
    foreign_prov: &LoopbackProvider,
    work: &FolderRef,
    peer: &FolderRef,
    clean_valid_sh: &NoteId,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let space_id = case.scope.scope().space_id.clone();
    let work_handle = format!("{}/work", case.slug);
    let shared_space = fixture
        .canonical
        .read_space(&shared.scope().space_id)
        .await
        .unwrap();
    let shared_work_handle = format!("{}/cp-work", shared_space.slug);
    let _ = shared_cp_work;

    // 37(h). `session/address.rs::resolve_project_in` primary-Space `CursorStale`:
    // Control run (wide consent preserved) returns `CursorStale` + `space_projects` witness;
    // narrowing mid-call to `peer` collapses `CursorStale` to `ResourceNotFound` + empty egress.
    for (narrow, id_byte) in [(false, 60u8), (true, 61u8)] {
        let cs_flip = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cs_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cs_ctrl = make_settlement_ctrl(
            &case.local,
            peer.clone(),
            if narrow {
                cs_flip.clone()
            } else {
                Arc::new(std::sync::atomic::AtomicBool::new(false))
            },
            None,
            None,
        );
        let cs_reg = make_settlement_reg(
            fixture,
            cs_ctrl,
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::ProjectBySlugCursorStale {
                    space: space_id.clone(),
                    flip: cs_flip,
                    fired: cs_fired.clone(),
                },
            ),
        );
        let (cs_err, cs_egress) = *cs_reg
            .call_tool_with_egress_for_test(
                make_settlement_ctx(case, 13, id_byte, &case.local),
                "list_abilities",
                json!({"project": work_handle}),
            )
            .await
            .err()
            .expect("resolve_project_in ProjectBySlugCursorStale must fail");
        assert!(
            cs_fired.load(Ordering::SeqCst),
            "ProjectBySlugCursorStale fault must have fired"
        );
        if narrow {
            assert_eq!(cs_err, PortError::Domain(DomainError::ResourceNotFound));
            assert!(
                cs_egress.is_empty(),
                "narrowed resolve_project_in CursorStale must emit empty egress: {cs_egress:?}"
            );
        } else {
            assert_eq!(
                cs_err,
                PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
            );
            assert!(
                cs_egress.space_projects.contains(&space_id),
                "wide resolve_project_in CursorStale must witness space_projects: {cs_egress:?}"
            );
        }
    }

    // 37(i). `ability_tools.rs` `use_role` pure replay (`ControlCommit.replayed == true`) +
    // `AuthenticationFailed` on pinned role reload: must return `AuthenticationFailed` directly
    // (NOT `Unavailable(Unknown, RetrySameCommand)`).
    let ur_role_created = call(
        fixture,
        &fixture.human,
        131,
        "create_ability",
        json!({
            "kind": "role",
            "scope": {"kind": "project", "project": work_handle},
            "name": "replay-auth-role",
            "instructions": "Role bound then replayed under AuthenticationFailed."
        }),
    )
    .await
    .unwrap();
    let ur_role_id = NoteId::parse(
        ur_role_created.structured_content["noteId"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let ur_session = call(
        fixture,
        &fixture.human,
        132,
        "start_session",
        json!({"project": work_handle}),
    )
    .await
    .unwrap();
    let ur_ep_id = ur_session.structured_content["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ur_ctx = McpInvocationContext {
        account: fixture.human.clone(),
        target: EgressTarget::ExternalMcp,
        request_key: scoped_key(13, 65),
    };
    let ur_args = json!({
        "role": "replay-auth-role",
        "project": work_handle,
        "session": ur_ep_id,
    });
    let ur_ok = fixture
        .registry
        .call_tool_with_egress_for_test(ur_ctx.clone(), "use_role", ur_args.clone())
        .await
        .expect("attempt 1 external use_role bind must succeed");
    assert_eq!(ur_ok.structured_content["name"], json!("replay-auth-role"));
    *reads.fail_get_note_for.lock().unwrap() =
        Some((ur_role_id, DomainError::AuthenticationFailed));
    let (ur_err, _) = *fixture
        .registry
        .call_tool_with_egress_for_test(ur_ctx, "use_role", ur_args)
        .await
        .err()
        .expect("pure replay use_role hitting AuthenticationFailed must fail");
    assert!(reads.fail_get_note_for.lock().unwrap().is_none());
    assert_eq!(
        ur_err,
        PortError::Domain(DomainError::AuthenticationFailed),
        "pure replay use_role must pass through AuthenticationFailed directly instead of Unavailable(Unknown)"
    );

    // 37(j). `organize/links.rs` `links::many` multi-Space abort:
    // Space A (smaller SpaceId in BTreeMap order) commits item 0; Space B fails `fence_canonical_effect`
    // with `AuthenticationFailed`. Assert Space B's tentative `link-route-*` key is aborted from
    // `mcp_dedup` while Space A's committed `link-route-*` key remains recorded.
    let (first_space, second_space, first_note, second_note) = if space_id < shared.scope().space_id
    {
        let n0 = scoped_note(13, 70);
        case.note(work, n0.clone(), "lm-multi-a", DocClass::UserDoc)
            .await;
        (
            space_id.clone(),
            shared.scope().space_id.clone(),
            n0,
            clean_valid_sh.clone(),
        )
    } else {
        let n1 = scoped_note(13, 70);
        case.note(work, n1.clone(), "lm-multi-b", DocClass::UserDoc)
            .await;
        (
            shared.scope().space_id.clone(),
            space_id.clone(),
            clean_valid_sh.clone(),
            n1,
        )
    };
    let _ = first_space;
    let mut multi_ctrl_inner =
        DelegatingControl::new(Arc::new(ControlPlane::new(case.local.provider.clone())));
    multi_ctrl_inner.fail_fence_space = Some(second_space);
    let multi_ctrl = Arc::new(multi_ctrl_inner);
    let multi_reg = make_settlement_reg(
        fixture,
        multi_ctrl.clone(),
        default_settlement_catalog(fixture),
    );
    let multi_key = scoped_key(13, 71);
    let (multi_err, _) = *multi_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: fixture.human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: multi_key,
            },
            "link_many",
            json!({
                "links": [
                    {"from": first_note, "relation": "references", "toTitle": "Multi A"},
                    {"from": second_note, "relation": "references", "toTitle": "Multi B"},
                ]
            }),
        )
        .await
        .err()
        .expect("multi-Space link_many failing Space B must abort");
    assert!(
        matches!(
            multi_err,
            PortError::Unavailable(ref f) if f.effect() == CommitEffect::Unknown
        ),
        "after Space A committed, Space B abort must map to Unavailable(Unknown): {multi_err:?}"
    );
    let recorded_keys = multi_ctrl.recorded_dedup.lock().unwrap().clone();
    assert_eq!(
        recorded_keys.len(),
        2,
        "link_many must record 2 tentative link-route keys: {recorded_keys:?}"
    );
    let aborted_keys = multi_ctrl.aborted_dedup.lock().unwrap().clone();
    assert!(
        aborted_keys.contains(&recorded_keys[1].request_key),
        "Space B link-route-1 must be aborted on abort_links_many_batch: {aborted_keys:?}"
    );
    assert!(
        !aborted_keys.contains(&recorded_keys[0].request_key),
        "committed Space A link-route-0 must NOT be aborted: {aborted_keys:?}"
    );
    let route_0 = fixture
        .control
        .lookup_mcp_dedup(fixture.human.clone(), recorded_keys[0].clone())
        .await
        .unwrap();
    let route_1 = fixture
        .control
        .lookup_mcp_dedup(fixture.human.clone(), recorded_keys[1].clone())
        .await
        .unwrap();
    assert!(
        route_0.is_some(),
        "committed Space A link-route-0 must remain in mcp_dedup"
    );
    assert!(
        route_1.is_none(),
        "uncommitted Space B link-route-1 must be deleted from mcp_dedup on abort_links_many_batch"
    );

    // 37(k). `note_tools/create/proposal.rs::apply_one` post-replay `AuthenticationFailed`:
    // Prepare a 2-note `create_notes` proposal in `shared`. On `apply_proposed_diff`, step 0
    // commits freshly (`owner.has_real_commit() == true`). Pause step 1 right before canonical
    // `create_note_at` (after `checked_before == false`), concurrently finish step 1 via a
    // second `apply_proposed_diff` so attempt 1's `create_note_at` returns `replayed == true`
    // with `checked_before == false`, and arm `fail_note_metadata_for(step1_note, AuthenticationFailed)`:
    // attempt 1 MUST return `AuthenticationFailed` directly instead of `Unavailable(Unknown)`.
    let (ap_prop, _) = Box::pin(super::proposal_note_cases::pending_note_action(
        fixture,
        &case.scope,
        &foreign_prov.resource.id,
        &foreign_prov.model,
        135,
        "create_notes",
        json!({
            "project": shared_work_handle,
            "notes": [
                {"title": "Apply Replay Step 0", "body": "Step 0"},
                {"title": "Apply Replay Step 1", "body": "Step 1"}
            ]
        }),
    ))
    .await;
    let (ap0_arr, ap0_rel) = reads.pause_before_note_write();
    let mut ap_pending = Box::pin(
        fixture
            .registry
            .apply_proposed_diff(fixture.human.clone(), ap_prop.clone()),
    );
    tokio::select! {
        res = &mut ap_pending => panic!("apply_proposed_diff finished before step 0 pause: {:?}", res.err()),
        arrived = ap0_arr => { arrived.unwrap(); }
    }
    let (ap1_arr, ap1_rel) = reads.pause_before_note_write();
    ap0_rel.send(()).unwrap();
    tokio::select! {
        res = &mut ap_pending => panic!("apply_proposed_diff finished before step 1 pause: {:?}", res.err()),
        arrived = ap1_arr => { arrived.unwrap(); }
    }
    let ap_race_res = fixture
        .registry
        .apply_proposed_diff(fixture.human.clone(), ap_prop)
        .await
        .expect("concurrent apply_proposed_diff must commit step 1 cleanly");
    let step1_note = NoteId::parse(
        ap_race_res.result["results"][1]["noteId"]
            .as_str()
            .expect("step 1 noteId"),
    )
    .unwrap();
    *reads.fail_note_metadata_for.lock().unwrap() =
        Some((step1_note, DomainError::AuthenticationFailed));
    ap1_rel.send(()).unwrap();
    let ap_err = ap_pending
        .await
        .expect_err("post-replay verify_proposal_note_replay_write AuthenticationFailed must fail");
    assert!(reads.fail_note_metadata_for.lock().unwrap().is_none());
    assert_eq!(
        ap_err,
        PortError::Domain(DomainError::AuthenticationFailed),
        "apply_one post-replay AuthenticationFailed must pass through directly after step 0 committed"
    );
}

async fn replay_and_egress_consistency_regressions(
    case: &Case<'_>,
    work: &FolderRef,
    peer: &FolderRef,
) {
    let fixture = case.fixture;
    let reads = &fixture.projections;
    let space_id = case.scope.scope().space_id.clone();
    let work_handle = format!("{}/work", case.slug);

    // 1. `start_session` pure replay (`opened.replayed == true`): post-replay
    //    `AuthenticationFailed` in `bootstrap_context` must pass through directly
    //    (not be wrapped as `Unavailable(Unknown, RetrySameCommand)`).
    let ss_del = Arc::new(DelegatingControl::new(Arc::new(ControlPlane::new(
        case.local.provider.clone(),
    ))));
    let ss_reg = make_settlement_reg(fixture, ss_del.clone(), default_settlement_catalog(fixture));
    let ss_args = json!({"project": work_handle});
    let ss_first = ss_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: fixture.human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: scoped_key(14, 1),
            },
            "start_session",
            ss_args.clone(),
        )
        .await
        .expect("fresh start_session must succeed");
    assert_eq!(ss_first.structured_content["session"]["state"], "new");
    let ss_ep_id = ss_first.structured_content["session"]["id"]
        .as_str()
        .expect("episode id")
        .to_owned();
    ss_del
        .fail_next_bootstrap_auth
        .store(true, Ordering::SeqCst);
    let (ss_replay_err, _) = *ss_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: fixture.human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: scoped_key(14, 1),
            },
            "start_session",
            ss_args,
        )
        .await
        .err()
        .expect("start_session pure replay hitting bootstrap AuthenticationFailed must fail");
    assert_eq!(
        ss_replay_err,
        PortError::Domain(DomainError::AuthenticationFailed),
        "start_session pure replay must preserve AuthenticationFailed instead of Unavailable(Unknown)"
    );

    // 2. `session/address.rs` Instance Space upfront rejection + project-pinned `CursorStale`
    //    masking + `ability_tools.rs` `observed_scope` before `project_for_folder`.
    let inst_space_id = case
        .scope
        .auth()
        .instance_space()
        .expect("fixture has Instance Space")
        .clone();
    let inst_slug = fixture
        .canonical
        .read_space(&inst_space_id)
        .await
        .unwrap()
        .slug;
    let (inst_err, inst_egress) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 14, 2, &case.local),
            "list_notes",
            json!({"project": inst_slug}),
        )
        .await
        .err()
        .expect("Instance Space project lookup must fail ResourceNotFound");
    assert_eq!(inst_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        !inst_egress.space_projects.contains(&inst_space_id),
        "Instance Space project lookup must never emit space_projects(Instance): {inst_egress:?}"
    );

    let pin_cs_flip = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pin_cs_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let pin_cs_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let pin_cs_reg = make_settlement_reg(
        fixture,
        pin_cs_ctrl,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::ProjectBySlugCursorStale {
                space: space_id.clone(),
                flip: pin_cs_flip,
                fired: pin_cs_fired.clone(),
            },
        ),
    );
    let (pin_cs_err, pin_cs_egress) = *pin_cs_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 14, 3, &case.local),
            "list_notes",
            json!({"project": work_handle}),
        )
        .await
        .err()
        .expect("project-pinned CursorStale in resolve_project_in must mask to ResourceNotFound");
    assert!(pin_cs_fired.load(Ordering::SeqCst));
    assert_eq!(pin_cs_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(pin_cs_egress.space_projects.is_empty());

    // Project-pinned `project_for_folder` `CursorStale` masking via episode `project_hint`:
    let pf_cs_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
        None,
        None,
    );
    let pf_cs_reg = make_settlement_reg(
        fixture,
        pf_cs_ctrl,
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::ProjectCursorStale(work.clone()),
        ),
    );
    let (pf_cs_err, pf_cs_egress) = *pf_cs_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: fixture.human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: scoped_key(14, 4),
            },
            "list_abilities",
            json!({"session": ss_ep_id, "space": case.slug}),
        )
        .await
        .err()
        .expect("ExternalMcp control sees CursorStale");
    assert_eq!(
        pf_cs_err,
        PortError::Domain(DomainError::validation(ValidationReason::CursorStale))
    );
    assert!(pf_cs_egress.is_empty());
    let (pf_cs_pin_err, pf_cs_pin_egress) = *pf_cs_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(
                    fixture.human.auth().restrict_to_project(work).unwrap(),
                    budget(),
                ),
                target: EgressTarget::ExternalMcp,
                request_key: scoped_key(14, 5),
            },
            "list_abilities",
            json!({"session": ss_ep_id, "space": case.slug}),
        )
        .await
        .err()
        .expect("project-pinned project_for_folder CursorStale must mask to ResourceNotFound");
    assert_eq!(
        pf_cs_pin_err,
        PortError::Domain(DomainError::ResourceNotFound)
    );
    assert!(pf_cs_pin_egress.is_empty());

    // `ability_tools.rs` records `(space_ctx, None, Some(hint.folder_id))` BEFORE
    // `project_for_folder_in(call, &space_ctx, &hint)`: inject `ProjectWrongFolder`
    // directly on `catalog.project(work)` inside `project_for_folder_in` (triggering
    // `InvalidState` at `session/address.rs` OUTSIDE `settle_project_lookup_error`,
    // BEFORE `resolve_ability_target_scope` records any post-lookup scope) and narrow
    // consent to `peer` on the settlement `select_provider` call
    // (`flip_after_selects = Some(1)`, after `resolve_space_raw`'s `confined_space`
    // select #0): wide run returns `InvalidState`, narrowed run collapses to
    // `ResourceNotFound` solely because `load_episode_for_ability` registered
    // `(space_ctx, None, Some(hint.folder_id))`.
    for (narrow, tag) in [(false, 6u8), (true, 7u8)] {
        let sb_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pb_ctrl = make_settlement_ctrl(
            &case.local,
            peer.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
            narrow.then_some(1),
            None,
        );
        let pb_reg = make_settlement_reg(
            fixture,
            pb_ctrl,
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::ProjectWrongFolder {
                    project: work.clone(),
                    wrong: peer.clone(),
                    fired: sb_fired.clone(),
                },
            ),
        );
        let pb_auth = case
            .scope
            .auth()
            .for_agent_run(
                scoped_run(14, tag),
                case.scope.scope().space_id.clone(),
                ChatAudience::Personal,
                case.scope.auth().spaces().clone(),
            )
            .unwrap()
            .with_chat_episode(EpisodeId::parse(&ss_ep_id).unwrap());
        let (pb_err, pb_egress) = *pb_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(pb_auth, budget()),
                    target: EgressTarget::InAppProvider {
                        provider: case.local.resource.id.clone(),
                        model: case.local.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(14, tag),
                },
                "list_abilities",
                json!({"session": ss_ep_id, "space": case.slug}),
            )
            .await
            .err()
            .expect("list_abilities ProjectWrongFolder inside project_for_folder_in must fail");
        assert!(
            sb_fired.load(Ordering::SeqCst),
            "ProjectWrongFolder must fire during load_episode_for_ability project_for_folder_in"
        );
        if narrow {
            assert_eq!(pb_err, PortError::Domain(DomainError::ResourceNotFound));
            assert!(pb_egress.is_empty());
        } else {
            assert_eq!(
                pb_err,
                PortError::Domain(DomainError::validation(ValidationReason::InvalidState))
            );
        }
    }

    // 3. `corpus.rs::witness_folder_readonly_in_writable_space` project drift:
    //    Lock `work/ro-folder-drift`, invoke `create_note` targeting it, pause right before
    //    `CatalogDisclosure::Folder`, unlock + move the folder to `peer`: wide run returns
    //    `SpaceReadOnly` with `space_metadata`, narrowed `peer` run collapses to `ResourceNotFound`.
    for (narrow, tag) in [(false, 10u8), (true, 11u8)] {
        let ro_sub = case.folder(&format!("work/ro-sub-drift-{tag}")).await;
        fixture
            .canonical
            .set_folder_write_lock(case.scope.clone(), ro_sub.folder_id.clone(), true)
            .await
            .unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (rel_tx, rel_rx) = tokio::sync::oneshot::channel();
        let ro_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ro_ctrl =
            make_settlement_ctrl(&case.local, peer.clone(), ro_active.clone(), None, None);
        let ro_reg = make_settlement_reg(
            fixture,
            ro_ctrl,
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::PauseBeforeFolderDisclosure {
                    folder: ro_sub.clone(),
                    entered: std::sync::Mutex::new(Some(entered_tx)),
                    release: std::sync::Mutex::new(Some(rel_rx)),
                },
            ),
        );
        let mut pending = Box::pin(ro_reg.call_tool_with_egress_for_test(
            make_settlement_ctx(case, 14, tag, &case.local),
            "create_note",
            json!({
                "project": work_handle,
                "path": format!("ro-sub-drift-{tag}"),
                "title": format!("Locked Dir {tag}"),
                "body": "Body",
            }),
        ));
        tokio::select! {
            res = &mut pending => panic!("create_note finished before PauseBeforeFolderDisclosure: {:?}", res.err()),
            arrived = entered_rx => { arrived.unwrap(); }
        }
        fixture
            .canonical
            .set_folder_write_lock(case.scope.clone(), ro_sub.folder_id.clone(), false)
            .await
            .unwrap();
        let ro_snap = fixture
            .canonical
            .resolve_folder_path(
                case.scope.clone(),
                Some(ro_sub.folder_id.clone()),
                String::new(),
            )
            .await
            .unwrap()
            .unwrap();
        let mut mv_sub = mutation(
            &case.scope,
            notarium_core::ports::MoveFolder {
                folder: ro_sub.folder_id.clone(),
                new_parent: Some(peer.folder_id.clone()),
            },
        );
        mv_sub.preconditions.revision = Some(ro_snap.revision);
        mv_sub.identity.key = scoped_key(14, tag + 50);
        fixture
            .canonical
            .move_folder(case.scope.clone(), mv_sub)
            .await
            .unwrap();
        if narrow {
            ro_active.store(true, Ordering::SeqCst);
        }
        rel_tx.send(()).unwrap();
        let (err, egress) = *pending
            .await
            .err()
            .expect("locked folder SpaceReadOnly must fail");
        if narrow {
            assert_eq!(err, PortError::Domain(DomainError::ResourceNotFound));
            assert!(egress.is_empty());
        } else {
            assert_eq!(err, PortError::Domain(DomainError::SpaceReadOnly));
            assert!(
                egress.space_metadata.contains(&space_id),
                "witness_folder_readonly_in_writable_space must emit space_metadata on project drift: {egress:?}"
            );
        }
    }

    // 4. `verify_egress_batch_fresh` stale `HistoryScope` incarnation check with zero
    //    witnessed notes/folders: `move_folder` resolves the Space (skipping the first 2
    //    `catalog.space` calls), hits `resolve_folder_path` `BudgetExceeded` (empty delta,
    //    only `known_scope`), then `catalog.space` returns a swapped incarnation during
    //    settlement -> `live.scope() != history` must collapse `BudgetExceeded` to
    //    `ResourceNotFound`.
    let mut swap_del =
        DelegatingControl::new(Arc::new(ControlPlane::new(case.local.provider.clone())));
    swap_del.override_select_scope = Some(case.scope.scope().clone());
    let swap_reg = make_settlement_reg(
        fixture,
        Arc::new(swap_del),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::SwapSpaceIncarnationAfterN {
                space: space_id.clone(),
                skip: Arc::new(AtomicUsize::new(2)),
            },
        ),
    );
    *reads.fail_next_resolve_folder_domain.lock().unwrap() =
        Some(DomainError::validation(ValidationReason::BudgetExceeded));
    let (swap_err, swap_egress) = *swap_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 14, 20, &case.local),
            "move_folder",
            json!({"folder": "inc-swap-a", "toFolder": "inc-swap-b"}),
        )
        .await
        .err()
        .expect("move_folder hitting BudgetExceeded after Space incarnation swap must fail closed");
    assert!(
        reads
            .fail_next_resolve_folder_domain
            .lock()
            .unwrap()
            .is_none()
    );
    assert_eq!(swap_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(
        swap_egress.is_empty(),
        "stale HistoryScope incarnation in verify_egress_batch_fresh must drop egress: {swap_egress:?}"
    );

    // 5. `links.rs::hydrate_journaled` live source project drift before target/alias error:
    //    Journal `link` (`src` in `work` -> `dst` in `work`), move `src` into `peer`, then
    //    replay under consent narrowing to `work` right after `authorize_source` succeeds on
    //    `src` in `peer` while `dst` fails with `BudgetExceeded`: must collapse to
    //    `ResourceNotFound` via `observed_targets.insert((live_source_project, source_class))`.
    let ls_src = scoped_note(14, 30);
    let ls_dst = scoped_note(14, 31);
    case.note(work, ls_src.clone(), "ls-src-work", DocClass::UserDoc)
        .await;
    case.note(work, ls_dst.clone(), "ls-dst-work", DocClass::UserDoc)
        .await;
    let ls_args = json!({"from": ls_src, "relation": "references", "to": ls_dst});
    reads.fail_next_link_not_committed();
    let (ls_e1, _) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 14, 30, &case.local),
            "link",
            ls_args.clone(),
        )
        .await
        .err()
        .expect("attempt 1 must fail NotCommitted after journaling link-route");
    assert!(matches!(ls_e1, PortError::DeadlineExceeded(_)));
    let mut mv_ls_src = mutation(
        &case.scope,
        MoveNote {
            note: ls_src.clone(),
            parent: Some(peer.folder_id.clone()),
            slug: "ls-src-moved-peer".into(),
        },
    );
    mv_ls_src.identity.key = scoped_key(14, 32);
    fixture
        .canonical
        .move_note(case.scope.clone(), mv_ls_src)
        .await
        .unwrap();
    let ls_ctrl = make_settlement_ctrl(
        &case.local,
        work.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Some(1),
        None,
    );
    let ls_reg = make_settlement_reg(fixture, ls_ctrl, default_settlement_catalog(fixture));
    *reads.fail_note_metadata_for.lock().unwrap() = Some((
        ls_dst.clone(),
        DomainError::validation(ValidationReason::BudgetExceeded),
    ));
    let (ls_err, ls_egress) = *ls_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 14, 30, &case.local),
            "link",
            ls_args,
        )
        .await
        .err()
        .expect("replayed link whose source moved to peer before target BudgetExceeded must fail closed");
    assert!(reads.fail_note_metadata_for.lock().unwrap().is_none());
    assert_eq!(ls_err, PortError::Domain(DomainError::ResourceNotFound));
    assert!(ls_egress.is_empty());

    // 6. `ability_tools::parse_explicit_identity_scoped`: a valid `NoteId` belonging to
    //    another project (`peer`) must return `ResourceNotFound` instead of falling back
    //    to name lookup against a skill in `work` whose name equals that `NoteId`.
    let peer_ab_dir = case.folder("peer/.abilities").await;
    let work_ab_dir = case.folder("work/.abilities").await;
    let peer_skill_id = scoped_note(14, 41);
    let mut peer_sk_cmd = mutation(
        &case.scope,
        CreateNote {
            note: peer_skill_id.clone(),
            parent: Some(peer_ab_dir.folder_id.clone()),
            slug: "peer-explicit-id".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: "---\nkind: skill\nname: peer-explicit-id\ndescription: Peer skill\n---\nPeer body.\n".into(),
        },
    );
    peer_sk_cmd.identity.key = scoped_key(14, 41);
    fixture
        .canonical
        .create_note(case.scope.clone(), peer_sk_cmd)
        .await
        .unwrap();
    let decoy_skill_id = scoped_note(14, 42);
    let decoy_name = peer_skill_id.as_str().to_owned();
    let mut decoy_sk_cmd = mutation(
        &case.scope,
        CreateNote {
            note: decoy_skill_id,
            parent: Some(work_ab_dir.folder_id.clone()),
            slug: "decoy-name-skill".into(),
            class: DocClass::Skill,
            folder_page: false,
            carrier: format!(
                "---\nkind: skill\nname: {decoy_name}\ndescription: Decoy named after peer NoteId\n---\nDecoy body.\n"
            ),
        },
    );
    decoy_sk_cmd.identity.key = scoped_key(14, 42);
    fixture
        .canonical
        .create_note(case.scope.clone(), decoy_sk_cmd)
        .await
        .unwrap();
    let (nf_err, _) = *case
        .local
        .registry
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 14, 43, &case.local),
            "use_skill",
            json!({"ref": peer_skill_id, "project": work_handle}),
        )
        .await
        .err()
        .expect(
            "use_skill with valid peer NoteId in project=work must not fall back to name lookup",
        );
    assert_eq!(nf_err, PortError::Domain(DomainError::ResourceNotFound));

    // 7. `links::many` fully-succeeded batch (zero `planning_failed`) must verify live
    //    delta freshness so a target moved `work -> peer` between target settlement and
    //    source receipt hydration never returns `Ok` with a stale `work` witness.
    let lm_ok_src = scoped_note(14, 44);
    let lm_ok_dst = scoped_note(14, 45);
    case.note(work, lm_ok_src.clone(), "lm-ok-src", DocClass::UserDoc)
        .await;
    case.note(work, lm_ok_dst.clone(), "lm-ok-dst", DocClass::UserDoc)
        .await;
    let (lm_arr, lm_rel) = reads.pause_note_metadata_batch();
    let mut lm_pending = Box::pin(case.local.registry.call_tool_with_egress_for_test(
        make_settlement_ctx(case, 14, 44, &case.local),
        "link_many",
        json!({"links": [{"from": lm_ok_src, "relation": "references", "to": lm_ok_dst}]}),
    ));
    tokio::select! {
        res = &mut lm_pending => panic!("link_many finished before first pause_note_metadata_batch: {:?}", res.err()),
        arrived = lm_arr => { arrived.unwrap(); }
    }
    // First batch call is `settle_committed_stable_targets` (target in `work`); arm a
    // second pause on the immediately following source `get_note_metadata_batch` and move
    // `lm_ok_dst` into `peer` while paused.
    let (lm_arr2, lm_rel2) = reads.pause_note_metadata_batch();
    lm_rel.send(()).unwrap();
    tokio::select! {
        res = &mut lm_pending => panic!("link_many finished before source pause_note_metadata_batch: {:?}", res.err()),
        arrived = lm_arr2 => { arrived.unwrap(); }
    }
    let mut mv_lm_dst = mutation(
        &case.scope,
        MoveNote {
            note: lm_ok_dst.clone(),
            parent: Some(peer.folder_id.clone()),
            slug: "lm-ok-dst-moved-peer".into(),
        },
    );
    mv_lm_dst.identity.key = scoped_key(14, 145);
    fixture
        .canonical
        .move_note(case.scope.clone(), mv_lm_dst)
        .await
        .unwrap();
    lm_rel2.send(()).unwrap();
    let (lm_ok_err, _) = *lm_pending
        .await
        .err()
        .expect("fully-succeeded link_many with stale target project witness must fail closed");
    assert!(
        matches!(
            lm_ok_err,
            PortError::Unavailable(ref failure)
                if failure.effect() == notarium_core::error::CommitEffect::Unknown
                    && failure.retry() == notarium_core::error::RetryAdvice::RetrySameCommand
        ),
        "committed link_many catching stale target witness must return Unavailable(Unknown, RetrySameCommand), got {lm_ok_err:?}"
    );

    // 8. `verify_egress_batch_fresh` handling `HistoryIncarnationMismatch` from
    //    `fetch_live_note_metadata_chunked`: swapping the Space incarnation during
    //    settlement's note metadata fetch must retry/fail closed with `ResourceNotFound`
    //    instead of leaking `HistoryIncarnationMismatch`.
    let inc_note = scoped_note(14, 46);
    case.note(work, inc_note.clone(), "inc-verify-note", DocClass::UserDoc)
        .await;
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), work.folder_id.clone(), true)
        .await
        .unwrap();
    let mut inc_del =
        DelegatingControl::new(Arc::new(ControlPlane::new(case.local.provider.clone())));
    inc_del.override_select_scope = Some(case.scope.scope().clone());
    let inc_reg = make_settlement_reg(
        fixture,
        Arc::new(inc_del),
        super::boundary_invariants::settlement_catalog(
            fixture,
            SettlementFault::SwapSpaceIncarnationAfterN {
                space: space_id.clone(),
                skip: Arc::new(AtomicUsize::new(2)),
            },
        ),
    );
    let (inc_err, inc_egress) = *inc_reg
        .call_tool_with_egress_for_test(
            make_settlement_ctx(case, 14, 46, &case.local),
            "delete_note",
            json!({"ref": inc_note}),
        )
        .await
        .err()
        .expect("delete_note hitting SpaceReadOnly while incarnation swaps during verification must fail");
    fixture
        .canonical
        .set_folder_write_lock(case.scope.clone(), work.folder_id.clone(), false)
        .await
        .unwrap();
    assert_eq!(
        inc_err,
        PortError::Domain(DomainError::ResourceNotFound),
        "HistoryIncarnationMismatch during verify_egress_batch_fresh must fail closed to ResourceNotFound, not leak incarnation mismatch"
    );
    assert!(inc_egress.is_empty());
}

#[allow(clippy::too_many_lines)]
async fn incarnation_destination_and_ability_regressions(
    case: &Case<'_>,
    shared: &SpaceContext,
    foreign_prov: &LoopbackProvider,
    peer: &FolderRef,
    binding: &PersonalToolInvocation,
) {
    let fixture = case.fixture;
    let space_id = case.scope.scope().space_id.clone();
    let shared_space_id = shared.scope().space_id.clone();
    let shared_slug = fixture
        .canonical
        .read_space(&shared_space_id)
        .await
        .unwrap()
        .slug;
    let work_handle = format!("{}/work", case.slug);
    let shared_work_handle = format!("{shared_slug}/cp-work");
    const TAG_RUN: u8 = 238;

    // 1. Personal chat `binding.source` incarnation drift on direct write and
    //    foreign-Space `create_notes` proposal settlement.
    {
        let inc_del =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        let inc_selects = inc_del.select_calls.clone();
        // Skip the first `catalog.space(binding.source)` check inside `needs_proposal`
        // so the swap triggers during direct-write space resolution (`check_personal_source`).
        let inc_skip = Arc::new(AtomicUsize::new(1));
        let inc_reg = make_settlement_reg(
            fixture,
            Arc::new(inc_del),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::SwapSpaceIncarnationAfterN {
                    space: space_id.clone(),
                    skip: inc_skip.clone(),
                },
            ),
        );
        let (dir_err, _) = *inc_reg
            .call_personal_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 1),
                },
                binding.clone(),
                "create_note",
                json!({
                    "project": work_handle,
                    "title": "Stale Source Direct",
                    "body": "Body"
                }),
            )
            .await
            .err()
            .expect("personal direct write after binding.source incarnation swap must fail");
        assert!(
            matches!(
                dir_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
            ),
            "expected HistoryIncarnationMismatch on stale personal direct write, got {dir_err:?}"
        );
        assert_eq!(inc_skip.load(Ordering::SeqCst), 0);
        assert_eq!(
            inc_selects.load(Ordering::SeqCst),
            0,
            "check_personal_source must reject stale binding.source before calling control.select_provider"
        );

        // Separate read-only personal `get_ability` targeting an explicit Instance ref
        // with primary Space incarnation swapped: exercises `check_personal_source`
        // inside `confined_space` without going through `needs_proposal`.
        let inst_space_id = case
            .scope
            .auth()
            .instance_space()
            .expect("fixture must have an instance space")
            .clone();
        let inst_del =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        let inst_selects = inst_del.select_calls.clone();
        let inst_skip = Arc::new(AtomicUsize::new(0));
        let inst_reg = make_settlement_reg(
            fixture,
            Arc::new(inst_del),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::SwapSpaceIncarnationAfterN {
                    space: space_id.clone(),
                    skip: inst_skip.clone(),
                },
            ),
        );
        let inst_ref = AbilityIdentity::Note {
            note: notarium_core::model::NoteRef {
                space_id: inst_space_id.clone(),
                note_id: scoped_note(15, 4),
            },
        }
        .mute_key();
        for (args, key_byte, label) in [
            (json!({"ref": inst_ref}), 4u8, "implicit space"),
            (
                json!({"ref": inst_ref, "space": inst_space_id.as_str()}),
                5u8,
                "explicit Instance space",
            ),
        ] {
            let (inst_err, inst_egress) = *inst_reg
                .call_personal_tool_with_egress_for_test(
                    McpInvocationContext {
                        account: AccountContext::new(case.run(PROPOSAL), budget()),
                        target: EgressTarget::InAppProvider {
                            provider: foreign_prov.resource.id.clone(),
                            model: foreign_prov.model.clone(),
                            primary_project: None,
                        },
                        request_key: scoped_key(15, key_byte),
                    },
                    binding.clone(),
                    "get_ability",
                    args,
                )
                .await
                .err()
                .expect(
                    "personal get_ability on explicit Instance ref with swapped primary incarnation must fail",
                );
            assert!(
                matches!(
                    inst_err,
                    PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                        if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
                ),
                "expected HistoryIncarnationMismatch on personal get_ability Instance ref ({label}), got {inst_err:?}"
            );
            assert!(
                inst_egress.is_empty(),
                "stale primary personal get_ability on Instance ref ({label}) must emit empty egress: {inst_egress:?}"
            );
        }
        assert_eq!(
            inst_selects.load(Ordering::SeqCst),
            0,
            "personal get_ability on Instance ref must reject stale primary before select_provider"
        );

        // Positive control: without incarnation swap, the same foreign create_notes
        // invocation with matching `PROPOSAL` active_run succeeds and stages a proposal.
        let control_reg = make_settlement_reg(
            fixture,
            Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
            default_settlement_catalog(fixture),
        );
        let control_ok = control_reg
            .call_personal_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 3),
                },
                binding.clone(),
                "create_notes",
                json!({
                    "project": shared_work_handle,
                    "notes": [{"title": "Foreign Batch Control Primary", "body": "Body"}]
                }),
            )
            .await
            .expect("positive control foreign create_notes proposal with matching PROPOSAL run must succeed");
        assert_eq!(
            control_ok.structured_content["outcome"],
            json!("approvalRequired")
        );

        let mut prop_del =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        let prop_selects = prop_del.select_calls.clone();
        let prop_swapped_selects = prop_del.swapped_select_calls.clone();
        prop_del.override_select_scope = Some(case.scope.scope().clone());
        // Skip the two upfront `catalog.space(binding.source)` checks in `needs_proposal` and
        // `personal_source` so the incarnation swap fires specifically at `verify_egress_batch_fresh`
        // during foreign `create_notes` proposal settlement.
        let prop_skip = Arc::new(AtomicUsize::new(2));
        let prop_reg = make_settlement_reg(
            fixture,
            Arc::new(prop_del),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::SwapSpaceIncarnationAfterN {
                    space: space_id.clone(),
                    skip: prop_skip.clone(),
                },
            ),
        );
        let (prop_err, prop_egress) = *prop_reg
            .call_personal_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 2),
                },
                binding.clone(),
                "create_notes",
                json!({
                    "project": shared_work_handle,
                    "notes": [{"title": "Foreign Batch Stale Primary", "body": "Body"}]
                }),
            )
            .await
            .err()
            .expect("foreign create_notes proposal after binding.source incarnation swap must fail closed");
        assert_eq!(prop_err, PortError::Domain(DomainError::ResourceNotFound));
        assert!(
            prop_egress.is_empty(),
            "stale binding.source proposal cut must roll back egress: {prop_egress:?}"
        );
        assert_eq!(prop_skip.load(Ordering::SeqCst), 0);
        assert_eq!(
            prop_swapped_selects.load(Ordering::SeqCst),
            0,
            "verify_egress_batch_fresh must reject swapped primary incarnation before select_provider"
        );
        assert!(
            prop_selects.load(Ordering::SeqCst) >= 2,
            "incarnation swap must fire during proposal settlement after needs_proposal and personal_source"
        );
    }

    // 2. `[trashed, purged]` and `[trashed, BudgetExceeded]` replay on `create_note`
    //    and `create_notes`: earlier admitted trashed targets must still record their
    //    container witness before returning a later link's error.
    for (tool, tag) in [("create_note", 10u8), ("create_notes", 15u8)] {
        let trashed_t = scoped_note(15, tag);
        let purged_t = scoped_note(15, tag + 1);
        let active_t = scoped_note(15, tag + 2);
        case.note(
            peer,
            trashed_t.clone(),
            &format!("tp-tr-{tag}"),
            DocClass::UserDoc,
        )
        .await;
        case.note(
            peer,
            purged_t.clone(),
            &format!("tp-pg-{tag}"),
            DocClass::UserDoc,
        )
        .await;
        case.note(
            peer,
            active_t.clone(),
            &format!("tp-ac-{tag}"),
            DocClass::UserDoc,
        )
        .await;
        let payload = |second: &NoteId| {
            let draft = json!({
                "title": format!("Trashed Purged {tag} {}", second.as_str()),
                "body": "Body",
                "links": [
                    {"relation": "references", "to": trashed_t},
                    {"relation": "references", "to": second}
                ]
            });
            if tool == "create_note" {
                json!({
                    "project": work_handle,
                    "title": draft["title"],
                    "body": draft["body"],
                    "links": draft["links"]
                })
            } else {
                json!({"project": work_handle, "notes": [draft]})
            }
        };
        let args_tp = payload(&purged_t);
        let args_tb = payload(&active_t);
        case.local
            .registry
            .call_tool_with_egress_for_test(
                make_settlement_ctx(case, 15, tag, &case.local),
                tool,
                args_tp.clone(),
            )
            .await
            .unwrap();
        case.local
            .registry
            .call_tool_with_egress_for_test(
                make_settlement_ctx(case, 15, tag + 3, &case.local),
                tool,
                args_tb.clone(),
            )
            .await
            .unwrap();
        for (nid, disp, k) in [
            (&trashed_t, DeleteDisposition::Trash, tag + 50),
            (&purged_t, DeleteDisposition::Trash, tag + 51),
            (&purged_t, DeleteDisposition::Purge, tag + 52),
        ] {
            let mut del = mutation(
                &case.scope,
                DeleteNote {
                    note: nid.clone(),
                    disposition: disp,
                },
            );
            del.identity.key = scoped_key(15, k);
            fixture
                .canonical
                .delete_note(case.scope.clone(), del)
                .await
                .unwrap();
        }
        // `[trashed, purged]` replay -> ResourceNotFound while preserving the earlier
        // admitted trashed link's `peer` container witness (`docs/agents.md`).
        let tp_res = case
            .local
            .registry
            .call_tool_with_egress_for_test(
                make_settlement_ctx(case, 15, tag, &case.local),
                tool,
                args_tp,
            )
            .await;
        let tp_egress = if tool == "create_note" {
            let (err, egress) = *tp_res
                .err()
                .expect("create_note [trashed, purged] replay must fail ResourceNotFound");
            assert_eq!(err, PortError::Domain(DomainError::ResourceNotFound));
            egress
        } else {
            let out =
                tp_res.expect("create_notes [trashed, purged] replay returns per-item result");
            assert_eq!(out.structured_content["results"][0]["ok"], json!(false));
            assert_eq!(
                out.structured_content["results"][0]["error"],
                json!("resource_not_found")
            );
            out.egress
        };
        assert!(
            tp_egress
                .folders
                .iter()
                .any(|w| w.reference == *peer && w.project.as_ref() == Some(&peer.folder_id)),
            "{tool}: [trashed, purged] replay must preserve earlier admitted peer container witness: {tp_egress:?}"
        );
        // `[trashed, BudgetExceeded]` replay -> must witness `peer` container before returning BudgetExceeded.
        let tb_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tb_reg = make_settlement_reg(
            fixture,
            Arc::new(ControlPlane::new(case.local.provider.clone())),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::NoteBudgetAfterN {
                    note: active_t.clone(),
                    skip: Arc::new(AtomicUsize::new(0)),
                    fired: tb_fired.clone(),
                },
            ),
        );
        let tb_res = tb_reg
            .call_tool_with_egress_for_test(
                make_settlement_ctx(case, 15, tag + 3, &case.local),
                tool,
                args_tb,
            )
            .await;
        assert!(
            tb_fired.load(Ordering::SeqCst),
            "{tool}: NoteBudgetAfterN must fire on second link"
        );
        let tb_egress = if tool == "create_note" {
            let (err, egress) = *tb_res
                .err()
                .expect("create_note [trashed, BudgetExceeded] replay must fail");
            assert_eq!(
                err,
                PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded))
            );
            egress
        } else {
            let out = tb_res.expect("create_notes [trashed, BudgetExceeded] returns item failure");
            assert_eq!(out.structured_content["results"][0]["ok"], json!(false));
            assert_eq!(
                out.structured_content["results"][0]["error"],
                json!("validation_failed")
            );
            out.egress
        };
        assert!(
            tb_egress
                .folders
                .iter()
                .any(|w| w.reference == *peer && w.project.as_ref() == Some(&peer.folder_id)),
            "{tool}: earlier admitted trashed link must retain peer container witness before returning second link's error: {tb_egress:?}"
        );
    }

    // 3. `ExternalMcp` cross-Space `list_abilities` pagination when session points to an
    //    unavailable project in Space A while caller explicitly paginates Space B.
    {
        let tmp_proj = FolderRef {
            space_id: space_id.clone(),
            folder_id: scoped_folder(15, 30),
        };
        fixture
            .canonical
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: case.scope.scope().clone(),
                active_epoch: fixture
                    .canonical
                    .read_space(&space_id)
                    .await
                    .unwrap()
                    .active_epoch,
                folder_id: tmp_proj.folder_id.clone(),
                parent: None,
                slug: "tmp-unavail-pag".into(),
                display_name: "tmp-unavail-pag".into(),
                is_project: true,
                project_slug: Some("tmp-unavail-pag".into()),
                actor: fixture.human.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let ep_started = call(
            fixture,
            &fixture.human,
            190,
            "start_session",
            json!({"project": format!("{}/tmp-unavail-pag", case.slug)}),
        )
        .await
        .unwrap();
        let unavail_ep = ep_started.structured_content["session"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let tmp_rev = fixture
            .canonical
            .read_entity_revision_at_cutoff(
                case.scope.scope(),
                "folder",
                tmp_proj.folder_id.as_str(),
                None,
            )
            .await
            .unwrap()
            .unwrap()
            .revision_id;
        fixture
            .canonical
            .set_folder_lifecycle(
                case.scope.scope(),
                fixture
                    .canonical
                    .read_space(&space_id)
                    .await
                    .unwrap()
                    .active_epoch,
                &tmp_proj.folder_id,
                &tmp_rev,
                Lifecycle::Trashed,
                fixture.human.auth().principal(),
                None,
            )
            .await
            .unwrap();
        for (i, k) in [(0, 191u8), (1, 192u8)] {
            call(
                fixture,
                &fixture.human,
                k,
                "create_ability",
                json!({
                    "kind": "skill",
                    "scope": {"kind": "space", "space": shared_slug},
                    "name": format!("cross-pag-skill-{i}"),
                    "instructions": format!("Cross-Space pagination skill {i}")
                }),
            )
            .await
            .unwrap();
        }
        let page1 = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: fixture.human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: scoped_key(15, 30),
                },
                "list_abilities",
                json!({
                    "space": shared_slug,
                    "session": unavail_ep,
                    "q": "cross-pag-skill-",
                    "limit": 1
                }),
            )
            .await
            .expect("page 1 for explicit Space B with unavailable session project in Space A must succeed");
        let cursor = page1.structured_content["nextCursor"]
            .as_str()
            .expect("page 1 must return nextCursor")
            .to_owned();
        let page2 = fixture
            .registry
            .call_tool(
                McpInvocationContext {
                    account: fixture.human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: scoped_key(15, 31),
                },
                "list_abilities",
                json!({
                    "space": shared_slug,
                    "session": unavail_ep,
                    "q": "cross-pag-skill-",
                    "limit": 1,
                    "cursor": cursor
                }),
            )
            .await
            .expect("page 2 for explicit Space B must NOT fail on unrelated unavailable session project in Space A");
        let p1_items = page1.structured_content["items"]
            .as_array()
            .expect("page 1 items array");
        let p2_items = page2.structured_content["items"]
            .as_array()
            .expect("page 2 items array");
        assert_eq!(p1_items.len(), 1);
        assert_eq!(p2_items.len(), 1);
        let mut seen_names = BTreeSet::new();
        for item in p1_items.iter().chain(p2_items.iter()) {
            assert_eq!(
                item["spaceId"].as_str(),
                Some(shared_space_id.as_str()),
                "paginated ability must belong to Space B"
            );
            seen_names.insert(item["name"].as_str().expect("ability name").to_owned());
        }
        assert_eq!(
            seen_names,
            BTreeSet::from([
                "cross-pag-skill-0".to_owned(),
                "cross-pag-skill-1".to_owned(),
            ]),
            "page 1 and page 2 must return exact cross-pag-skill-0 and cross-pag-skill-1 in Space B"
        );
    }

    // 4. `resolve_ability` must reject a statically unconsented (or missing-grant)
    //    foreign SpaceId before probing `control.list_spaces` or `catalog.space(shared)`.
    for (remove_grant, key_tag) in [(false, 40u8), (true, 42u8)] {
        let mut restricted_spaces = case.run(TAG_RUN).spaces().clone();
        if remove_grant {
            restricted_spaces.remove(&shared_space_id);
        } else if let Some(grant) = restricted_spaces.get_mut(&shared_space_id) {
            grant.read_classes = BTreeSet::from([DocClass::UserDoc]);
        }
        let restricted_auth = case
            .scope
            .auth()
            .for_agent_run(
                scoped_run(15, key_tag),
                space_id.clone(),
                ChatAudience::Personal,
                restricted_spaces,
            )
            .unwrap();
        let shared_calls = Arc::new(AtomicUsize::new(0));
        let shared_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let static_del =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        let static_list_spaces = static_del.list_spaces_calls.clone();
        let static_reg = make_settlement_reg(
            fixture,
            Arc::new(static_del),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::SpaceBudgetOnCall {
                    space: shared_space_id.clone(),
                    target_call: 0,
                    calls: shared_calls.clone(),
                    fired: shared_fired.clone(),
                },
            ),
        );
        let dummy_note = notarium_core::model::NoteRef {
            space_id: shared_space_id.clone(),
            note_id: scoped_note(15, 41),
        };
        let selector = AbilityIdentity::Note { note: dummy_note }.mute_key();
        for (include_space, sub_tag) in [(true, key_tag), (false, key_tag + 10)] {
            static_list_spaces.store(0, Ordering::SeqCst);
            shared_calls.store(0, Ordering::SeqCst);
            let args = if include_space {
                json!({
                    "ref": selector,
                    "project": work_handle,
                    "space": shared_space_id.as_str()
                })
            } else {
                json!({
                    "ref": selector,
                    "project": work_handle
                })
            };
            let (err, egress) = *static_reg
                .call_tool_with_egress_for_test(
                    McpInvocationContext {
                        account: AccountContext::new(restricted_auth.clone(), budget()),
                        target: EgressTarget::InAppProvider {
                            provider: foreign_prov.resource.id.clone(),
                            model: foreign_prov.model.clone(),
                            primary_project: None,
                        },
                        request_key: scoped_key(15, sub_tag),
                    },
                    "get_ability",
                    args,
                )
                .await
                .err()
                .expect(
                    "get_ability with unconsented or missing-grant foreign SpaceId must fail closed",
                );
            assert_eq!(err, PortError::Domain(DomainError::ResourceNotFound));
            assert!(egress.is_empty());
            assert_eq!(
                static_list_spaces.load(Ordering::SeqCst),
                0,
                "static foreign SpaceId check in resolve_ability must reject before control.list_spaces (remove_grant={remove_grant}, include_space={include_space})"
            );
            assert_eq!(
                shared_calls.load(Ordering::SeqCst),
                0,
                "static foreign SpaceId check in resolve_ability must reject before catalog.space(shared) (remove_grant={remove_grant}, include_space={include_space})"
            );
            assert!(!shared_fired.load(Ordering::SeqCst));
        }
    }

    // Matching normalized `space` & `project` slugs must reuse the resolved
    // SpaceContext on a single-page `list_abilities` call (only 1 `list_spaces`
    // call instead of 2) for both InAppProvider and ExternalMcp.
    let reuse_del =
        DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
    let reuse_list_spaces = reuse_del.list_spaces_calls.clone();
    let reuse_reg = make_settlement_reg(
        fixture,
        Arc::new(reuse_del),
        Arc::new(fixture.canonical.clone()),
    );
    let upper_slug = case.slug.to_uppercase();
    for (label, target, key_byte) in [
        (
            "InAppProvider",
            EgressTarget::InAppProvider {
                provider: foreign_prov.resource.id.clone(),
                model: foreign_prov.model.clone(),
                primary_project: None,
            },
            205u8,
        ),
        ("ExternalMcp", EgressTarget::ExternalMcp, 206u8),
    ] {
        reuse_list_spaces.store(0, Ordering::SeqCst);
        let auth = if label == "ExternalMcp" {
            fixture.human.auth().clone()
        } else {
            case.run(PROPOSAL)
        };
        let _ = reuse_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(auth, budget()),
                    target,
                    request_key: scoped_key(15, key_byte),
                },
                "list_abilities",
                json!({
                    "space": upper_slug,
                    "project": work_handle,
                    "scope": "project"
                }),
            )
            .await
            .expect("matching case-insensitive space + project slugs must succeed");
        assert_eq!(
            reuse_list_spaces.load(Ordering::SeqCst),
            1,
            "{label} list_abilities with matching space & project slugs must call list_spaces only once"
        );
    }

    // 5. True 12-char Space slug (`SpaceId::parse("twelveslugab").is_ok()`, absent
    //    from grants): `matches_space_slug_only` must recognize it as a slug,
    //    reuse the resolved SpaceContext (1 `list_spaces` call), and succeed.
    assert!(
        SpaceId::parse("twelveslugab").is_ok(),
        "test slug must be a valid legacy 12-char SpaceId string"
    );
    let mut slug12_identity = identity(fixture, &fixture.human, 207).await;
    slug12_identity.key = scoped_key(15, 207);
    let slug12_history = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: slug12_identity,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0xf1; 16]),
                    kind: notarium_core::auth::SpaceKind::Shared,
                    name: "twelveslugab".into(),
                },
            },
        )
        .await
        .unwrap()
        .value
        .history;
    let slug12_owner = owner(&fixture.control, slug12_history).await;
    let updated_slug = fixture
        .canonical
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE spaces SET slug = 'twelveslugab' WHERE space_id = '{}'",
            slug12_owner.scope().space_id.as_str(),
        ))
        .await
        .unwrap();
    assert_eq!(updated_slug, 1);
    let slug12_space = fixture
        .canonical
        .read_space(&slug12_owner.scope().space_id)
        .await
        .unwrap();
    assert_eq!(slug12_space.slug, "twelveslugab");
    let slug12_proj = fixture
        .canonical
        .ensure_folder_path(
            slug12_owner.clone(),
            mutation(
                &slug12_owner,
                EnsureFolderPath {
                    base: None,
                    path: "sub".into(),
                },
            ),
        )
        .await
        .unwrap()
        .folder;
    let mark_slug12 = change(
        &fixture.canonical,
        &slug12_owner,
        &slug12_proj,
        MarkProject {
            folder: slug12_proj.folder_id.clone(),
            project_slug: "sub".into(),
            display_name: None,
        },
    )
    .await;
    fixture
        .canonical
        .mark_project(slug12_owner.clone(), mark_slug12)
        .await
        .unwrap();
    let slug12_human = AccountContext::new(slug12_owner.auth().clone(), budget());
    // Seed 2 project abilities in `twelveslugab/sub` so cursor continuation
    // and `get_ability` are exercised alongside single-page `list_abilities`.
    for i in 0u8..2u8 {
        let _ = reuse_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: slug12_human.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: scoped_key(15, 240 + i),
                },
                "create_ability",
                json!({
                    "kind": "skill",
                    "scope": {"kind": "project", "project": "twelveslugab/sub"},
                    "name": format!("slug12-skill-{i}"),
                    "instructions": format!("Twelve-char slug skill {i}")
                }),
            )
            .await
            .unwrap();
    }
    reuse_list_spaces.store(0, Ordering::SeqCst);
    let page1 = reuse_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: slug12_human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: scoped_key(15, 208),
            },
            "list_abilities",
            json!({
                "space": "twelveslugab",
                "project": "twelveslugab/sub",
                "scope": "project",
                "limit": 1
            }),
        )
        .await
        .expect("true 12-char Space slug must resolve cleanly and reuse SpaceContext");
    assert_eq!(
        reuse_list_spaces.load(Ordering::SeqCst),
        1,
        "12-char Space slug with matching project handle must call list_spaces only once"
    );
    let next_cursor = page1.structured_content["nextCursor"]
        .as_str()
        .expect("2 project abilities with limit=1 must yield nextCursor");
    let page2 = reuse_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: slug12_human.clone(),
                target: EgressTarget::ExternalMcp,
                request_key: scoped_key(15, 209),
            },
            "list_abilities",
            json!({
                "space": "twelveslugab",
                "project": "twelveslugab/sub",
                "scope": "project",
                "limit": 1,
                "cursor": next_cursor
            }),
        )
        .await
        .expect("cursor continuation on true 12-char Space slug must succeed");
    assert_eq!(
        page2.structured_content["items"].as_array().unwrap().len(),
        1
    );
    let got_slug12 = reuse_reg
        .call_tool_with_egress_for_test(
            McpInvocationContext {
                account: slug12_human,
                target: EgressTarget::ExternalMcp,
                request_key: scoped_key(15, 226),
            },
            "get_ability",
            json!({
                "ref": "slug12-skill-0",
                "space": "twelveslugab",
                "project": "twelveslugab/sub"
            }),
        )
        .await
        .expect("get_ability with true 12-char Space slug must succeed");
    assert_eq!(
        got_slug12.structured_content["name"],
        json!("slug12-skill-0")
    );

    Box::pin(ability_fault_and_cursor_regressions(
        case,
        foreign_prov,
        &shared_space_id,
        &shared_slug,
        &shared_work_handle,
    ))
    .await;
    Box::pin(create_replay_and_conflict_regressions(
        case,
        peer,
        &work_handle,
    ))
    .await;
    Box::pin(link_narrowing_and_hidden_source_regressions(case, peer)).await;
}

#[allow(clippy::too_many_lines)]
async fn ability_fault_and_cursor_regressions(
    case: &Case<'_>,
    foreign_prov: &LoopbackProvider,
    shared_space_id: &SpaceId,
    shared_slug: &str,
    shared_work_handle: &str,
) {
    let fixture = case.fixture;
    // 6. `ability_tools`: foreign `get_ability(ref="note:<B>:<N>")` hitting
    //    `resolve_ability_space_by_id` `BudgetExceeded` and foreign `list_abilities`
    //    hitting `confine_ability_space_history` `BudgetExceeded` must witness
    //    foreign Space B in `err_egress.skill_spaces`; foreign
    //    `HistoryIncarnationMismatch` in `confine_ability_space_history` must
    //    settle cleanly to `ResourceNotFound`.
    {
        let foreign_note_ref = notarium_core::model::NoteRef {
            space_id: shared_space_id.clone(),
            note_id: scoped_note(15, 60),
        };
        let foreign_selector = AbilityIdentity::Note {
            note: foreign_note_ref,
        }
        .mute_key();

        let id_calls = Arc::new(AtomicUsize::new(0));
        let id_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let id_budget_reg = make_settlement_reg(
            fixture,
            Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
            super::boundary_invariants::settlement_catalog(
                fixture,
                SettlementFault::SpaceBudgetOnCall {
                    space: shared_space_id.clone(),
                    target_call: 0,
                    calls: id_calls,
                    fired: id_fired.clone(),
                },
            ),
        );
        let (get_err, get_egress) = *id_budget_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 210),
                },
                "get_ability",
                json!({"ref": foreign_selector}),
            )
            .await
            .err()
            .expect("foreign SpaceBudget on get_ability must fail");
        assert!(id_fired.load(Ordering::SeqCst));
        assert_eq!(
            get_err,
            PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded)),
            "get_ability: expected BudgetExceeded, got {get_err:?}"
        );
        assert!(
            get_egress.skill_spaces.contains(shared_space_id),
            "get_ability: foreign SpaceBudget must witness shared Space in skill_spaces: {get_egress:?}"
        );

        let list_budget_del =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        *list_budget_del.select_space_fault.lock().unwrap() = Some((
            shared_space_id.clone(),
            ValidationReason::BudgetExceeded,
            true,
        ));
        let list_budget_reg = make_settlement_reg(
            fixture,
            Arc::new(list_budget_del),
            Arc::new(fixture.canonical.clone()),
        );
        let (list_err, list_egress) = *list_budget_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 211),
                },
                "list_abilities",
                json!({"space": shared_slug, "project": shared_work_handle, "scope": "project"}),
            )
            .await
            .err()
            .expect("foreign BudgetExceeded in confine_ability_space_history must fail");
        assert_eq!(
            list_err,
            PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded)),
            "list_abilities: expected BudgetExceeded, got {list_err:?}"
        );
        assert!(
            list_egress.skill_spaces.contains(shared_space_id),
            "list_abilities: foreign BudgetExceeded must witness shared Space in skill_spaces: {list_egress:?}"
        );

        let inc_del =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        *inc_del.select_space_fault.lock().unwrap() = Some((
            shared_space_id.clone(),
            ValidationReason::HistoryIncarnationMismatch,
            false,
        ));
        let inc_ab_reg = make_settlement_reg(
            fixture,
            Arc::new(inc_del),
            Arc::new(fixture.canonical.clone()),
        );
        let (inc_err, inc_egress) = *inc_ab_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 212),
                },
                "get_ability",
                json!({"ref": foreign_selector}),
            )
            .await
            .err()
            .expect("foreign incarnation mismatch on get_ability must fail closed");
        assert_eq!(
            inc_err,
            PortError::Domain(DomainError::ResourceNotFound),
            "persistent foreign HistoryIncarnationMismatch on get_ability must settle to ResourceNotFound, got {inc_err:?}"
        );
        assert!(inc_egress.is_empty());

        let inc_once_del =
            DelegatingControl::new(Arc::new(ControlPlane::new(foreign_prov.provider.clone())));
        *inc_once_del.select_space_fault.lock().unwrap() = Some((
            shared_space_id.clone(),
            ValidationReason::HistoryIncarnationMismatch,
            true,
        ));
        let inc_once_reg = make_settlement_reg(
            fixture,
            Arc::new(inc_once_del),
            Arc::new(fixture.canonical.clone()),
        );
        let (inc_once_err, inc_once_egress) = *inc_once_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 213),
                },
                "get_ability",
                json!({"ref": foreign_selector}),
            )
            .await
            .err()
            .expect(
                "transient foreign incarnation mismatch on get_ability must settle with witness",
            );
        assert_eq!(
            inc_once_err,
            PortError::Domain(DomainError::validation(
                ValidationReason::HistoryIncarnationMismatch
            )),
            "transient foreign HistoryIncarnationMismatch with live Space-wide Skill consent must settle with skill_spaces witness, got {inc_once_err:?}"
        );
        assert!(
            inc_once_egress.skill_spaces.contains(shared_space_id),
            "transient foreign HistoryIncarnationMismatch must witness shared Space in skill_spaces: {inc_once_egress:?}"
        );

        // 6b. Incompatible Stage 2 `list_abilities` cursors MUST fail closed
        //     BEFORE confining Space B (`DelegatingControl.select_space_fault`
        //     on B never fires, zero egress, clean caller taint):
        //     (i)   cursor for Space A with explicit `space = B`;
        //     (ii)  cursor for Space A with explicit `space = B` + `project = A/work`;
        //     (iii) cursor for project in B with explicit `space = B` (no project).
        let cross_del = Arc::new(DelegatingControl::new(Arc::new(ControlPlane::new(
            foreign_prov.provider.clone(),
        ))));
        let cross_reg = make_settlement_reg(
            fixture,
            cross_del.clone(),
            Arc::new(fixture.canonical.clone()),
        );
        let page_a = cross_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 227),
                },
                "list_abilities",
                json!({"space": case.slug, "limit": 1}),
            )
            .await
            .expect("initial page on primary Space must succeed");
        let cursor_a = page_a.structured_content["nextCursor"]
            .as_str()
            .expect("primary Space list_abilities with limit=1 must yield nextCursor");
        let page_b_proj = cross_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: foreign_prov.resource.id.clone(),
                        model: foreign_prov.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 241),
                },
                "list_abilities",
                json!({"project": shared_work_handle, "scope": "project", "limit": 1}),
            )
            .await
            .expect("initial project page on shared Space B must succeed");
        let cursor_b_proj = page_b_proj.structured_content["nextCursor"].as_str();
        let primary_work_handle = format!("{}/work", case.slug);
        let mut stage2_cases = vec![
            (
                "space B with Space A cursor",
                228u8,
                json!({"space": shared_slug, "cursor": cursor_a, "limit": 1}),
                PortError::Domain(DomainError::ResourceNotFound),
            ),
            (
                "space B + project A/work with Space A cursor",
                242u8,
                json!({"space": shared_slug, "project": primary_work_handle, "cursor": cursor_a, "limit": 1}),
                PortError::Domain(DomainError::ResourceNotFound),
            ),
        ];
        if let Some(cur_bp) = cursor_b_proj {
            stage2_cases.push((
                "space B (no project) with Space B project cursor",
                243u8,
                json!({"space": shared_slug, "cursor": cur_bp, "limit": 1}),
                PortError::Domain(DomainError::validation(
                    ValidationReason::CursorScopeMismatch,
                )),
            ));
        }
        for (label, key_tag, req_args, expected_err) in stage2_cases {
            *cross_del.select_space_fault.lock().unwrap() = Some((
                shared_space_id.clone(),
                ValidationReason::BudgetExceeded,
                true,
            ));
            let caller_auth = case.run(PROPOSAL);
            let (cross_err, cross_egress) = *cross_reg
                .call_tool_with_egress_for_test(
                    McpInvocationContext {
                        account: AccountContext::new(caller_auth.clone(), budget()),
                        target: EgressTarget::InAppProvider {
                            provider: foreign_prov.resource.id.clone(),
                            model: foreign_prov.model.clone(),
                            primary_project: None,
                        },
                        request_key: scoped_key(15, key_tag),
                    },
                    "list_abilities",
                    req_args,
                )
                .await
                .err()
                .unwrap_or_else(|| panic!("{label}: must fail closed"));
            assert_eq!(
                cross_err, expected_err,
                "{label}: expected {expected_err:?}, got {cross_err:?}"
            );
            assert!(
                cross_egress.is_empty(),
                "{label}: incompatible Stage 2 cursor must emit zero egress: {cross_egress:?}"
            );
            assert!(
                !caller_auth.taint().has_external_read(),
                "{label}: incompatible Stage 2 cursor must leave caller taint clean"
            );
            assert!(
                cross_del.select_space_fault.lock().unwrap().is_some(),
                "{label}: Stage 2 rejection must occur BEFORE confining Space B (select_provider must not run on B)"
            );
            *cross_del.select_space_fault.lock().unwrap() = None;
        }

        // 6c. Cold `Instance` Space `BudgetExceeded` on `list_abilities(scope=instance)`
        //     (`build_ability_scan_plan`) and bare NoteId `get_ability`
        //     (`parse_explicit_identity_scoped`) must route through
        //     `resolve_ability_space_by_id` and record `skill_spaces(Instance)`.
        let inst_space_id = case
            .scope
            .auth()
            .instance_space()
            .expect("fixture must have Instance Space")
            .clone();
        for (tool, args, key_byte, label) in [
            (
                "list_abilities",
                json!({"scope": "instance"}),
                229u8,
                "list_abilities(scope=instance)",
            ),
            (
                "get_ability",
                json!({"ref": scoped_note(15, 61)}),
                230u8,
                "get_ability(bare NoteId)",
            ),
        ] {
            let inst_calls = Arc::new(AtomicUsize::new(0));
            let inst_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cold_inst_reg = make_settlement_reg(
                fixture,
                Arc::new(ControlPlane::new(foreign_prov.provider.clone())),
                super::boundary_invariants::settlement_catalog(
                    fixture,
                    SettlementFault::SpaceBudgetOnCall {
                        space: inst_space_id.clone(),
                        target_call: 0,
                        calls: inst_calls,
                        fired: inst_fired.clone(),
                    },
                ),
            );
            let (inst_err, inst_egress) = *cold_inst_reg
                .call_tool_with_egress_for_test(
                    McpInvocationContext {
                        account: AccountContext::new(case.run(PROPOSAL), budget()),
                        target: EgressTarget::InAppProvider {
                            provider: foreign_prov.resource.id.clone(),
                            model: foreign_prov.model.clone(),
                            primary_project: None,
                        },
                        request_key: scoped_key(15, key_byte),
                    },
                    tool,
                    args,
                )
                .await
                .err()
                .expect("cold Instance SpaceBudget must fail");
            assert!(
                inst_fired.load(Ordering::SeqCst),
                "{label}: fault must fire"
            );
            assert_eq!(
                inst_err,
                PortError::Domain(DomainError::validation(ValidationReason::BudgetExceeded)),
                "{label}: expected BudgetExceeded, got {inst_err:?}"
            );
            assert!(
                inst_egress.skill_spaces.contains(&inst_space_id),
                "{label}: cold Instance BudgetExceeded must witness Instance Space in skill_spaces: {inst_egress:?}"
            );
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn create_replay_and_conflict_regressions(
    case: &Case<'_>,
    peer: &FolderRef,
    work_handle: &str,
) {
    let fixture = case.fixture;
    // 7. `create.rs`:
    //    (7a) Late purge of a trashed replay target INSIDE created-note metadata
    //         read (`pause_note_metadata_for(created_note_id)` — strictly AFTER
    //         `verify_committed_create_targets` and right before `result()`'s
    //         final trashed-target check) must fail closed with `ResourceNotFound`.
    {
        let late_trashed = scoped_note(15, 70);
        case.note(
            peer,
            late_trashed.clone(),
            "late-tr-target",
            DocClass::UserDoc,
        )
        .await;
        let late_args = json!({
            "project": work_handle,
            "title": "Late Trashed Target Replay",
            "body": "Body",
            "links": [{"relation": "references", "to": late_trashed}]
        });
        let first_key = scoped_key(15, 215);
        let first_ctx = McpInvocationContext {
            account: AccountContext::new(case.run(PROPOSAL), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: first_key.clone(),
        };
        let initial_created = case
            .local
            .registry
            .call_tool_with_egress_for_test(first_ctx.clone(), "create_note", late_args.clone())
            .await
            .expect("initial create_note with live link target must succeed");
        let created_note_id = NoteId::parse_v1(
            initial_created.structured_content["noteId"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let mut trash_t = mutation(
            &case.scope,
            DeleteNote {
                note: late_trashed.clone(),
                disposition: DeleteDisposition::Trash,
            },
        );
        trash_t.identity.key = scoped_key(15, 216);
        fixture
            .canonical
            .delete_note(case.scope.clone(), trash_t)
            .await
            .unwrap();

        let (entered, resume) = fixture.projections.pause_note_metadata_for(created_note_id);
        let replay_fut =
            case.local
                .registry
                .call_tool_with_egress_for_test(first_ctx, "create_note", late_args);
        let (replay_res, ()) = tokio::join!(replay_fut, async {
            tokio::time::timeout(budget().remaining, entered)
                .await
                .unwrap()
                .unwrap();
            let mut purge_t = mutation(
                &case.scope,
                DeleteNote {
                    note: late_trashed.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            );
            purge_t.identity.key = scoped_key(15, 217);
            fixture
                .canonical
                .delete_note(case.scope.clone(), purge_t)
                .await
                .unwrap();
            resume.send(()).unwrap();
        });
        let (late_err, late_egress) = *replay_res
            .err()
            .expect("create_note replay whose trashed target is purged during receipt metadata read must fail closed");
        assert_eq!(
            late_err,
            PortError::Domain(DomainError::ResourceNotFound),
            "late-purged trashed replay target must fail ResourceNotFound, got {late_err:?}"
        );
        assert!(late_egress.is_empty());

        // (7b) `create_note` PathConflict with two targets [A, B] where B is
        //      deleted after write failure while A remains live must return
        //      `ResourceNotFound` AND preserve A's confirmed egress witness
        //      (while stripping B).
        let target_a = scoped_note(15, 71);
        let target_b = scoped_note(15, 72);
        case.note(peer, target_a.clone(), "conflict-tgt-a", DocClass::UserDoc)
            .await;
        case.note(peer, target_b.clone(), "conflict-tgt-b", DocClass::UserDoc)
            .await;
        let _ = case
            .local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: case.local.resource.id.clone(),
                        model: case.local.model.clone(),
                        primary_project: None,
                    },
                    request_key: scoped_key(15, 231),
                },
                "create_note",
                json!({
                    "project": work_handle,
                    "title": "Existing Conflict Slug",
                    "fileName": "existing-conflict-slug",
                    "body": "Initial"
                }),
            )
            .await
            .expect("seed existing slug for PathConflict test");
        let (entered_pc, resume_pc) = fixture.projections.pause_before_note_write();
        let pc_fut = case.local.registry.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(PROPOSAL), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(15, 232),
            },
            "create_note",
            json!({
                "project": work_handle,
                "title": "Existing Conflict Slug",
                "fileName": "existing-conflict-slug",
                "body": "Duplicate",
                "links": [
                    {"relation": "references", "to": target_a},
                    {"relation": "references", "to": target_b}
                ]
            }),
        );
        let (pc_res, ()) = tokio::join!(pc_fut, async {
            tokio::time::timeout(budget().remaining, entered_pc)
                .await
                .unwrap()
                .unwrap();
            for (disp, k) in [
                (DeleteDisposition::Trash, 233u8),
                (DeleteDisposition::Purge, 234u8),
            ] {
                let mut del_b = mutation(
                    &case.scope,
                    DeleteNote {
                        note: target_b.clone(),
                        disposition: disp,
                    },
                );
                del_b.identity.key = scoped_key(15, k);
                fixture
                    .canonical
                    .delete_note(case.scope.clone(), del_b)
                    .await
                    .unwrap();
            }
            resume_pc.send(()).unwrap();
        });
        let (pc_err, pc_egress) = *pc_res
            .err()
            .expect("PathConflict with deleted target B must fail ResourceNotFound");
        assert_eq!(pc_err, PortError::Domain(DomainError::ResourceNotFound));
        assert!(
            pc_egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == target_a),
            "confirmed live target A must be preserved when B disappears on PathConflict: {pc_egress:?}"
        );
        assert!(
            !pc_egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == target_b),
            "deleted target B must be stripped from egress: {pc_egress:?}"
        );

        // (7c) `create_notes` (`create_draft`) failed-item with a trashed replay
        //      target: after `prepare_links_journaled` records the trashed target
        //      and `execute` fails with `SpaceReadOnly` (folder locked), a
        //      subsequent `Purge` of the trashed target before batch settlement
        //      must collapse that item's error from `space_read_only` to
        //      `resource_not_found`.
        let batch_tr = scoped_note(15, 73);
        case.note(peer, batch_tr.clone(), "batch-tr-tgt", DocClass::UserDoc)
            .await;
        let batch_tr_args = json!({
            "project": work_handle,
            "notes": [
                {
                    "title": "Batch Trashed Item",
                    "body": "Body",
                    "links": [{"relation": "references", "to": batch_tr}]
                }
            ]
        });
        let batch_tr_key = scoped_key(15, 236);
        let batch_tr_ctx = McpInvocationContext {
            account: AccountContext::new(case.run(PROPOSAL), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: batch_tr_key,
        };
        let work_folder_ref = case.folder("work").await;
        // First call commits cleanly so `create_link_targets` (referencing `batch_tr`)
        // is durably journaled for replay.
        let first_batch_out = case
            .local
            .registry
            .call_tool_with_egress_for_test(
                batch_tr_ctx.clone(),
                "create_notes",
                batch_tr_args.clone(),
            )
            .await
            .expect("initial create_notes must succeed");
        assert_eq!(
            first_batch_out.structured_content["results"][0]["ok"],
            json!(true)
        );
        // Trash `batch_tr` so the retry records a trashed replay target in `create_draft`,
        // then pause right before `create_note_at`, lock `work` (triggering `SpaceReadOnly`
        // during canonical replay authorization) AND purge `batch_tr` before batch settlement.
        let mut trash_bt = mutation(
            &case.scope,
            DeleteNote {
                note: batch_tr.clone(),
                disposition: DeleteDisposition::Trash,
            },
        );
        trash_bt.identity.key = scoped_key(15, 237);
        fixture
            .canonical
            .delete_note(case.scope.clone(), trash_bt)
            .await
            .unwrap();
        let (entered_tr_purge, resume_tr_purge) = fixture.projections.pause_before_note_write();
        let retry_batch_fut = case.local.registry.call_tool_with_egress_for_test(
            batch_tr_ctx,
            "create_notes",
            batch_tr_args,
        );
        let (retry_batch_res, ()) = tokio::join!(retry_batch_fut, async {
            tokio::time::timeout(budget().remaining, entered_tr_purge)
                .await
                .unwrap()
                .unwrap();
            case.set_lock(&work_folder_ref, true).await;
            let mut purge_bt = mutation(
                &case.scope,
                DeleteNote {
                    note: batch_tr.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            );
            purge_bt.identity.key = scoped_key(15, 238);
            fixture
                .canonical
                .delete_note(case.scope.clone(), purge_bt)
                .await
                .unwrap();
            resume_tr_purge.send(()).unwrap();
        });
        case.set_lock(&work_folder_ref, false).await;
        let retry_batch_out =
            retry_batch_res.expect("retry create_notes returns structured result");
        assert_eq!(
            retry_batch_out.structured_content["results"][0]["ok"],
            json!(false)
        );
        assert_eq!(
            retry_batch_out.structured_content["results"][0]["error"],
            json!("resource_not_found"),
            "purged trashed replay target in failed create_notes draft must collapse space_read_only to resource_not_found: {:?}",
            retry_batch_out.structured_content
        );

        // (7d) `create_notes` PathConflict with two link targets [A, B] where B
        //      is purged after write failure while A remains live must emit
        //      `resource_not_found` for that item AND preserve A's confirmed
        //      egress witness (while stripping B).
        let bn_a = scoped_note(15, 78);
        let bn_b = scoped_note(15, 79);
        case.note(peer, bn_a.clone(), "bn-pc-tgt-a", DocClass::UserDoc)
            .await;
        case.note(peer, bn_b.clone(), "bn-pc-tgt-b", DocClass::UserDoc)
            .await;
        let (entered_bn, resume_bn) = fixture.projections.pause_before_note_write();
        let bn_fut = case.local.registry.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(PROPOSAL), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(15, 244),
            },
            "create_notes",
            json!({
                "project": work_handle,
                "notes": [{
                    "title": "Existing Conflict Slug",
                    "fileName": "existing-conflict-slug",
                    "body": "Batch Duplicate",
                    "links": [
                        {"relation": "references", "to": bn_a},
                        {"relation": "references", "to": bn_b}
                    ]
                }]
            }),
        );
        let (bn_res, ()) = tokio::join!(bn_fut, async {
            tokio::time::timeout(budget().remaining, entered_bn)
                .await
                .unwrap()
                .unwrap();
            for (disp, k) in [
                (DeleteDisposition::Trash, 245u8),
                (DeleteDisposition::Purge, 246u8),
            ] {
                let mut del_b = mutation(
                    &case.scope,
                    DeleteNote {
                        note: bn_b.clone(),
                        disposition: disp,
                    },
                );
                del_b.identity.key = scoped_key(15, k);
                fixture
                    .canonical
                    .delete_note(case.scope.clone(), del_b)
                    .await
                    .unwrap();
            }
            resume_bn.send(()).unwrap();
        });
        let bn_out = bn_res.expect("create_notes PathConflict item returns structured result");
        assert_eq!(bn_out.structured_content["results"][0]["ok"], json!(false));
        assert_eq!(
            bn_out.structured_content["results"][0]["error"],
            json!("resource_not_found")
        );
        assert!(
            bn_out
                .egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == bn_a),
            "create_notes PathConflict must preserve surviving live target A when B is purged: {:?}",
            bn_out.egress
        );
        assert!(
            !bn_out
                .egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == bn_b),
            "create_notes PathConflict must strip purged target B: {:?}",
            bn_out.egress
        );

        // (7e) Late purge of trashed replay target T INSIDE `verify_egress_batch_fresh`
        //      while active sibling target A is being re-read: `verify_egress_batch_fresh`
        //      must include `TrashedNote(T)` in its retry cut and fail closed.
        let live_sib_a = scoped_note(15, 80);
        let late_sib_t = scoped_note(15, 81);
        case.note(peer, live_sib_a.clone(), "sib-live-a", DocClass::UserDoc)
            .await;
        case.note(peer, late_sib_t.clone(), "sib-tr-t", DocClass::UserDoc)
            .await;
        let sib_args = json!({
            "project": work_handle,
            "title": "Sibling Active And Trashed",
            "body": "Body",
            "links": [
                {"relation": "references", "to": live_sib_a},
                {"relation": "references", "to": late_sib_t}
            ]
        });
        let sib_ctx = McpInvocationContext {
            account: AccountContext::new(case.run(PROPOSAL), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(15, 247),
        };
        let sib_created = case
            .local
            .registry
            .call_tool_with_egress_for_test(sib_ctx.clone(), "create_note", sib_args.clone())
            .await
            .expect("initial create_note with [A, T] must succeed");
        let sib_created_id =
            NoteId::parse_v1(sib_created.structured_content["noteId"].as_str().unwrap()).unwrap();
        let mut trash_sib_t = mutation(
            &case.scope,
            DeleteNote {
                note: late_sib_t.clone(),
                disposition: DeleteDisposition::Trash,
            },
        );
        trash_sib_t.identity.key = scoped_key(15, 248);
        fixture
            .canonical
            .delete_note(case.scope.clone(), trash_sib_t)
            .await
            .unwrap();
        // Pause on `read_confined_note_receipt` (`Exact`), arm `pause_note_metadata_batch`
        // for the immediately following `verify_egress_batch_fresh` batch fetch, then
        // purge `T` inside `verify_egress_batch_fresh` before its post-read check!
        let (entered_exact, resume_exact) =
            fixture.projections.pause_note_metadata_for(sib_created_id);
        let sib_fut =
            case.local
                .registry
                .call_tool_with_egress_for_test(sib_ctx, "create_note", sib_args);
        let (sib_res, ()) = tokio::join!(sib_fut, async {
            tokio::time::timeout(budget().remaining, entered_exact)
                .await
                .unwrap()
                .unwrap();
            let (entered_fresh_batch, resume_fresh_batch) =
                fixture.projections.pause_note_metadata_batch();
            resume_exact.send(()).unwrap();
            tokio::time::timeout(budget().remaining, entered_fresh_batch)
                .await
                .unwrap()
                .unwrap();
            let mut purge_sib_t = mutation(
                &case.scope,
                DeleteNote {
                    note: late_sib_t.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            );
            purge_sib_t.identity.key = scoped_key(15, 249);
            fixture
                .canonical
                .delete_note(case.scope.clone(), purge_sib_t)
                .await
                .unwrap();
            resume_fresh_batch.send(()).unwrap();
        });
        let (sib_err, sib_egress) = *sib_res
            .err()
            .expect("purging trashed target T inside verify_egress_batch_fresh must fail closed");
        assert_eq!(sib_err, PortError::Domain(DomainError::ResourceNotFound));
        assert!(sib_egress.is_empty());

        // (7f) `call_tool` must reject a legacy non-v1 `CommandKey` on entry.
        let legacy_key_err = *case
            .local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(case.run(PROPOSAL), budget()),
                    target: EgressTarget::InAppProvider {
                        provider: case.local.resource.id.clone(),
                        model: case.local.model.clone(),
                        primary_project: None,
                    },
                    request_key: CommandKey::parse("abcdefghijkl").unwrap(),
                },
                "get_my_projects",
                json!({}),
            )
            .await
            .err()
            .expect("legacy non-v1 CommandKey must be rejected by call_tool");
        assert!(
            matches!(
                legacy_key_err.0,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidId
            ),
            "expected InvalidId for legacy CommandKey on call_tool, got {:?}",
            legacy_key_err.0
        );
    }
}

#[allow(clippy::too_many_lines)]
async fn link_narrowing_and_hidden_source_regressions(case: &Case<'_>, peer: &FolderRef) {
    let fixture = case.fixture;
    // 8. `links.rs` `link_many` and single `link` across distinct projects (`work` -> `peer`):
    //    when source `S` in `work` disappears AND provider access narrows to `peer`
    //    (target `T`'s project) at the write fence, BOTH `link_many` and single `link`
    //    must preserve `T`'s confirmed live witness and clear folder witnesses.
    {
        let work_folder = case.folder("work").await;
        let lm_src = scoped_note(15, 75);
        let lm_dst = scoped_note(15, 76);
        case.note(
            &work_folder,
            lm_src.clone(),
            "lm-hidden-src",
            DocClass::UserDoc,
        )
        .await;
        case.note(peer, lm_dst.clone(), "lm-live-dst", DocClass::UserDoc)
            .await;
        let (po_reg, po_flip) = registry_with_project_only_flip(fixture, &case.local, peer.clone());
        let (entered, resume) = fixture.projections.pause_before_note_write();
        let lm_ctx = McpInvocationContext {
            account: AccountContext::new(case.run(PROPOSAL), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: scoped_key(15, 220),
        };
        let lm_fut = po_reg.call_tool_with_egress_for_test(
            lm_ctx,
            "link_many",
            json!({"links": [{"from": lm_src, "relation": "references", "to": lm_dst}]}),
        );
        let (lm_res, ()) = tokio::join!(lm_fut, async {
            tokio::time::timeout(budget().remaining, entered)
                .await
                .unwrap()
                .unwrap();
            for (disp, k) in [
                (DeleteDisposition::Trash, 221u8),
                (DeleteDisposition::Purge, 222u8),
            ] {
                let mut del_src = mutation(
                    &case.scope,
                    DeleteNote {
                        note: lm_src.clone(),
                        disposition: disp,
                    },
                );
                del_src.identity.key = scoped_key(15, k);
                fixture
                    .canonical
                    .delete_note(case.scope.clone(), del_src)
                    .await
                    .unwrap();
            }
            po_flip.store(true, Ordering::SeqCst);
            resume.send(()).unwrap();
        });
        let lm_out =
            lm_res.expect("link_many with per-item hidden source returns structured result");
        assert_eq!(lm_out.structured_content["results"][0]["ok"], json!(false));
        assert_eq!(
            lm_out.structured_content["results"][0]["error"],
            json!("resource_not_found")
        );
        assert!(
            lm_out
                .egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == lm_dst),
            "link_many cross-project hidden source + peer narrowing must preserve confirmed live target witness: {:?}",
            lm_out.egress
        );
        assert!(
            lm_out.egress.folders.is_empty(),
            "link_many hidden source must clear folder witnesses: {:?}",
            lm_out.egress
        );

        // Single `link` write-fence narrowing to `peer` (target project) must
        // behave identically to `link_many` and preserve `T`'s confirmed witness.
        let single_src = scoped_note(15, 77);
        case.note(
            &work_folder,
            single_src.clone(),
            "single-narrow-src",
            DocClass::UserDoc,
        )
        .await;
        let (po_single_reg, po_single_flip, _, restrict_on_fence) =
            registry_with_fault_flips(fixture, &case.local, peer.clone());
        let (entered_s, resume_s) = fixture.projections.pause_note_metadata_for(lm_dst.clone());
        let single_fut = po_single_reg.call_tool_with_egress_for_test(
            McpInvocationContext {
                account: AccountContext::new(case.run(PROPOSAL), budget()),
                target: EgressTarget::InAppProvider {
                    provider: case.local.resource.id.clone(),
                    model: case.local.model.clone(),
                    primary_project: None,
                },
                request_key: scoped_key(15, 235),
            },
            "link",
            json!({"from": single_src, "relation": "references", "to": lm_dst}),
        );
        let (single_res, ()) = tokio::join!(single_fut, async {
            tokio::time::timeout(budget().remaining, entered_s)
                .await
                .unwrap()
                .unwrap();
            po_single_flip.store(true, Ordering::SeqCst);
            restrict_on_fence.store(true, Ordering::SeqCst);
            resume_s.send(()).unwrap();
        });
        let (single_err, single_egress) = *single_res.err().expect(
            "single link narrowed to target project at write fence must fail ResourceNotFound",
        );
        assert_eq!(single_err, PortError::Domain(DomainError::ResourceNotFound));
        assert!(
            single_egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == lm_dst),
            "single link narrowed to target project at write fence must preserve confirmed live target witness: {single_egress:?}"
        );

        // 8b. `link_many` replay (`fail_nth_link_many_not_committed(1)`) when
        //     the source note moves from `work` -> `peer` between attempt 1
        //     (journaling `link_many` plan) and attempt 2, with real
        //     `restrict_project_on_fence = true` narrowing to `peer` AND
        //     `fail_link_many_item_domain = AccessDenied` (`provider_hidden`
        //     must NOT be treated as `origin_only`).
        let rep_src = scoped_note(15, 82);
        let rep_dst = scoped_note(15, 83);
        case.note(
            &work_folder,
            rep_src.clone(),
            "lm-replay-move-src",
            DocClass::UserDoc,
        )
        .await;
        case.note(peer, rep_dst.clone(), "lm-replay-dst", DocClass::UserDoc)
            .await;
        let rep_args = json!({
            "links": [{"from": rep_src, "relation": "references", "to": rep_dst}]
        });
        let rep_key = scoped_key(15, 250);
        let rep_ctx = McpInvocationContext {
            account: AccountContext::new(case.run(PROPOSAL), budget()),
            target: EgressTarget::InAppProvider {
                provider: case.local.resource.id.clone(),
                model: case.local.model.clone(),
                primary_project: None,
            },
            request_key: rep_key,
        };
        fixture.projections.fail_nth_link_many_not_committed(1);
        let _ = case
            .local
            .registry
            .call_tool_with_egress_for_test(rep_ctx.clone(), "link_many", rep_args.clone())
            .await
            .err()
            .expect("attempt 1 must fail NotCommitted after journaling link_many plan");

        // Move `rep_src` from `work` to `peer` so live project != journaled project.
        let mut mv_src = mutation(
            &case.scope,
            notarium_core::ports::MoveNote {
                note: rep_src.clone(),
                parent: Some(peer.folder_id.clone()),
                slug: "lm-replay-move-src".into(),
            },
        );
        mv_src.identity.key = scoped_key(15, 251);
        fixture
            .canonical
            .move_note(case.scope.clone(), mv_src)
            .await
            .unwrap();

        let (po_rep_reg, po_rep_flip, _, rep_restrict_on_fence) =
            registry_with_fault_flips(fixture, &case.local, peer.clone());
        let (entered_rep, resume_rep) =
            fixture.projections.pause_note_metadata_for(rep_dst.clone());
        *fixture
            .projections
            .fail_link_many_item_domain
            .lock()
            .unwrap() = Some((0, DomainError::AccessDenied));
        let rep_fut = po_rep_reg.call_tool_with_egress_for_test(rep_ctx, "link_many", rep_args);
        let (rep_res, ()) = tokio::join!(rep_fut, async {
            tokio::time::timeout(budget().remaining, entered_rep)
                .await
                .unwrap()
                .unwrap();
            po_rep_flip.store(true, Ordering::SeqCst);
            rep_restrict_on_fence.store(true, Ordering::SeqCst);
            resume_rep.send(()).unwrap();
        });
        let rep_out = rep_res.expect("replayed link_many returns structured per-item result");
        assert_eq!(rep_out.structured_content["results"][0]["ok"], json!(false));
        assert_eq!(
            rep_out.structured_content["results"][0]["error"],
            json!("resource_not_found")
        );
        assert!(
            rep_out
                .egress
                .notes
                .iter()
                .any(|w| w.reference.note_id == rep_dst),
            "replayed link_many narrowed on write fence must preserve live target witness: {:?}",
            rep_out.egress
        );
        assert!(
            rep_out.egress.folders.is_empty(),
            "replayed link_many with AccessDenied (provider_hidden) item must not emit folder origin_only witness: {:?}",
            rep_out.egress
        );
        // Clear any unconsumed injected item fault if write fence narrowed before `link_many` call.
        *fixture
            .projections
            .fail_link_many_item_domain
            .lock()
            .unwrap() = None;

        // 9. `memory.rs` `memory_route` replay regressions:
        //    (9a) Revoked Space grant on replay must return `ResourceNotFound`
        //         (never `InvalidState`).
        //    (9b) Corrupted `mcp_dedup.safe_result` redirecting `work` -> `peer`
        //         on replay must fail closed with `InvalidState` and write
        //         NOTHING to `peer`'s memory note.
        let mem_work_handle = format!("{}/work", case.slug);
        let mem_args = json!({
            "project": mem_work_handle,
            "category": "route-bind",
            "observation": "Must never redirect to peer."
        });
        let mem_pat = fixture.pat(BearerScope::Write, false).await;
        let mem_key = scoped_key(15, 252);
        let first_mem = case
            .local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: mem_pat.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: mem_key.clone(),
                },
                "remember_about_project",
                mem_args.clone(),
            )
            .await
            .expect("initial remember_about_project must succeed");
        let work_mem_note = first_mem.structured_content["noteId"]
            .as_str()
            .unwrap()
            .to_owned();

        // (9a) Replay with Space grant removed -> ResourceNotFound (not InvalidState).
        let mut stripped_grants = mem_pat.auth().spaces().clone();
        stripped_grants.remove(&case.scope.scope().space_id);
        let no_space_auth = mem_pat.auth().for_pat(stripped_grants).unwrap();
        let (revoked_mem_err, _) = *case
            .local
            .registry
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: AccountContext::new(no_space_auth, budget()),
                    target: EgressTarget::ExternalMcp,
                    request_key: mem_key.clone(),
                },
                "remember_about_project",
                mem_args.clone(),
            )
            .await
            .err()
            .expect("replaying memory_route after Space grant revocation must fail");
        assert_eq!(
            revoked_mem_err,
            PortError::Domain(DomainError::ResourceNotFound),
            "revoked Space grant on memory_route replay must return ResourceNotFound (not InvalidState), got {revoked_mem_err:?}"
        );

        // (9b) Tamper `mcp_dedup.safe_result` to point `memory_route` at `peer`
        //      instead of `work`; replay with `args.project = work` MUST fail
        //      closed with `InvalidState` and leave `peer`'s memory note absent.
        let tampered_route = serde_json::json!({
            "scope": case.scope.scope(),
            "target": { "Project": { "folder": peer } }
        })
        .to_string();
        let tamper_del = Arc::new(DelegatingControl::new(Arc::new(ControlPlane::new(
            case.local.provider.clone(),
        ))));
        *tamper_del.override_mcp_dedup_safe_result.lock().unwrap() = Some(tampered_route);
        let tamper_reg =
            make_settlement_reg(fixture, tamper_del, Arc::new(fixture.canonical.clone()));
        let (redirect_err, _) = *tamper_reg
            .call_tool_with_egress_for_test(
                McpInvocationContext {
                    account: mem_pat.clone(),
                    target: EgressTarget::ExternalMcp,
                    request_key: mem_key,
                },
                "remember_about_project",
                mem_args,
            )
            .await
            .err()
            .expect("tampered memory_route redirecting work -> peer must fail closed");
        assert!(
            matches!(
                redirect_err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::InvalidState
            ),
            "expected InvalidState on tampered memory_route redirect, got {redirect_err:?}"
        );
        // Confirm `peer` still has no memory note for category `route-bind`.
        let peer_mem_snap = fixture
            .canonical
            .inspect_memory_target(
                mem_pat,
                notarium_core::ports::MemoryTarget::Project {
                    folder: peer.clone(),
                },
                "route-bind".into(),
            )
            .await
            .unwrap();
        assert_ne!(
            peer_mem_snap.resolved.note.note_id.as_str(),
            work_mem_note.as_str()
        );
        assert!(
            peer_mem_snap.revision.is_none(),
            "tampered memory_route redirect must NOT have written any memory revision into peer: {peer_mem_snap:?}"
        );
    }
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
        let (po_registry, po_flip) =
            registry_with_project_only_flip(fixture, local, project.clone());
        let rename = |pin: Option<&FolderRef>| {
            local.registry.call_tool_with_egress_for_test(
                consent_request(local, auth.clone(), 1, pin),
                "rename_project",
                json!({"project":format!("{slug}/team-docs"),"slug":"docs"}),
            )
        };
        let wide_req = |key: u8| consent_request(local, auth.clone(), key, None);
        let mut writes = Vec::new();
        let mut folder_writes = Vec::new();
        let mut unchanged_pending = None;
        let mut batch_mixed_pending = None;
        let mut pos_same_project_pending = None;
        if project == &tree.docs {
            let renamed = rename(None).await.unwrap();
            assert_eq!(renamed.structured_content["outcome"], "applied");
            // Seed a committed create_note, move_note, and FolderOperation::Unchanged rename_folder
            // with Space-wide prefix probes for pure-replay tests.
            let create_replay_args = json!({
                "project": format!("{slug}/docs"),
                "path": "Team/Docs/Sub",
                "fileName": "replay-draft",
                "title": "ReplayDraft",
                "body": "Text",
            });
            let created_replay = po_registry
                .call_tool_with_egress_for_test(
                    wide_req(72),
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
            po_registry
                .call_tool_with_egress_for_test(wide_req(73), "move_note", move_replay_args.clone())
                .await
                .unwrap();
            fixture
                .canonical
                .ensure_folder_path(
                    ctx.clone(),
                    mutation(
                        ctx,
                        EnsureFolderPath {
                            base: Some(project.folder_id.clone()),
                            path: "UnchangedDir".into(),
                        },
                    ),
                )
                .await
                .unwrap();
            let unchanged_args = json!({
                "project": format!("{slug}/docs"),
                "folder": "Team/Docs/UnchangedDir",
                "name": "UnchangedDir",
            });
            let unchanged_seed = po_registry
                .call_tool_with_egress_for_test(
                    wide_req(75),
                    "rename_folder",
                    unchanged_args.clone(),
                )
                .await
                .unwrap();
            assert_eq!(unchanged_seed.structured_content["outcome"], "unchanged");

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
            // Pause settled `FolderOperation::Unchanged` replay during pre-write `snapshot_by_id`
            // (after `pre_write` passes `authorize_space_wide_project_folder_op` and witnesses
            // `space_metadata`) so `replay_folder_unchanged` hits `confine_post_write` + rollback.
            let mut unchanged_call = Box::pin(po_registry.call_tool_with_egress_for_test(
                wide_req(75),
                "rename_folder",
                unchanged_args,
            ));
            let (entered_u, resume_u) = fixture.projections.pause_folder_lookup();
            tokio::select! {
                res = &mut unchanged_call => panic!("unchanged rename_folder replay ended before pause: {:?}", res.err()),
                ready = tokio::time::timeout(budget().remaining, entered_u) => {
                    ready.unwrap().unwrap();
                }
            }
            unchanged_pending = Some((resume_u, unchanged_call));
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
            let request = wide_req(key);
            let mut pending =
                Box::pin(po_registry.call_tool_with_egress_for_test(request, tool, args));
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
            // Same-project positive control (no Space-wide prefix probe) must survive narrowing.
            let mut pos_pending = Box::pin(po_registry.call_tool_with_egress_for_test(
                wide_req(76),
                "create_note",
                json!({
                    "project": format!("{slug}/docs"),
                    "title": "SameProjectOk",
                    "body": "Text",
                }),
            ));
            let (entered_pos, resume_pos) = fixture.projections.pause_after_note_write();
            tokio::select! {
                result = &mut pos_pending => panic!("positive control did not pause: {:?}", result.err()),
                ready = tokio::time::timeout(budget().remaining, entered_pos) => {
                    ready.unwrap().unwrap();
                }
            }
            pos_same_project_pending = Some((resume_pos, pos_pending));

            // Item 0 commits cleanly in docs; item 1 probes Space-wide prefix and hits PathConflict.
            let mut batch_pending = Box::pin(po_registry.call_tool_with_egress_for_test(
                wide_req(74),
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
            let request = wide_req(key);
            let mut pending =
                Box::pin(po_registry.call_tool_with_egress_for_test(request, tool, args));
            let (entered, resume) = fixture.projections.pause_after_folder_write();
            tokio::select! {
                result = &mut pending => panic!("{tool} returned before folder writer paused: {:?}", result.err()),
                ready = tokio::time::timeout(budget().remaining, entered) => {
                    ready.unwrap().unwrap();
                }
            }
            paused.push((tool, committed, resume, pending));
        }
        // For `tree.docs` (nested project, Space-wide prefix probes), flip mid-call
        // `ProviderSelection { project_only: Some(docs) }` first so `confine_post_write_scope`
        // succeeds with `project_only` while Space-wide probes fail closed and same-project
        // operations succeed. For `tree.team` (direct child of root, no Space ancestor probe),
        // revoke the Space attachment directly via ControlPlane before resuming.
        let mut wide = Some(wide);
        let use_project_only_flip = project == &tree.docs;
        if use_project_only_flip {
            po_flip.store(true, Ordering::SeqCst);
        } else {
            let wide = wide.take().unwrap();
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
        }

        if let Some((resume_pos, pos_pending)) = pos_same_project_pending {
            resume_pos.send(()).unwrap();
            let ok = pos_pending
                .await
                .expect("same-project create_note must succeed under live project_only narrowing");
            assert_eq!(ok.structured_content["outcome"], "created");
            assert!(ok.egress.space_metadata.is_empty());
        }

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
        if let Some((resume_u, unchanged_call)) = unchanged_pending {
            resume_u.send(()).unwrap();
            let (err, egress) = *unchanged_call
                .await
                .err()
                .expect("settled Unchanged rename_folder with Space probe must fail closed");
            assert_eq!(err, PortError::Domain(DomainError::ResourceNotFound));
            assert!(
                egress.is_empty(),
                "settled Unchanged rename_folder must roll back pre-write space_metadata: {egress:?}"
            );
        }
        if let Some((resume_1, batch_pending)) = batch_mixed_pending {
            resume_1.send(()).unwrap();
            // Item 0 stays within `docs` and survives live `project_only = Some(docs)`;
            // item 1 probed Space-wide prefix, so it collapses to `resource_not_found`
            // and its `space_metadata` witness is dropped.
            let batch_res = batch_pending.await.expect(
                "same-project item 0 in mixed batch must succeed under live project_only narrowing",
            );
            assert_eq!(batch_res.structured_content["results"][0]["ok"], true);
            assert_eq!(
                batch_res.structured_content["results"][1],
                json!({"index": 1, "ok": false, "error": "resource_not_found"})
            );
            assert!(
                !batch_res.egress.space_metadata.contains(&space),
                "narrowed mixed batch must drop item 1's space_metadata witness: {:?}",
                batch_res.egress
            );
        }
        if let Some(wide) = wide {
            // Also apply the real ControlPlane transition (revoke Space, approve Project).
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
        }
        let narrowed_sel = local
            .provider
            .select_provider(
                ctx.clone(),
                SelectProvider {
                    project: Some(project.clone()),
                    kind: PreferenceModelKind::Completion,
                    resource: Some(local.resource.id.clone()),
                    model: Some(local.model.clone()),
                },
            )
            .await
            .unwrap();
        assert_eq!(narrowed_sel.project_only.as_ref(), Some(project));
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
