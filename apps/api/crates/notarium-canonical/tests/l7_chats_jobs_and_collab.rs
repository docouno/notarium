#![forbid(unsafe_code)]

#[path = "l7_chats_jobs_and_collab/agent_turns.rs"]
mod agent_turns;
#[path = "l7_chats_jobs_and_collab/archive_commit.rs"]
mod archive_commit;
#[path = "l7_chats_jobs_and_collab/authority.rs"]
mod authority;
#[path = "l7_chats_jobs_and_collab/pg_read_cancellation.rs"]
mod pg_read_cancellation;
#[path = "l7_chats_jobs_and_collab/project_egress.rs"]
mod project_egress;
#[path = "l7_chats_jobs_and_collab/projection_refs.rs"]
mod projection_refs;
#[path = "l7_chats_jobs_and_collab/retirement.rs"]
mod retirement;
#[path = "l7_chats_jobs_and_collab/room_wal.rs"]
mod room_wal;
mod support;
use crate::support::RawDbInspector;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use notarium_canonical::{
    AppendCollabUpdate, CanonicalConfig, CanonicalRuntime, CanonicalStore, CheckpointCollabSession,
    CloseCollabSession, CollabCarrierSettlement, CollabRoomState, CreateFolderSpec,
    CreateSpaceSpec, JobCompletionOutcome, OpenCollabSession, RoomFenceTable, S3BucketModePolicy,
    blobs::{
        TerminalMarkerMeta,
        s3::{ReqwestS3Transport, S3RawRequest, S3RawResponse, S3Transport, admin_ensure_bucket},
    },
};
use notarium_core::{
    DomainError,
    auth::{ChatAudience, EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{
        AgentRunId, ArtifactId, ChatThreadId, CommandKey, ContentDigest, GrantId, JobId,
        LeaseEpoch, NoteId, PendingInputId, PrincipalId, RequestId, SpaceSeq, ThreadEntrySeq,
    },
    model::{HistoryScope, NoteRef},
    patch::CarrierEditOrigin,
    ports::{
        AppendChat, CallBudget, CancelJob, Cancellation, ChangeKind, ChangeRead, ChangeReadResult,
        ChatBody, ChatEntryKind, ChatInputBody, ChatPort, ChatRead, ChatRunRequest, ChatThreadKind,
        ClaimChatRun, ClaimChatRunOutcome, ConsumePending, ConsumedPending, ContentJobKind,
        ContentJobPort, CreateChat, CreateNote, DeleteDisposition, DeleteNote, DismissPending,
        EditNote, EntityId, FilenamePin, FinishChatRunOutcome, ForkChat, GetNote,
        InterceptedMutation, InterceptionResult, JobQuery, JobState, LiveCollabInterceptor,
        Mutation, NoteWritePort, PageLimit, PortFuture, Preconditions, RedactChatEntry,
        RollbackReservation, ServiceAuthority, ServicePurpose, SpaceContext, SubmitUserChatInput,
        SubmitUserChatOutcome,
    },
    query::ReadRequest,
    receipt::{CausalBasis, ChangeCursor, CommandIdentity, ReceiptSet},
    span::ByteSpan,
};
use notarium_syntax::{frontmatter, patch};

use crate::support::{
    StorageTestFixtures, TempDataRoot, assert_validation_err, random_bytes_16, sample_folder_id,
    sample_incarnation, sample_installation_id, sample_note_id, sample_principal_id, sample_run_id,
    sample_space_id,
};

fn make_budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes(random_bytes_16()),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(60),
    }
}

fn owner_ctx(scope: &HistoryScope, principal: PrincipalId) -> SpaceContext {
    let grant = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let verified = VerifiedHuman::attest(
        principal,
        GrantId::from_bytes([8u8; 16]),
        BTreeMap::from([(scope.space_id.clone(), grant)]),
        true,
    );
    SpaceContext::new(
        EngineAuthContext::for_human(verified),
        scope.clone(),
        make_budget(),
    )
    .expect("owner SpaceContext")
}

async fn claim_run(
    store: &CanonicalStore,
    ctx: SpaceContext,
    audience: ChatAudience,
    thread: &ChatThreadId,
    run: &AgentRunId,
    leaf: ThreadEntrySeq,
) -> SpaceContext {
    let agent = ctx
        .auth()
        .for_agent_run(
            run.clone(),
            ctx.scope().space_id.clone(),
            audience,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    let agent_ctx = SpaceContext::new(agent, ctx.scope().clone(), make_budget()).unwrap();
    assert_eq!(
        store
            .claim_active_run(
                agent_ctx.clone(),
                ClaimChatRun {
                    thread: thread.clone(),
                    run: run.clone(),
                    expected_leaf: leaf,
                    previous_run: None,
                }
            )
            .await
            .unwrap(),
        ClaimChatRunOutcome::Claimed,
    );
    agent_ctx
}

async fn append_as_run(
    store: &CanonicalStore,
    ctx: SpaceContext,
    audience: ChatAudience,
    request: Mutation<AppendChat>,
) -> (
    notarium_core::ports::Committed<notarium_core::ports::ChatEntry>,
    SpaceContext,
) {
    let run = AgentRunId::from_bytes(random_bytes_16());
    let thread = request.input.thread.clone();
    let parent = request.input.parent;
    let agent = claim_run(store, ctx, audience, &thread, &run, parent).await;
    let committed = store.append_chat(agent.clone(), request).await.unwrap();
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                agent.clone(),
                ChatRunRequest {
                    thread,
                    expected_run: run,
                },
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared
    );
    (committed, agent)
}

fn next_mutation<T>(scope: &HistoryScope, actor: &PrincipalId, input: T) -> Mutation<T> {
    Mutation {
        identity: CommandIdentity {
            scope: scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes(random_bytes_16()),
            hash: ContentDigest::from_bytes(*blake3::hash(&random_bytes_16()).as_bytes()),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

fn sample_thread_id(seed: u8) -> ChatThreadId {
    ChatThreadId::from_bytes([seed; 16])
}

struct TestCollabInterceptor {
    fences: Arc<RoomFenceTable>,
    open_race_after_reserve: AtomicBool,
    concurrent_rev_bump_after_reserve: AtomicBool,
    override_next_reservation:
        std::sync::Mutex<Option<notarium_core::ports::ClosedRoomReservation>>,
    race_actor: PrincipalId,
    store_slot: std::sync::OnceLock<CanonicalStore>,
}

impl TestCollabInterceptor {
    fn new(fences: Arc<RoomFenceTable>, race_actor: PrincipalId) -> Self {
        Self {
            fences,
            open_race_after_reserve: AtomicBool::new(false),
            concurrent_rev_bump_after_reserve: AtomicBool::new(false),
            override_next_reservation: std::sync::Mutex::new(None),
            race_actor,
            store_slot: std::sync::OnceLock::new(),
        }
    }
}

impl LiveCollabInterceptor for TestCollabInterceptor {
    fn intercept(&self, request: InterceptedMutation) -> PortFuture<'_, InterceptionResult> {
        Box::pin(async move {
            if let Some(res) = self
                .override_next_reservation
                .lock()
                .expect("override reservation mutex")
                .take()
            {
                return Ok(InterceptionResult::ClosedRoomReservation(res));
            }
            let note = match &request.payload {
                notarium_core::ports::InterceptedPayload::EditNote { note, .. } => note.clone(),
                notarium_core::ports::InterceptedPayload::MoveBoardCard { card, .. } => {
                    card.note.clone()
                }
                notarium_core::ports::InterceptedPayload::ExternalObservation {
                    observation,
                    ..
                } => observation.note.clone(),
            };
            let scope = request.context.scope().clone();
            match self
                .fences
                .reserve_rollback(&scope, &note, request.identity.clone())
                .await?
            {
                RollbackReservation::SkippedRoomActive => Err(PortError::Domain(
                    DomainError::validation(ValidationReason::InvalidState),
                )),
                RollbackReservation::Closed(res) => {
                    if self.open_race_after_reserve.swap(false, Ordering::SeqCst) {
                        // Simulate a concurrent live collaborative room opening right AFTER
                        // ClosedRoomReservation was minted and BEFORE WriteBatchActor consumes it!
                        self.fences.open_room(&scope, &note).await?;
                    }
                    if self
                        .concurrent_rev_bump_after_reserve
                        .swap(false, Ordering::SeqCst)
                    {
                        // Simulate a concurrent head revision bump AFTER ClosedRoomReservation
                        // was minted so WriteBatchActor consumes the reservation (bumping fence epoch)
                        // and then aborts the item SAVEPOINT with RevisionConflict!
                        let st = self.store_slot.get().expect("store_slot initialized");
                        st.delete_note(
                            owner_ctx(&scope, self.race_actor.clone()),
                            next_mutation(
                                &scope,
                                &self.race_actor,
                                DeleteNote {
                                    note: note.clone(),
                                    disposition: DeleteDisposition::Trash,
                                },
                            ),
                        )
                        .await?;
                        st.delete_note(
                            owner_ctx(&scope, self.race_actor.clone()),
                            next_mutation(
                                &scope,
                                &self.race_actor,
                                DeleteNote {
                                    note: note.clone(),
                                    disposition: DeleteDisposition::Restore,
                                },
                            ),
                        )
                        .await?;
                    }
                    Ok(InterceptionResult::ClosedRoomReservation(res))
                }
            }
        })
    }

    fn reserve_rollback(
        &self,
        ctx: SpaceContext,
        note: NoteId,
        identity: CommandIdentity,
    ) -> PortFuture<'_, RollbackReservation> {
        Box::pin(async move {
            self.fences
                .reserve_rollback(ctx.scope(), &note, identity)
                .await
        })
    }

    fn filename_pin(&self, _ctx: SpaceContext, _note: NoteId) -> PortFuture<'_, FilenamePin> {
        Box::pin(async move { Ok(FilenamePin::Unpinned) })
    }
}

#[derive(Debug)]
struct QueueS3Audit {
    origin: ReqwestS3Transport,
    puts: Mutex<Vec<(blake3::Hash, String)>>,
    pause: Mutex<Option<(blake3::Hash, Arc<tokio::sync::Barrier>)>>,
    takeover: Mutex<Option<PausedQueuePut>>,
    marker: Mutex<Option<PausedMarker>>,
}

#[derive(Debug)]
struct PausedMarker {
    reached: tokio::sync::oneshot::Sender<String>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Debug)]
struct PausedQueuePut {
    hash: blake3::Hash,
    uploaded: bool,
    reached: tokio::sync::oneshot::Sender<(String, Option<String>)>,
    resume: tokio::sync::oneshot::Receiver<()>,
}

impl QueueS3Audit {
    fn new(config: &notarium_canonical::S3Config) -> Self {
        Self {
            origin: ReqwestS3Transport::new(config).unwrap(),
            puts: Mutex::default(),
            pause: Mutex::default(),
            takeover: Mutex::default(),
            marker: Mutex::default(),
        }
    }
}

impl S3Transport for QueueS3Audit {
    fn send<'a>(&'a self, req: S3RawRequest) -> PortFuture<'a, S3RawResponse> {
        if req.method == http::Method::PUT
            && let Some(key) = &req.key
            && key.contains("/cas-v1/")
        {
            if TerminalMarkerMeta::is_terminal_marker(&req.body) {
                if let Some(marker) = self.marker.lock().unwrap().take() {
                    let key = key.clone();
                    return Box::pin(async move {
                        let _ = marker.reached.send(key);
                        let _ = marker.resume.await;
                        self.origin.send(req).await
                    });
                }
                return self.origin.send(req);
            }
            let hash = blake3::hash(&req.body);
            self.puts.lock().unwrap().push((hash, key.clone()));
            let pause = self.takeover.lock().unwrap().take_if(|p| p.hash == hash);
            if let Some(pause) = pause {
                let key = key.clone();
                return Box::pin(async move {
                    if pause.uploaded {
                        let response = self.origin.send(req).await?;
                        pause.reached.send((key, response.version_id())).unwrap();
                        pause.resume.await.unwrap();
                        Ok(response)
                    } else {
                        pause.reached.send((key, None)).unwrap();
                        pause.resume.await.unwrap();
                        self.origin.send(req).await
                    }
                });
            }
            let barrier = self
                .pause
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(target, _)| *target == hash)
                .map(|(_, barrier)| barrier.clone());
            if let Some(barrier) = barrier {
                return Box::pin(async move {
                    tokio::time::timeout(Duration::from_secs(10), barrier.wait())
                        .await
                        .expect("two independent S3 publication keys reached PUT");
                    self.origin.send(req).await
                });
            }
        }
        self.origin.send(req)
    }
}

fn publication_id(key: &str) -> &str {
    key.rsplit('/').nth(1).expect("CAS publication key")
}

async fn wait_for_discard(
    store: &CanonicalStore,
    scope: &HistoryScope,
    prepared: &notarium_canonical::blobs::PreparedBlobSource,
    key: &str,
) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store
            .blob_publication_physically_removed_for_test(
                &scope.space_id,
                publication_id(key),
                prepared.digest(),
                prepared.raw_size(),
            )
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("background retirement did not finish for {key}"));
}

enum QueuePhysical<'a> {
    Local(notarium_core::epoch::DataRoot),
    S3(&'a QueueS3Audit),
}

impl QueuePhysical<'_> {
    async fn assert_discarded(
        &self,
        store: &CanonicalStore,
        scope: &HistoryScope,
        body: &str,
        preflight: bool,
    ) {
        let prepared = store.prepare_blob(body.as_bytes()).unwrap();
        match self {
            Self::Local(root) => {
                assert!(
                    store
                        .active_blob_publication_id_for_test(&scope.space_id, prepared.digest())
                        .await
                        .unwrap()
                        .is_none(),
                    "rejected input must not have an active local CAS publication"
                );
                let local_store =
                    notarium_canonical::blobs::local::LocalBlobStore::open(root).unwrap();
                for (sp, pub_id) in local_store.list_all_publications().unwrap() {
                    if sp == scope.space_id {
                        assert!(
                            local_store
                                .read_verified(&sp, &pub_id, prepared.digest(), prepared.raw_size())
                                .is_err(),
                            "rejected input must not remain in local CAS"
                        );
                    }
                }
            }
            Self::S3(audit) => {
                let hash = blake3::hash(&prepared.s3_parts()[0].compressed);
                let keys: Vec<_> = audit
                    .puts
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(sent, _)| *sent == hash)
                    .map(|(_, key)| key.clone())
                    .collect();
                if preflight {
                    assert!(keys.is_empty(), "rejected input reached S3");
                }
                for key in keys {
                    wait_for_discard(store, scope, &prepared, &key).await;
                    let observed = audit
                        .origin
                        .send(S3RawRequest {
                            method: http::Method::GET,
                            key: Some(key),
                            query: Vec::new(),
                            headers: Vec::new(),
                            body: bytes::Bytes::new(),
                        })
                        .await
                        .unwrap();
                    assert_eq!(observed.status, 200);
                    assert!(TerminalMarkerMeta::is_terminal_marker(&observed.body));
                }
            }
        }
    }
}

async fn run_chat_skip_pointers_inline_cas_queue_and_redaction_suite(
    store: &CanonicalStore,
    physical: QueuePhysical<'_>,
) -> StaleCompactionCase {
    let is_sqlite = matches!(physical, QueuePhysical::Local(_));
    let scope = HistoryScope {
        space_id: sample_space_id(0x71),
        incarnation: sample_incarnation(0x71),
    };
    let owner = sample_principal_id(0x11);
    let root_folder = sample_folder_id(0x01);

    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: root_folder,
            slug: "chat-suite".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .expect("create space");

    // Seed a note so chat entries can reference it before redaction.
    let ref_note = sample_note_id(0xA1);
    store
        .create_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: ref_note.clone(),
                    parent: None,
                    slug: "chat-ref".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "# Referenced Note\n\nBody.\n".to_owned(),
                },
            ),
        )
        .await
        .expect("create referenced note");

    let project = sample_folder_id(0x70);
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: project.clone(),
            parent: None,
            slug: "chat-project".to_owned(),
            display_name: "Chat Project".to_owned(),
            is_project: true,
            project_slug: Some("chat-project".to_owned()),
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .expect("create project");

    // 1. Create Personal chat thread and test 32 KiB vs 32 KiB + 1B multi-byte UTF-8 inline/CAS boundary.
    let thread = sample_thread_id(0x31);
    let created = store
        .create_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: Some(project.clone()),
                    title: "Skip Pointer & Queue Suite".to_owned(),
                },
            ),
        )
        .await
        .expect("create chat")
        .value;
    assert_eq!(created.head, ThreadEntrySeq::ZERO);
    assert!(!created.tainted);

    // Exact 32 KiB UTF-8 bytes ending with 4-byte emoji '🦀' (32764 ASCII + 4B emoji = 32768B) -> Inline!
    let exact_32k = format!(
        "{}🦀",
        "a".repeat(ChatInputBody::INLINE_MAX_BYTES as usize - 4)
    );
    assert_eq!(exact_32k.len(), ChatInputBody::INLINE_MAX_BYTES as usize);
    let e1 = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text(exact_32k.clone()),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .expect("32KiB UTF-8 inline append")
        .value;
    assert_eq!(e1.body, ChatBody::Inline(exact_32k.clone()));
    assert_eq!(e1.depth, 0);
    assert!(e1.is_chain_node);
    assert!(e1.ancestors.is_empty());

    // Payloads > 256 KiB (`ChatInputBody::MAX_ENTRY_BYTES`) must fail closed (`InvalidRange`)!
    let too_big_body = "x".repeat(ChatInputBody::MAX_ENTRY_BYTES + 1);
    let too_big_res = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: e1.seq,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text(too_big_body),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert_validation_err(&too_big_res, ValidationReason::InvalidRange);

    // Non-run principals (DirectHuman, PAT, OAuth) must NOT append Model/Tool/Compaction entries,
    // bearer principals (PAT, OAuth) and AgentRuns must NOT append Human entries, and during an
    // active run rival runs must fail with InvalidAuthority while out-of-head human branches fail
    // with RevisionConflict.
    let base_owner_ctx = owner_ctx(&scope, owner.clone());
    let pat_write_ctx = SpaceContext::new(
        base_owner_ctx
            .auth()
            .for_pat(base_owner_ctx.auth().spaces().clone())
            .unwrap(),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let oauth_write_ctx = SpaceContext::new(
        base_owner_ctx
            .auth()
            .for_oauth(
                GrantId::from_bytes([0xE3; 16]),
                base_owner_ctx.auth().spaces().clone(),
            )
            .unwrap(),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    for (label, bad_ctx) in [
        ("direct_human", base_owner_ctx.clone()),
        ("pat_write", pat_write_ctx.clone()),
        ("oauth_write", oauth_write_ctx.clone()),
    ] {
        for (kind, compacts_through) in [
            (ChatEntryKind::Model, None),
            (
                ChatEntryKind::Tool {
                    call_id: CommandKey::from_bytes([0xE4; 16]),
                },
                None,
            ),
            (ChatEntryKind::Compaction, Some(e1.seq)),
        ] {
            let forged = store
                .append_chat(
                    bad_ctx.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        AppendChat {
                            tool_calls: Vec::new(),
                            compacts_through,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            thread: thread.clone(),
                            parent: e1.seq,
                            kind,
                            body: ChatInputBody::Text("forged entry".into()),
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await;
            assert!(
                matches!(
                    forged,
                    Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                        if diagnostic.reason == ValidationReason::InvalidAuthority
                ),
                "{label} must be rejected on non-Human append_chat, got {forged:?}"
            );
        }
    }
    let active_guard_run = AgentRunId::from_bytes(random_bytes_16());
    let active_guard_ctx = claim_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        &thread,
        &active_guard_run,
        e1.seq,
    )
    .await;
    for (label, non_human_ctx) in [
        ("pat_write", pat_write_ctx),
        ("oauth_write", oauth_write_ctx),
        ("agent_run", active_guard_ctx.clone()),
    ] {
        let forged_human = store
            .append_chat(
                non_human_ctx,
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        thread: thread.clone(),
                        parent: e1.seq,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("forged human".into()),
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await;
        assert!(
            matches!(
                forged_human,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidAuthority
            ),
            "{label} must be rejected on Human append_chat, got {forged_human:?}"
        );
    }
    let rival_run = AgentRunId::from_bytes(random_bytes_16());
    let rival_run_ctx = SpaceContext::new(
        base_owner_ctx
            .auth()
            .for_agent_run(
                rival_run,
                scope.space_id.clone(),
                ChatAudience::Personal,
                base_owner_ctx.auth().spaces().clone(),
            )
            .unwrap(),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let rival_res = store
        .append_chat(
            rival_run_ctx,
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: e1.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("rival run model reply".into()),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            rival_res,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidAuthority
        ),
        "rival AgentRun append during an active run must fail with InvalidAuthority, got {rival_res:?}"
    );
    let stale_branch_res = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("stale branch during active run".into()),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            stale_branch_res,
            Err(PortError::Domain(DomainError::RevisionConflict { .. }))
        ),
        "DirectHuman branch off non-head parent during an active run must fail with RevisionConflict, got {stale_branch_res:?}"
    );
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                active_guard_ctx,
                ChatRunRequest {
                    thread: thread.clone(),
                    expected_run: active_guard_run,
                },
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared
    );

    // Payloads > 32 KiB (`ChatInputBody::INLINE_MAX_BYTES`) and <= 256 KiB transparently
    // stage a CAS blob inside `append_chat` and store `ChatBody::Blob(digest)`!
    let body_over_32k = format!(
        "{}🦀b",
        "a".repeat(ChatInputBody::INLINE_MAX_BYTES as usize - 4)
    );
    assert_eq!(
        body_over_32k.len(),
        ChatInputBody::INLINE_MAX_BYTES as usize + 1
    );
    let expected_blob_digest = store
        .prepare_blob(body_over_32k.as_bytes())
        .unwrap()
        .digest();
    let e2 = append_as_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                thread: thread.clone(),
                parent: e1.seq,
                kind: ChatEntryKind::Model,
                body: ChatInputBody::Text(body_over_32k),
                referenced_notes: vec![NoteRef {
                    space_id: scope.space_id.clone(),
                    note_id: ref_note.clone(),
                }],
                tainted: false,
            },
        ),
    )
    .await
    .0
    .value;
    assert_eq!(e2.body, ChatBody::Blob(expected_blob_digest));
    assert_eq!(e2.depth, 1);
    assert_eq!(e2.parent, Some(e1.seq));
    assert!(e2.ancestors.is_empty());

    // 2. Build branched DAG with skip-pointer boundary depths 15, 16, 17, 255, 256, 257 and large seq gaps!
    // Fork sibling branch B at e1 (depth 0), append 20 entries on branch B so main branch A has seq gaps.
    let fork = next_mutation(
        &scope,
        &owner,
        ForkChat {
            thread: thread.clone(),
            parent: e1.seq,
        },
    );
    let forked = store
        .fork_chat(owner_ctx(&scope, owner.clone()), fork.clone())
        .await
        .expect("fork_chat to e1");
    let repeated = store
        .fork_chat(owner_ctx(&scope, owner.clone()), fork)
        .await
        .unwrap();
    assert!(!forked.replayed);
    assert!(repeated.replayed);
    assert_eq!(forked.receipt, repeated.receipt);

    let mut branch_b_tip = e1.seq;
    for idx in 0..20 {
        let eb = store
            .append_chat(
                owner_ctx(&scope, owner.clone()),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        thread: thread.clone(),
                        parent: branch_b_tip,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text(format!("branch-b-{idx}")),
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .expect("append branch B")
            .value;
        branch_b_tip = eb.seq;
    }

    // Now grow main branch A from e2 (depth 1) up to depth 260 (`0..=260` = 261 entries on branch A),
    // interleaving occasional branch B appends to force non-contiguous `entry_seq` gaps across skip boundaries!
    let mut chain_a = vec![e1.seq, e2.seq]; // index == depth!
    let mut cur_a = e2.seq;
    for target_depth in 2..=260usize {
        if target_depth == 16 || target_depth == 256 {
            // Inject sibling entry right before boundary depths 16 and 256 so `entry_seq` jumps!
            let eb = store
                .append_chat(
                    owner_ctx(&scope, owner.clone()),
                    next_mutation(
                        &scope,
                        &owner,
                        AppendChat {
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            thread: thread.clone(),
                            parent: branch_b_tip,
                            kind: ChatEntryKind::Human,
                            body: ChatInputBody::Text(format!("sibling-gap-at-{target_depth}")),
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .expect("append sibling gap")
                .value;
            branch_b_tip = eb.seq;
        }

        let ea = store
            .append_chat(
                owner_ctx(&scope, owner.clone()),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        thread: thread.clone(),
                        parent: cur_a,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text(format!("branch-a-depth-{target_depth}")),
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .expect("append branch A")
            .value;
        assert_eq!(ea.depth as usize, target_depth);
        assert!(ea.is_chain_node);

        // Verify exact skip-pointer contract (`depth - 16` and `depth - 256`) across all depths including 15, 16, 17, 255, 256, 257!
        let exp_parent = chain_a[target_depth - 1];
        assert_eq!(ea.parent, Some(exp_parent));
        let expected_ancestors = if target_depth < 16 {
            Vec::new()
        } else if target_depth < 256 {
            vec![chain_a[target_depth - 16]]
        } else {
            vec![chain_a[target_depth - 16], chain_a[target_depth - 256]]
        };
        assert_eq!(
            ea.ancestors, expected_ancestors,
            "unexpected skip pointers at depth {target_depth}"
        );

        chain_a.push(ea.seq);
        cur_a = ea.seq;
    }

    for limit in [128, 129, 200] {
        let page = store
            .read_chat(
                owner_ctx(&scope, owner.clone()),
                ChatRead {
                    thread: thread.clone(),
                    leaf: cur_a,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(limit).unwrap(),
                },
            )
            .await
            .unwrap();
        let from = chain_a.len() - usize::from(limit);
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            chain_a[from..]
        );
        assert_eq!(page.next_ancestor, Some(chain_a[from - 1]));
    }

    // Verify `read_chat` performs ZERO writes (`spaces.last_seq` and SQLite WAL unchanged)
    // while paginating multi-page windows and switching between branch A and branch B!
    let space_before_reads = store.read_space(&scope.space_id).await.unwrap();
    let wal_before = store.wal_telemetry();

    let mut reconstructed_a = Vec::new();
    let mut cursor_before = None;
    loop {
        let page = store
            .read_chat(
                owner_ctx(&scope, owner.clone()),
                ChatRead {
                    thread: thread.clone(),
                    leaf: cur_a,
                    before: cursor_before,
                    after: None,
                    max_entries: PageLimit::new(40).unwrap(),
                },
            )
            .await
            .expect("read_chat page on branch A");
        let mut chunk: Vec<ThreadEntrySeq> = page.entries.iter().map(|e| e.seq).collect();
        chunk.extend(reconstructed_a);
        reconstructed_a = chunk;
        match page.next_ancestor {
            Some(anc) => cursor_before = Some(anc),
            None => break,
        }
    }
    assert_eq!(reconstructed_a, chain_a);

    let page_b = store
        .read_chat(
            owner_ctx(&scope, owner.clone()),
            ChatRead {
                thread: thread.clone(),
                leaf: branch_b_tip,
                before: None,
                after: None,
                max_entries: PageLimit::new(50).unwrap(),
            },
        )
        .await
        .expect("read_chat branch B");
    assert_eq!(page_b.entries.first().unwrap().seq, e1.seq);
    assert_eq!(page_b.entries.last().unwrap().seq, branch_b_tip);
    assert!(!page_b.entries.iter().any(|e| e.seq == e2.seq));

    let project_ctx = |pin| {
        let owner = owner_ctx(&scope, owner.clone());
        let mut grants = owner.auth().spaces().clone();
        grants.get_mut(&scope.space_id).unwrap().project_root = Some(pin);
        SpaceContext::new(
            owner.auth().for_pat(grants).unwrap(),
            scope.clone(),
            make_budget(),
        )
        .unwrap()
    };
    for before in [None, Some(e1.seq)] {
        let read = ChatRead {
            thread: thread.clone(),
            leaf: branch_b_tip,
            before,
            after: None,
            max_entries: PageLimit::new(4).unwrap(),
        };
        let branch = store
            .read_chat(project_ctx(project.clone()), read.clone())
            .await
            .unwrap();
        assert_eq!(branch.thread.project_folder, Some(project.clone()));
        assert!(matches!(
            store
                .read_chat(project_ctx(sample_folder_id(0x76)), read)
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }

    // Passing a `before` cursor from sibling branch B while reading leaf `cur_a` MUST fail closed!
    let cross_fork_read = store
        .read_chat(
            owner_ctx(&scope, owner.clone()),
            ChatRead {
                thread: thread.clone(),
                leaf: cur_a,
                before: Some(branch_b_tip),
                after: None,
                max_entries: PageLimit::new(10).unwrap(),
            },
        )
        .await;
    assert_validation_err(&cross_fork_read, ValidationReason::InvalidRange);

    let space_after_reads = store.read_space(&scope.space_id).await.unwrap();
    assert_eq!(
        space_before_reads.last_seq, space_after_reads.last_seq,
        "read_chat must execute zero writes"
    );
    if is_sqlite {
        let wal_after = store.wal_telemetry().unwrap();
        assert_eq!(
            wal_before.unwrap().wal_bytes,
            wal_after.wal_bytes,
            "SQLite WAL bytes must not grow during read_chat"
        );
    }

    // 3. Bounded 16-item pending input queue (`17` concurrent `submit_user_chat_input` -> `16` Queued + `1` Full, zero leaked CAS refs).
    // The current run cannot implicitly switch to a sibling branch through append,
    // `submit_user_chat_input` rejects a stale sibling `expected_leaf`, and
    // `consume_chat_input` rejects a stale `current_leaf != head_leaf_seq` with `RevisionConflict`.
    let run_id = sample_run_id(0x55);
    let queue_agent = claim_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        &thread,
        &run_id,
        cur_a,
    )
    .await;
    let sibling_post = next_mutation(
        &scope,
        &owner,
        AppendChat {
            thread: thread.clone(),
            parent: branch_b_tip,
            kind: ChatEntryKind::Human,
            body: ChatInputBody::Text("A post on a sibling branch".into()),
            tool_calls: Vec::new(),
            compacts_through: None,
            egress_delta: None,
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
            referenced_notes: Vec::new(),
            tainted: false,
        },
    );
    assert!(matches!(
        store
            .append_chat(owner_ctx(&scope, owner.clone()), sibling_post)
            .await,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    let stale_branch_input = PendingInputId::from_bytes([0x77; 16]);
    assert!(matches!(
        store
            .submit_user_chat_input(
                owner_ctx(&scope, owner.clone()),
                SubmitUserChatInput {
                    identity: next_mutation(&scope, &owner, ()).identity,
                    id: stale_branch_input,
                    thread: thread.clone(),
                    expected_leaf: branch_b_tip,
                    body: "Stale sibling branch submission".into(),
                    mentions_agent: false,
                },
            )
            .await
            .unwrap(),
        SubmitUserChatOutcome::Changed
    ));
    let sibling_input = PendingInputId::from_bytes([0x78; 16]);
    assert!(matches!(
        store
            .submit_user_chat_input(
                owner_ctx(&scope, owner.clone()),
                SubmitUserChatInput {
                    identity: next_mutation(&scope, &owner, ()).identity,
                    id: sibling_input.clone(),
                    thread: thread.clone(),
                    expected_leaf: cur_a,
                    body: "Queued before the branch change".into(),
                    mentions_agent: false,
                },
            )
            .await
            .unwrap(),
        SubmitUserChatOutcome::Queued(_)
    ));
    let unchanged = store
        .consume_chat_input(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                ConsumePending {
                    thread: thread.clone(),
                    input: sibling_input.clone(),
                    expected_active_run: run_id.clone(),
                    expected_run: run_id.clone(),
                    current_leaf: branch_b_tip,
                },
            ),
        )
        .await;
    assert!(matches!(
        unchanged,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));
    // Bearer PAT and OAuth callers cannot dismiss pending interactive chat inputs.
    let base_owner = owner_ctx(&scope, owner.clone());
    let pat_auth = base_owner
        .auth()
        .for_pat(base_owner.auth().spaces().clone())
        .unwrap();
    let oauth_auth = base_owner
        .auth()
        .for_oauth(
            GrantId::from_bytes([0x5B; 16]),
            base_owner.auth().spaces().clone(),
        )
        .unwrap();
    for bearer_auth in [pat_auth, oauth_auth] {
        let bearer_ctx =
            SpaceContext::new(bearer_auth, scope.clone(), base_owner.budget.clone()).unwrap();
        let err = store
            .dismiss_chat_input(
                bearer_ctx,
                DismissPending {
                    thread: thread.clone(),
                    input: sibling_input.clone(),
                },
            )
            .await;
        assert!(
            matches!(
                err,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidAuthority
            ),
            "PAT/OAuth must be rejected by dismiss_chat_input with InvalidAuthority, got {err:?}"
        );
    }
    assert!(
        store
            .dismiss_chat_input(
                queue_agent.clone(),
                DismissPending {
                    thread: thread.clone(),
                    input: sibling_input
                },
            )
            .await
            .unwrap()
    );

    let mut large_candidates = BTreeSet::new();
    let mut handles = Vec::new();
    let mut queued_ids = Vec::new();
    for idx in 0..17u8 {
        let st = store.clone();
        let sc = scope.clone();
        let own = owner.clone();
        let th = thread.clone();
        let input_id = PendingInputId::from_bytes([0x80 + idx; 16]);
        if idx % 2 == 0 {
            large_candidates.insert(input_id.clone());
        }
        let handle = tokio::spawn(async move {
            let body = if idx % 2 == 0 {
                // >32 KiB body exercises CAS staging and cleanup on queue overflow!
                format!("large-pending-{idx}-{}", "x".repeat(33_000))
            } else {
                format!("inline-pending-{idx}")
            };
            let submitter = owner_ctx(&sc, own.clone());
            submitter.auth().taint().mark_external_read();
            st.submit_user_chat_input(
                submitter,
                SubmitUserChatInput {
                    identity: next_mutation(&sc, &own, ()).identity,
                    id: input_id,
                    thread: th,
                    expected_leaf: cur_a,
                    body,
                    mentions_agent: idx % 3 == 0,
                },
            )
            .await
            .expect("submit_user_chat_input call")
        });
        if idx == 0 {
            let SubmitUserChatOutcome::Queued(first) = handle.await.unwrap() else {
                panic!("the first input must occupy the first FIFO slot");
            };
            queued_ids.push(first.id);
        } else {
            handles.push(handle);
        }
    }

    let mut rejected_large = None;
    let mut full_count = 0usize;
    for (idx, h) in (1..).zip(handles) {
        match h.await.unwrap() {
            SubmitUserChatOutcome::Queued(c) => {
                queued_ids.push(c.id);
            }
            SubmitUserChatOutcome::Full { limit } => {
                assert_eq!(limit, 16);
                full_count += 1;
                if idx % 2 == 0 {
                    rejected_large = Some(format!("large-pending-{idx}-{}", "x".repeat(33_000)));
                }
            }
            SubmitUserChatOutcome::Changed | SubmitUserChatOutcome::Appended(_) => {
                panic!("run claim changed before queue settled")
            }
        }
    }
    assert_eq!(queued_ids.len(), 16);
    assert_eq!(full_count, 1);

    // Verify zero leaked CAS references for the rejected 17th item: active pending blob_refs
    // must match ONLY actually inserted `'pending'` rows with `payload_blake3 IS NOT NULL`!
    let expected_pending_blobs = store
        .execute_diagnostic_read_sql_for_test(
            None,
            "SELECT COUNT(*) FROM chat_pending_inputs WHERE status = 'pending' AND payload_blake3 IS NOT NULL",
        )
        .await
        .unwrap();
    let actual_pending_refs = store
        .execute_diagnostic_read_sql_for_test(
            None,
            "SELECT COUNT(*) FROM blob_references WHERE owner_kind = 'chat_pending_input'",
        )
        .await
        .unwrap();
    assert_eq!(
        actual_pending_refs, expected_pending_blobs,
        "17th Full submit_user_chat_input must leak zero CAS blob_refs"
    );

    if let Some(body) = rejected_large {
        physical.assert_discarded(store, &scope, &body, false).await;
    }

    // Pick a >32 KiB queued item to verify CAS ref transfer on consume!
    let target_pending = queued_ids
        .iter()
        .find(|id| large_candidates.contains(*id))
        .cloned()
        .expect("at least one >32 KiB pending item queued");

    let shared_idx = (0..17u8)
        .find(|idx| PendingInputId::from_bytes([0x80 + *idx; 16]) == target_pending)
        .unwrap();
    let shared = format!("large-pending-{shared_idx}-{}", "x".repeat(33_000));
    let never_staged = "always-full".repeat(3100);
    let fresh_input = |body: String, id| SubmitUserChatInput {
        identity: next_mutation(&scope, &owner, ()).identity,
        id: PendingInputId::from_bytes([id; 16]),
        thread: thread.clone(),
        expected_leaf: cur_a,
        body,
        mentions_agent: false,
    };
    let head = store.read_space(&scope.space_id).await.unwrap().last_seq;
    for request in [
        fresh_input(never_staged.clone(), 0xec),
        fresh_input("inline full".into(), 0xed),
        fresh_input(shared.clone(), 0xee),
    ] {
        for _ in 0..2 {
            assert!(matches!(
                store
                    .submit_user_chat_input(owner_ctx(&scope, owner.clone()), request.clone())
                    .await
                    .unwrap(),
                SubmitUserChatOutcome::Full { limit: 16 }
            ));
        }
    }
    physical
        .assert_discarded(store, &scope, &never_staged, true)
        .await;
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        head
    );
    assert_eq!(
        store
            .read_verified_blob(
                &scope,
                store.prepare_blob(shared.as_bytes()).unwrap().digest()
            )
            .await
            .unwrap(),
        shared.as_bytes()
    );
    let denied_body = "missing-thread".repeat(2500);
    let mut missing = fresh_input(denied_body.clone(), 0xef);
    missing.thread = sample_thread_id(0xde);
    assert!(matches!(
        store
            .submit_user_chat_input(owner_ctx(&scope, owner.clone()), missing)
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    physical
        .assert_discarded(store, &scope, &denied_body, true)
        .await;

    // Consuming the FIFO head transfers its CAS reference to the new entry.
    let consumer = owner_ctx(&scope, owner.clone());
    assert!(!consumer.auth().taint().is_tainted());
    let consumed_ok = store
        .consume_chat_input(
            consumer.clone(),
            next_mutation(
                &scope,
                &owner,
                ConsumePending {
                    thread: thread.clone(),
                    input: target_pending.clone(),
                    expected_active_run: run_id.clone(),
                    expected_run: run_id.clone(),
                    current_leaf: cur_a,
                },
            ),
        )
        .await
        .expect("consume Appended")
        .value;
    let appended_from_queue = match consumed_ok {
        ConsumedPending::Appended { entry, .. } => entry,
        other => panic!("expected Appended, got {other:?}"),
    };
    assert!(matches!(appended_from_queue.body, ChatBody::Blob(_)));
    assert!(appended_from_queue.tainted);
    assert!(consumer.auth().taint().is_tainted());
    let retained = store.execute_diagnostic_read_sql_for_test(None,
        "SELECT COUNT(*) FROM chat_pending_inputs WHERE status = 'consumed' AND (inline_text <> '' OR payload_blake3 IS NOT NULL)"
    ).await.unwrap();
    assert_eq!(retained, 0);
    // Both requests may pass preflight for the last slot. The enabled-bucket
    // fixture holds their data PUTs until both private publications are registered.
    let race_body = "concurrent final queue slot".repeat(1300);
    let prepared = store.prepare_blob(race_body.as_bytes()).unwrap();
    if let QueuePhysical::S3(audit) = &physical {
        let hash = blake3::hash(&prepared.s3_parts()[0].compressed);
        *audit.pause.lock().unwrap() = Some((hash, Arc::new(tokio::sync::Barrier::new(2))));
    }
    let mut first = fresh_input(race_body.clone(), 0xf1);
    first.expected_leaf = appended_from_queue.seq;
    let mut second = fresh_input(race_body.clone(), 0xf2);
    second.expected_leaf = appended_from_queue.seq;
    let (left, right) = tokio::join!(
        store.submit_user_chat_input(owner_ctx(&scope, owner.clone()), first.clone()),
        store.submit_user_chat_input(owner_ctx(&scope, owner.clone()), second.clone())
    );
    let (accepted, queued_meta) = match (left.unwrap(), right.unwrap()) {
        (SubmitUserChatOutcome::Queued(a), SubmitUserChatOutcome::Full { limit: 16 }) => (first, a),
        (SubmitUserChatOutcome::Full { limit: 16 }, SubmitUserChatOutcome::Queued(b)) => {
            (second, b)
        }
        other => panic!("expected one queued input and one full result: {other:?}"),
    };
    assert_eq!(
        store
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT COUNT(*) FROM blob_references WHERE owner_kind='chat_pending_input'",
            )
            .await
            .unwrap(),
        expected_pending_blobs,
        "the consumed reference is replaced by exactly one winning publication"
    );
    let SubmitUserChatOutcome::Queued(replayed) = store
        .submit_user_chat_input(owner_ctx(&scope, owner.clone()), accepted)
        .await
        .unwrap()
    else {
        panic!("expected the accepted input receipt while full")
    };
    assert_eq!(replayed.id, queued_meta.id);
    assert_eq!(replayed.in_flight_run, queued_meta.in_flight_run);
    assert_eq!(replayed.queued_base_leaf, queued_meta.queued_base_leaf);
    assert_eq!(
        store
            .read_verified_blob(&scope, prepared.digest())
            .await
            .unwrap(),
        race_body.as_bytes()
    );
    if let QueuePhysical::S3(audit) = &physical {
        *audit.pause.lock().unwrap() = None;
        let hash = blake3::hash(&prepared.s3_parts()[0].compressed);
        let keys: Vec<_> = audit
            .puts
            .lock()
            .unwrap()
            .iter()
            .filter(|(sent, _)| *sent == hash)
            .map(|(_, key)| key.clone())
            .collect();
        assert_eq!(keys.len(), 2);
        let winner = store
            .active_blob_publication_id_for_test(&scope.space_id, prepared.digest())
            .await
            .unwrap()
            .unwrap();
        let mut markers = 0;
        for key in keys {
            if publication_id(&key) != winner {
                wait_for_discard(store, &scope, &prepared, &key).await;
            }
            let response = audit
                .origin
                .send(S3RawRequest {
                    method: http::Method::GET,
                    key: Some(key),
                    query: vec![],
                    headers: vec![],
                    body: bytes::Bytes::new(),
                })
                .await
                .unwrap();
            assert_eq!(response.status, 200);
            if TerminalMarkerMeta::is_terminal_marker(&response.body) {
                markers += 1;
            } else {
                assert_eq!(
                    response.body.as_ref(),
                    prepared.s3_parts()[0].compressed.as_ref()
                );
            }
        }
        assert_eq!(markers, 1);
    }
    cur_a = appended_from_queue.seq;

    // Second `consume_chat_input` on same item returns `AlreadyConsumed` without duplicating!
    let already = store
        .consume_chat_input(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                ConsumePending {
                    thread: thread.clone(),
                    input: target_pending,
                    expected_active_run: run_id.clone(),
                    expected_run: run_id.clone(),
                    current_leaf: cur_a,
                },
            ),
        )
        .await
        .expect("consume AlreadyConsumed")
        .value;
    assert!(matches!(already, ConsumedPending::AlreadyConsumed));

    let inline_pending = queued_ids
        .iter()
        .find(|id| !large_candidates.contains(*id))
        .unwrap();
    for queued in store
        .list_pending_chat_inputs(queue_agent.clone(), thread.clone())
        .await
        .unwrap()
    {
        if queued.id == *inline_pending {
            break;
        }
        assert!(
            store
                .dismiss_chat_input(
                    queue_agent.clone(),
                    DismissPending {
                        thread: thread.clone(),
                        input: queued.id,
                    }
                )
                .await
                .unwrap()
        );
    }
    let inline_request = next_mutation(
        &scope,
        &owner,
        ConsumePending {
            thread: thread.clone(),
            input: inline_pending.clone(),
            expected_active_run: run_id.clone(),
            expected_run: run_id.clone(),
            current_leaf: cur_a,
        },
    );
    let added = store
        .consume_chat_input(owner_ctx(&scope, owner.clone()), inline_request.clone())
        .await
        .unwrap();
    let ConsumedPending::Appended {
        entry: inline_entry,
        ..
    } = added.value
    else {
        panic!("expected inline entry");
    };
    assert!(matches!(inline_entry.body, ChatBody::Inline(_)));
    let replay_reader = owner_ctx(&scope, owner.clone());
    assert_eq!(
        store
            .consume_chat_input(replay_reader.clone(), inline_request)
            .await
            .unwrap()
            .receipt,
        added.receipt
    );
    assert!(replay_reader.auth().taint().is_tainted());
    cur_a = inline_entry.seq;
    let search_reader = owner_ctx(&scope, owner.clone());
    let (hits, truncated) = store
        .hydrate_live_visible_chat_hits(
            &search_reader,
            &[(thread.clone(), e1.seq), (thread.clone(), inline_entry.seq)],
            PageLimit::new(1).unwrap(),
        )
        .await
        .expect("hydrate the top-ranked live chat entry");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].text, exact_32k);
    assert!(truncated);
    // Parity with `read_chat`: a tainted thread head (`ext_space_tainted_mask != 0`)
    // taints the caller even when the matched entry itself was untainted.
    assert!(search_reader.auth().taint().is_tainted());

    // Conversely, hydrating an untainted hit from a clean thread while using a tainted
    // candidate only as the truncation witness must NOT taint the caller.
    let clean_thread = sample_thread_id(0xcc);
    store
        .create_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: clean_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Clean Search Thread".into(),
                },
            ),
        )
        .await
        .unwrap();
    let clean_entry = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: clean_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("untainted search entry".into()),
                    referenced_notes: vec![],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let clean_reader = owner_ctx(&scope, owner.clone());
    let (clean_hits, clean_truncated) = store
        .hydrate_live_visible_chat_hits(
            &clean_reader,
            &[
                (clean_thread.clone(), clean_entry.seq),
                (thread.clone(), inline_entry.seq),
            ],
            PageLimit::new(1).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(clean_hits.len(), 1);
    assert_eq!(clean_hits[0].text, "untainted search entry");
    assert!(clean_truncated);
    assert!(
        clean_reader.auth().taint().is_tainted(),
        "tainted lookahead witness setting clean_truncated=true must commit taint"
    );
    // Paired clean-overflow control: a second clean hit ahead of the tainted entry
    // acts as the truncation witness at limit=1, keeping the caller untainted.
    let second_clean_entry = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: clean_thread.clone(),
                    parent: clean_entry.seq,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("second untainted search entry".into()),
                    referenced_notes: vec![],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let untainted_reader = owner_ctx(&scope, owner.clone());
    let (untainted_hits, untainted_truncated) = store
        .hydrate_live_visible_chat_hits(
            &untainted_reader,
            &[
                (clean_thread.clone(), clean_entry.seq),
                (clean_thread.clone(), second_clean_entry.seq),
                (thread.clone(), inline_entry.seq),
            ],
            PageLimit::new(1).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(untainted_hits.len(), 1);
    assert!(untainted_truncated);
    assert!(
        !untainted_reader.auth().taint().is_tainted(),
        "clean lookahead witness at limit=1 must leave caller untainted"
    );
    // `plan_searchable_chat_delta` fast-path: append-only returns `AppendOnly { stop_at }`
    // and `read_searchable_chat_entries_page_until` stops cleanly at `stop_at`.
    let before_append_cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let delta_search = ServiceAuthority::admit(ServicePurpose::Search);
    assert_eq!(
        store
            .plan_searchable_chat_delta(
                &delta_search,
                &search_reader.budget,
                &scope,
                &thread,
                before_append_cut,
                before_append_cut,
            )
            .await
            .unwrap(),
        notarium_canonical::chats::search::SearchChatDeltaPlan::FullReconcile
    );
    let fast_appended = store
        .append_chat(
            queue_agent.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: cur_a,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("append-only delta message".into()),
                    referenced_notes: vec![],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    let after_append_cut = fast_appended.receipt.seq();
    assert_eq!(
        store
            .plan_searchable_chat_delta(
                &delta_search,
                &search_reader.budget,
                &scope,
                &thread,
                before_append_cut,
                after_append_cut,
            )
            .await
            .unwrap(),
        notarium_canonical::chats::search::SearchChatDeltaPlan::AppendOnly { stop_at: cur_a }
    );
    let suffix_page = store
        .read_searchable_chat_entries_page_until(
            &delta_search,
            &search_reader.budget,
            &scope,
            &thread,
            after_append_cut,
            None,
            Some(cur_a),
            PageLimit::new(10).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(suffix_page.entries.len(), 1);
    assert_eq!(suffix_page.entries[0].entry, fast_appended.value.seq);
    assert_eq!(suffix_page.entries[0].text, "append-only delta message");
    assert_eq!(suffix_page.next_before, None);
    let previous_tip = cur_a;
    cur_a = fast_appended.value.seq;
    let retained = store.execute_diagnostic_read_sql_for_test(None,
        "SELECT COUNT(*) FROM chat_pending_inputs WHERE status = 'consumed' AND (inline_text <> '' OR payload_blake3 IS NOT NULL)"
    ).await.unwrap();
    assert_eq!(retained, 0);

    // Close the active run before setting up the sibling redaction cases.
    for queued in store
        .list_pending_chat_inputs(queue_agent.clone(), thread.clone())
        .await
        .unwrap()
    {
        assert!(
            store
                .dismiss_chat_input(
                    queue_agent.clone(),
                    DismissPending {
                        thread: thread.clone(),
                        input: queued.id,
                    },
                )
                .await
                .unwrap()
        );
    }
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                queue_agent,
                ChatRunRequest {
                    thread: thread.clone(),
                    expected_run: run_id,
                },
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared,
    );

    // 4. Redaction (`redact_chat_entry`):
    // Append a Compaction entry on branch A (descendant of `e2`) AND a Compaction entry on sibling
    // branch B (NOT a descendant of `e2`, and having HIGHER `entry_seq` than `e2`!).
    let comp_a_body = "branch A compaction summary ".repeat(1200);
    let comp_a_digest = store.prepare_blob(comp_a_body.as_bytes()).unwrap().digest();
    let summary = next_mutation(
        &scope,
        &owner,
        AppendChat {
            tool_calls: Vec::new(),
            compacts_through: Some(cur_a),
            egress_delta: None,
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
            thread: thread.clone(),
            parent: cur_a,
            kind: ChatEntryKind::Compaction,
            body: ChatInputBody::Text(comp_a_body),
            referenced_notes: vec![NoteRef {
                space_id: scope.space_id.clone(),
                note_id: ref_note.clone(),
            }],
            tainted: false,
        },
    );
    let (appended, summary_agent_ctx) = append_as_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        summary.clone(),
    )
    .await;
    let comp_a = appended.value;
    // A later checkpoint must not turn an earlier append-only interval into a branch scan.
    assert_eq!(
        store
            .plan_searchable_chat_delta(
                &delta_search,
                &search_reader.budget,
                &scope,
                &thread,
                before_append_cut,
                after_append_cut,
            )
            .await
            .unwrap(),
        notarium_canonical::chats::search::SearchChatDeltaPlan::AppendOnly {
            stop_at: previous_tip
        }
    );
    assert_eq!(
        store
            .plan_searchable_chat_delta(
                &delta_search,
                &search_reader.budget,
                &scope,
                &thread,
                after_append_cut,
                appended.receipt.seq(),
            )
            .await
            .unwrap(),
        notarium_canonical::chats::search::SearchChatDeltaPlan::FullReconcile
    );
    let child = append_as_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                thread: thread.clone(),
                parent: comp_a.seq,
                kind: ChatEntryKind::Model,
                body: ChatInputBody::Text("active child of summary".into()),
                referenced_notes: Vec::new(),
                tainted: false,
            },
        ),
    )
    .await
    .0
    .value
    .seq;
    cur_a = comp_a.seq;

    branch_b_tip = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: branch_b_tip,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("activate branch B before compaction".to_owned()),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .expect("activate branch B")
        .value
        .seq;
    let comp_b = append_as_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                tool_calls: Vec::new(),
                compacts_through: Some(branch_b_tip),
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                thread: thread.clone(),
                parent: branch_b_tip,
                kind: ChatEntryKind::Compaction,
                body: ChatInputBody::Text("branch B compaction summary".to_owned()),
                referenced_notes: Vec::new(),
                tainted: false,
            },
        ),
    )
    .await
    .0
    .value;
    branch_b_tip = comp_b.seq;

    // Redact `e2` and verify descendant compaction invalidation and blob retirement.
    let latest_thread = store
        .read_chat(
            owner_ctx(&scope, owner.clone()),
            ChatRead {
                thread: thread.clone(),
                leaf: branch_b_tip,
                before: None,
                after: None,
                max_entries: PageLimit::new(5).unwrap(),
            },
        )
        .await
        .unwrap()
        .thread;

    let redact_mut = next_mutation(
        &scope,
        &owner,
        RedactChatEntry {
            thread: thread.clone(),
            entry: e2.seq,
            expected_thread_revision: latest_thread.revision.clone(),
        },
    );
    let redact_replay = redact_mut.clone();
    let redacted = store
        .redact_chat_entry(owner_ctx(&scope, owner.clone()), redact_mut)
        .await
        .expect("redact e2")
        .value;

    // `e2`'s nearest non-redacted ancestor on its own parent chain is `e1.seq` (NOT `comp_b.seq`!).
    assert_eq!(redacted.parent, Some(e1.seq));
    // ONLY descendant `comp_a.seq` is invalidated — sibling `comp_b.seq` MUST NOT be invalidated!
    assert_eq!(redacted.invalidated_contexts, vec![comp_a.seq]);
    let search = ServiceAuthority::admit(ServicePurpose::Search);
    let cutoff = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let (threads, _) = store
        .list_searchable_threads_seed_page(
            &search,
            &search_reader.budget,
            &scope,
            cutoff,
            None,
            PageLimit::new(20).unwrap(),
        )
        .await
        .unwrap();
    assert!(threads.contains(&thread));
    let page = store
        .read_searchable_chat_entries_page(
            &search,
            &search_reader.budget,
            &scope,
            &thread,
            cutoff,
            None,
            PageLimit::new(10).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        !page
            .entries
            .iter()
            .any(|hit| hit.entry == e2.seq || hit.entry == comp_a.seq)
    );
    let (hits, _) = store
        .hydrate_live_visible_chat_hits(
            &search_reader,
            &[(thread.clone(), e2.seq), (thread.clone(), comp_a.seq)],
            PageLimit::new(2).unwrap(),
        )
        .await
        .unwrap();
    assert!(hits.is_empty());

    let stale = StaleCompactionCase {
        scope: scope.clone(),
        owner: owner.clone(),
        agent_ctx: summary_agent_ctx,
        request: summary,
        receipt: appended.receipt,
        invalidated: comp_a.seq,
        child,
        valid: comp_b.seq,
        digest: comp_a_digest,
    };
    stale.check(store).await;

    // Idempotent replay with same `CommandIdentity` replays from `command_receipts`!
    let replayed_redacted = store
        .redact_chat_entry(owner_ctx(&scope, owner.clone()), redact_replay)
        .await
        .expect("idempotent replay redact_chat_entry")
        .value;
    assert_eq!(replayed_redacted.parent, Some(e1.seq));
    assert_eq!(replayed_redacted.invalidated_contexts, vec![comp_a.seq]);

    // Consecutive ancestor redaction: redact `chain_a[2]` (whose parent `e2` is already redacted!)
    // -> `RedactedChat.parent` MUST walk past redacted `e2` and return `Some(e1.seq)`!
    let thread_after_r1 = store
        .read_chat(
            owner_ctx(&scope, owner.clone()),
            ChatRead {
                thread: thread.clone(),
                leaf: cur_a,
                before: None,
                after: None,
                max_entries: PageLimit::new(2).unwrap(),
            },
        )
        .await
        .unwrap()
        .thread;
    let redacted_child = store
        .redact_chat_entry(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                RedactChatEntry {
                    thread: thread.clone(),
                    entry: chain_a[2],
                    expected_thread_revision: thread_after_r1.revision,
                },
            ),
        )
        .await
        .expect("redact child of redacted e2")
        .value;
    assert_eq!(
        redacted_child.parent,
        Some(e1.seq),
        "RedactedChat.parent must walk parent_seq past already-redacted e2 to e1"
    );

    // Verify `e2`'s `ChatEntry` CAS ref was released, and `read_chat` hides body & `referenced_notes`!
    let e2_entry_refs = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM blob_references WHERE owner_kind = 'chat_entry' AND owner_id = '{}:{}'",
                thread.as_str(),
                e2.seq.get()
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        e2_entry_refs, 0,
        "redacted ChatEntry CAS ref must be released"
    );

    let e2_read = store
        .read_chat(
            owner_ctx(&scope, owner.clone()),
            ChatRead {
                thread: thread.clone(),
                leaf: e2.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(5).unwrap(),
            },
        )
        .await
        .unwrap();
    let e2_slot = e2_read.entries.iter().find(|x| x.seq == e2.seq).unwrap();
    assert_eq!(e2_slot.kind, ChatEntryKind::Redacted);
    assert_eq!(e2_slot.body, ChatBody::Redacted);
    assert!(e2_slot.referenced_notes.is_empty());

    // Verify `ChangeKind::Redact` emitted in `read_changes`!
    let space_now = store.read_space(&scope.space_id).await.unwrap();
    let recent_after = SpaceSeq::new(space_now.last_seq.get().saturating_sub(10)).unwrap();
    let ChangeReadResult::Log(ch_page) = store
        .read_changes(
            owner_ctx(&scope, owner.clone()),
            ChangeRead::Log {
                after: ChangeCursor {
                    scope: scope.clone(),
                    after: recent_after,
                },
                through: space_now.last_seq,
                limit: PageLimit::new(25).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected ChangeReadResult::Log");
    };
    assert!(
        ch_page.changes.iter().any(|c| {
            c.entity == EntityId::Thread(thread.clone()) && c.kind == ChangeKind::Redact
        }),
        "expected ChangeKind::Redact for redacted thread"
    );

    // 5. Taint latch & `SpaceGroup` taint rejection & `ChangeSeed` thread hydration:
    // Tainted append on Personal thread sets `tainted = true`, and subsequent `tainted = false` NEVER clears it!
    let pre_taint_human = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: cur_a,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("activate branch A for tainted run".to_owned()),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .expect("activate branch A for tainted run")
        .value;
    let tainted_append = append_as_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                thread: thread.clone(),
                parent: pre_taint_human.seq,
                kind: ChatEntryKind::Model,
                body: ChatInputBody::Text("cross-space tainted insight".to_owned()),
                referenced_notes: Vec::new(),
                tainted: true,
            },
        ),
    )
    .await
    .0
    .value;
    assert!(tainted_append.tainted);

    let untainted_followup = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: tainted_append.seq,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("followup with tainted=false".to_owned()),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .expect("followup append")
        .value;
    let after_taint_branch = store
        .read_chat(
            owner_ctx(&scope, owner.clone()),
            ChatRead {
                thread: thread.clone(),
                leaf: untainted_followup.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(2).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(
        after_taint_branch.thread.tainted,
        "tainted=false must never clear proven thread taint"
    );

    // `ChangeSeed` hydrates `threads` with `tainted == true`!
    let mut seeded_threads = Vec::new();
    let mut seed_cursor = None;
    loop {
        let req = match seed_cursor.take() {
            None => ChangeRead::Seed {
                scope: scope.clone(),
                cutoff: None,
                limit: PageLimit::new(10).unwrap(),
            },
            Some(c) => ChangeRead::ContinueSeed { cursor: c },
        };
        let ChangeReadResult::Seed(seed) = store
            .read_changes(owner_ctx(&scope, owner.clone()), req)
            .await
            .unwrap()
        else {
            panic!("expected ChangeReadResult::Seed");
        };
        seeded_threads.extend(seed.threads);
        if let Some(next) = seed.next {
            seed_cursor = Some(next);
        } else {
            break;
        }
    }
    assert_eq!(seeded_threads.len(), 2);
    let tainted_seed = seeded_threads
        .iter()
        .find(|summary| summary.id == thread)
        .expect("primary thread present in seed");
    assert!(tainted_seed.tainted);
    let clean_seed = seeded_threads
        .iter()
        .find(|summary| summary.id == clean_thread)
        .expect("clean thread present in seed");
    assert!(!clean_seed.tainted);

    // Shared Space + `SpaceGroup` thread rejects tainted entries!
    let shared_scope = HistoryScope {
        space_id: sample_space_id(0x72),
        incarnation: sample_incarnation(0x72),
    };
    store
        .create_space(CreateSpaceSpec {
            space_id: shared_scope.space_id.clone(),
            incarnation: shared_scope.incarnation,
            root_folder_id: sample_folder_id(0x02),
            slug: "shared-team".to_owned(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let group_thread = sample_thread_id(0x32);
    store
        .create_chat(
            owner_ctx(&shared_scope, owner.clone()),
            next_mutation(
                &shared_scope,
                &owner,
                CreateChat {
                    thread: group_thread.clone(),
                    kind: ChatThreadKind::SpaceGroup,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Team Channel".to_owned(),
                },
            ),
        )
        .await
        .expect("create SpaceGroup thread");
    let group_taint_run = AgentRunId::from_bytes(random_bytes_16());
    let group_taint_agent = claim_run(
        store,
        owner_ctx(&shared_scope, owner.clone()),
        ChatAudience::Shared,
        &group_thread,
        &group_taint_run,
        ThreadEntrySeq::ZERO,
    )
    .await;
    let group_taint_res = store
        .append_chat(
            group_taint_agent.clone(),
            next_mutation(
                &shared_scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: group_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("forbidden cross-space taint".to_owned()),
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            ),
        )
        .await;
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                group_taint_agent,
                ChatRunRequest {
                    thread: group_thread.clone(),
                    expected_run: group_taint_run,
                },
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared
    );
    assert!(
        matches!(
            group_taint_res,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
                | Err(PortError::Domain(DomainError::ValidationFailed { .. }))
        ),
        "SpaceGroup thread must block tainted append, got {group_taint_res:?}"
    );

    for (chat_scope, kind, id) in [
        (&scope, ChatThreadKind::SpaceGroup, 0x36),
        (&shared_scope, ChatThreadKind::Personal, 0x37),
    ] {
        let clean = owner_ctx(chat_scope, owner.clone());
        let redact_thread = sample_thread_id(id);
        store
            .create_chat(
                clean.clone(),
                next_mutation(
                    chat_scope,
                    &owner,
                    CreateChat {
                        thread: redact_thread.clone(),
                        kind,
                        owner: owner.clone(),
                        project_folder: None,
                        title: "Redaction authority".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let entry = store
            .append_chat(
                clean.clone(),
                next_mutation(
                    chat_scope,
                    &owner,
                    AppendChat {
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        thread: redact_thread.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("retained until authorized redaction".into()),
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let read = ChatRead {
            thread: redact_thread.clone(),
            leaf: entry.seq,
            before: None,
            after: None,
            max_entries: PageLimit::new(1).unwrap(),
        };
        let before = store.read_chat(clean.clone(), read.clone()).await.unwrap();
        let redact = next_mutation(
            chat_scope,
            &owner,
            RedactChatEntry {
                thread: redact_thread,
                entry: entry.seq,
                expected_thread_revision: before.thread.revision,
            },
        );
        let tainted = owner_ctx(chat_scope, owner.clone());
        tainted.auth().taint().mark_external_read();
        assert!(matches!(
            store
                .redact_chat_entry(tainted.clone(), redact.clone())
                .await,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ));
        assert_eq!(
            store.read_chat(clean.clone(), read).await.unwrap().entries[0].body,
            entry.body
        );
        let committed = store
            .redact_chat_entry(clean.clone(), redact.clone())
            .await
            .unwrap();
        assert_eq!(
            store
                .redact_chat_entry(clean, redact.clone())
                .await
                .unwrap()
                .receipt,
            committed.receipt
        );
        assert!(matches!(
            store.redact_chat_entry(tainted, redact).await,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ));
    }
    stale
}

struct StaleCompactionCase {
    scope: HistoryScope,
    owner: PrincipalId,
    agent_ctx: SpaceContext,
    request: Mutation<AppendChat>,
    receipt: notarium_core::receipt::MutationReceiptToken,
    invalidated: ThreadEntrySeq,
    child: ThreadEntrySeq,
    valid: ThreadEntrySeq,
    digest: ContentDigest,
}

impl StaleCompactionCase {
    async fn check(&self, store: &CanonicalStore) {
        let ctx = owner_ctx(&self.scope, self.owner.clone());
        let branch = |leaf, before, limit| ChatRead {
            thread: self.request.input.thread.clone(),
            leaf,
            before,
            after: None,
            max_entries: PageLimit::new(limit).unwrap(),
        };
        for window in [
            branch(self.invalidated, None, 1),
            branch(self.child, Some(self.invalidated), 8),
        ] {
            let page = store.read_chat(ctx.clone(), window).await.unwrap();
            let entry = page
                .entries
                .iter()
                .find(|row| row.seq == self.invalidated)
                .unwrap();
            assert_eq!(entry.kind, ChatEntryKind::Redacted);
            assert_eq!(entry.body, ChatBody::Redacted);
            assert!(entry.referenced_notes.is_empty());
        }
        assert!(
            store
                .read_verified_blob(&self.scope, self.digest)
                .await
                .is_err()
        );
        let replay = store
            .append_chat(self.agent_ctx.clone(), self.request.clone())
            .await
            .unwrap();
        assert_eq!(replay.receipt, self.receipt);
        assert_eq!(replay.value.kind, ChatEntryKind::Redacted);
        assert_eq!(replay.value.body, ChatBody::Redacted);
        assert!(replay.value.referenced_notes.is_empty());
        let sibling = store
            .read_chat(ctx, branch(self.valid, None, 1))
            .await
            .unwrap();
        assert_eq!(sibling.entries[0].kind, ChatEntryKind::Compaction);
        assert_eq!(
            sibling.entries[0].body,
            ChatBody::Inline("branch B compaction summary".into())
        );
    }
}

async fn run_ten_thousand_entry_chat_dag_read_suite(store: &CanonicalStore) {
    let scope = HistoryScope {
        space_id: sample_space_id(0x73),
        incarnation: sample_incarnation(0x73),
    };
    let owner = sample_principal_id(0x13);
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: sample_folder_id(0x03),
            slug: "chat-10k".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();

    let thread = sample_thread_id(0x33);
    store
        .create_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "10k Branched DAG".to_owned(),
                },
            ),
        )
        .await
        .unwrap();

    // Build root entry + 64 concurrent branches of 156 entries each = 9,985 entries,
    // then append 30 more entries onto branch 0 so total entries > 10,000 (`10,015` entries)
    // and branch 0 has non-contiguous `entry_seq` gaps across the entire 10k DAG!
    let root_entry = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("dag-root".to_owned()),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;

    let mut branch_tasks = Vec::new();
    for b in 0..64usize {
        let st = store.clone();
        let sc = scope.clone();
        let own = owner.clone();
        let th = thread.clone();
        let root_seq = root_entry.seq;
        branch_tasks.push(tokio::spawn(async move {
            let mut chain = vec![root_seq];
            let mut tip = root_seq;
            for step in 0..156usize {
                let e = st
                    .append_chat(
                        owner_ctx(&sc, own.clone()),
                        next_mutation(
                            &sc,
                            &own,
                            AppendChat {
                                tool_calls: Vec::new(),
                                compacts_through: None,
                                egress_delta: None,
                                interruption: None,
                                proposed_diff: None,
                                proposed_effect: None,
                                thread: th.clone(),
                                parent: tip,
                                kind: ChatEntryKind::Human,
                                body: ChatInputBody::Text(format!("b{b}-s{step}")),
                                referenced_notes: Vec::new(),
                                tainted: false,
                            },
                        ),
                    )
                    .await
                    .expect("concurrent 10k DAG append")
                    .value;
                tip = e.seq;
                chain.push(tip);
            }
            chain
        }));
    }

    let mut branches = Vec::with_capacity(64);
    for t in branch_tasks {
        branches.push(t.await.unwrap());
    }

    let mut target_chain = branches[0].clone();
    let mut tip = *target_chain.last().unwrap();
    for tail in 0..30usize {
        let e = store
            .append_chat(
                owner_ctx(&scope, owner.clone()),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        thread: thread.clone(),
                        parent: tip,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text(format!("tail-{tail}")),
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        tip = e.seq;
        target_chain.push(tip);
    }

    let total_entries = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM chat_entries WHERE thread_id = '{}'",
                thread.as_str()
            ),
        )
        .await
        .unwrap();
    assert!(
        total_entries >= 10_000,
        "expected >= 10,000 chat entries in DAG, got {total_entries}"
    );

    let seq_before = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let slice = store
        .read_chat(
            owner_ctx(&scope, owner),
            ChatRead {
                thread,
                leaf: tip,
                before: None,
                after: None,
                max_entries: PageLimit::new(50).unwrap(),
            },
        )
        .await
        .expect("50-entry tail read in 10k DAG");
    let seq_after = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert_eq!(seq_before, seq_after, "10k DAG read must perform 0 writes");
    assert_eq!(slice.entries.len(), 50);
    let expected_tail: Vec<ThreadEntrySeq> = target_chain[target_chain.len() - 50..].to_vec();
    let actual_tail: Vec<ThreadEntrySeq> = slice.entries.iter().map(|e| e.seq).collect();
    assert_eq!(actual_tail, expected_tail);
    assert_eq!(
        slice.next_ancestor,
        Some(target_chain[target_chain.len() - 51])
    );
}

async fn check_reopened_room_concurrency(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    note: &NoteId,
    closed: &notarium_canonical::CollabSessionRecord,
) {
    let open = |owner_id: &str| OpenCollabSession {
        scope: scope.clone(),
        note: note.clone(),
        owner_id: owner_id.to_owned(),
        expected_carrier_rev: closed.carrier_rev_id.clone(),
        expected_lease: Some(closed.lease_epoch),
        expected_lineage: Some(closed.lineage_epoch),
        initial_yrs_snapshot: None,
        allow_fenced_recovery: false,
    };
    let budget = make_budget();
    // With the writer paused, neither deadline expiry nor dropping a pending
    // caller may reopen the persisted room or its corresponding runtime fence.
    let hold = store.acquire_writer_safe_point().await.unwrap();
    let mut short = budget.clone();
    short.remaining = Duration::from_millis(120);
    let stalled = tokio::time::timeout(
        Duration::from_secs(2),
        store.open_collab_session(&short, open("expired")),
    )
    .await
    .expect("room admission exceeded the caller budget")
    .unwrap_err();
    assert!(
        matches!(stalled, PortError::DeadlineExceeded(ref f) if f.effect() == notarium_core::error::CommitEffect::NotCommitted),
        "{stalled:?}"
    );
    let mut abandoned = Box::pin(store.open_collab_session(&budget, open("abandoned")));
    tokio::select! {
        result = &mut abandoned => panic!("unexpected room transition while paused: {result:?}"),
        () = tokio::time::sleep(Duration::from_millis(25)) => {}
    }
    drop(abandoned);
    drop(hold);
    let (a, b) = tokio::join!(
        store.open_collab_session(&budget, open("writer-a")),
        store.open_collab_session(&budget, open("writer-b")),
    );
    assert_ne!(a.is_ok(), b.is_ok(), "a single room has one writer");
    let active = a.or(b).unwrap();
    let writer = active.owner_id.unwrap();
    let append = |seq: u64| AppendCollabUpdate {
        scope: scope.clone(),
        note: note.clone(),
        owner_id: writer.clone(),
        expected_lease: active.lease_epoch,
        expected_lineage: active.lineage_epoch,
        update_seq: seq,
        update_bytes: vec![seq as u8],
    };
    store
        .append_collab_update(&budget, append(1))
        .await
        .unwrap();
    let close = CloseCollabSession {
        unchanged_carrier_digest: None,
        scope: scope.clone(),
        note: note.clone(),
        owner_id: Some(writer.clone()),
        expected_lease: active.lease_epoch,
        expected_lineage: active.lineage_epoch,
        final_yrs_snapshot: None,
        compacted_through_update_seq: None,
        carrier_settlement: None,
    };
    let close_and_append = tokio::join!(
        store.close_collab_session(&budget, close),
        store.append_collab_update(&budget, append(2)),
    );
    let closed_again = close_and_append.0.unwrap();
    assert!(closed_again.carrier_dirty);
    let carrier = "# Collab Doc\n\nClosed settled.\n";
    let edit = patch::plan(
        carrier,
        frontmatter::analyze(carrier, DocClass::UserDoc)
            .unwrap()
            .carrier
            .body,
        vec![(
            CarrierEditOrigin::Body,
            ByteSpan::new(carrier.len(), carrier.len()).unwrap(),
            "unsettled edit".into(),
        )],
    )
    .unwrap();
    assert!(
        store
            .edit_note(
                owner_ctx(scope, owner.clone()),
                next_mutation(
                    scope,
                    owner,
                    EditNote {
                        note: note.clone(),
                        plan: edit
                    }
                )
            )
            .await
            .is_err()
    );
    let mut reopen = open("writer-c");
    reopen.expected_lease = Some(closed_again.lease_epoch);
    assert!(
        store
            .open_collab_session(
                &budget,
                OpenCollabSession {
                    initial_yrs_snapshot: Some(vec![0]),
                    ..reopen.clone()
                }
            )
            .await
            .is_err()
    );
    let active = store.open_collab_session(&budget, reopen).await.unwrap();
    let snapshot = store
        .read_collab_session(None, scope, note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.session.yrs_snapshot_blob, closed.yrs_snapshot_blob);
    assert_eq!(snapshot.updates[0].update_bytes, vec![1]);
    assert_eq!(
        snapshot.updates.len(),
        1 + usize::from(close_and_append.1.is_ok())
    );

    let checkpoint = || CheckpointCollabSession {
        unchanged_carrier_digest: None,
        scope: scope.clone(),
        note: note.clone(),
        owner_id: "writer-c".into(),
        expected_lease: active.lease_epoch,
        expected_lineage: active.lineage_epoch,
        yrs_snapshot: vec![1, 2],
        compacted_through_update_seq: Some(0),
        carrier_settlement: Some(CollabCarrierSettlement {
            actor: notarium_canonical::CollabSettlementActor::writer(
                owner_ctx(scope, owner.clone()).auth().clone(),
            ),
            carrier: "# Collab Doc\n\nClosed settled.\n".into(),
        }),
    };
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            store.checkpoint_collab_session(&budget, checkpoint()),
            store.checkpoint_collab_session(&budget, checkpoint())
        )
    })
    .await
    .expect("overlapping settlements must release the writer");
    assert!(completed.0.is_ok() || completed.1.is_ok());
    let close = CloseCollabSession {
        unchanged_carrier_digest: None,
        scope: scope.clone(),
        note: note.clone(),
        owner_id: Some("writer-c".into()),
        expected_lease: active.lease_epoch,
        expected_lineage: active.lineage_epoch,
        final_yrs_snapshot: None,
        compacted_through_update_seq: None,
        carrier_settlement: None,
    };
    let (closed, _) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            store.close_collab_session(&budget, close),
            store.checkpoint_collab_session(&budget, checkpoint())
        )
    })
    .await
    .expect("checkpoint and close must complete without a lock cycle");
    let closed = closed.unwrap();
    assert_eq!(closed.room_state, CollabRoomState::Closed);
    assert!(!closed.carrier_dirty);
}

async fn run_jobs_and_collab_lifecycle_suite(store: &CanonicalStore, sqlite: bool) {
    let scope = HistoryScope {
        space_id: sample_space_id(0x74),
        incarnation: sample_incarnation(0x74),
    };
    let owner = sample_principal_id(0x14);
    let outsider = sample_principal_id(0x24);
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: sample_folder_id(0x04),
            slug: "jobs-collab".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();

    let pinned = sample_space_id(0x75);
    let owner_context = owner_ctx(&scope, owner.clone());
    let grant = owner_context.auth().spaces()[&scope.space_id].clone();
    let grants = BTreeMap::from([
        (scope.space_id.clone(), grant.clone()),
        (pinned.clone(), grant),
    ]);
    let human = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([8; 16]),
        grants.clone(),
        true,
    ));
    let branch = human
        .for_agent_run(
            sample_run_id(7),
            pinned,
            notarium_core::auth::ChatAudience::Personal,
            grants,
        )
        .unwrap();
    let scoped_agent = SpaceContext::new(branch, scope.clone(), make_budget()).unwrap();
    let chat_request = next_mutation(
        &scope,
        &owner,
        CreateChat {
            thread: sample_thread_id(0x7a),
            kind: ChatThreadKind::Personal,
            owner: owner.clone(),
            project_folder: None,
            title: "Pinned writes".into(),
        },
    );
    assert!(matches!(
        store
            .create_chat(scoped_agent.clone(), chat_request.clone())
            .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let committed_chat = store
        .create_chat(owner_context, chat_request.clone())
        .await
        .unwrap();
    assert_eq!(committed_chat.value.id, chat_request.input.thread);
    assert!(matches!(
        store.create_chat(scoped_agent.clone(), chat_request).await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let outside_pin = store
        .create_job(
            scoped_agent,
            next_mutation(&scope, &owner, ContentJobKind::Reindex),
        )
        .await;
    assert!(matches!(
        outside_pin,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));

    // 1. `ContentJobPort` lifecycle + worker lease steal + purge sanitization:
    let secret_note = sample_note_id(0xB1);
    store
        .create_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: secret_note.clone(),
                    parent: None,
                    slug: "export-secret".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "# Secret Export Note\n\nSensitive.\n".to_owned(),
                },
            ),
        )
        .await
        .unwrap();

    let listed_for = async |class| {
        store
            .archive_job_scopes(
                &make_budget(),
                class,
                None,
                None,
                PageLimit::new(64).unwrap(),
            )
            .await
            .unwrap()
            .scopes
            .contains(&scope)
    };
    use notarium_canonical::ArchiveJobClass;
    assert!(!listed_for(ArchiveJobClass::Export).await);
    assert!(!listed_for(ArchiveJobClass::Import).await);
    let selection = vec![secret_note.clone(), secret_note.clone()];
    let export_create_mutation = next_mutation(
        &scope,
        &owner,
        ContentJobKind::Export {
            notes: selection.clone(),
            encrypted: false,
        },
    );
    let job_export = store
        .create_archive_job(
            with_archive_credential(owner_ctx(&scope, owner.clone())),
            export_create_mutation.clone(),
            Box::new(OkArchiveLease),
        )
        .await
        .expect("create Export job");
    let repeated = store
        .create_archive_job(
            with_archive_credential(owner_ctx(&scope, owner.clone())),
            export_create_mutation.clone(),
            Box::new(OkArchiveLease),
        )
        .await
        .unwrap();
    assert!(!job_export.replayed);
    assert!(repeated.replayed);
    assert_eq!(job_export.receipt, repeated.receipt);
    // Only authorization and ownership deduplicate the selection. The original
    // request still determines command identity, receipt and stored payload.
    let mut shortened = export_create_mutation.clone();
    shortened.input = ContentJobKind::Export {
        notes: vec![secret_note.clone()],
        encrypted: false,
    };
    assert!(matches!(
        store
            .create_archive_job(
                with_archive_credential(owner_ctx(&scope, owner.clone())),
                shortened,
                Box::new(OkArchiveLease),
            )
            .await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
    let job_export = job_export.value;
    assert!(listed_for(ArchiveJobClass::Export).await);
    assert!(!listed_for(ArchiveJobClass::Import).await);
    assert!(
        !store
            .archive_job_scopes(
                &make_budget(),
                ArchiveJobClass::Export,
                Some(&scope.space_id),
                None,
                PageLimit::new(1).unwrap()
            )
            .await
            .unwrap()
            .scopes
            .contains(&scope)
    );
    let source = ArtifactId::from_bytes([0xB2; 16]);
    for maintenance in [
        ContentJobKind::Backup,
        ContentJobKind::Restore {
            artifact: source.clone(),
        },
    ] {
        assert!(matches!(
            store
                .create_job(
                    owner_ctx(&scope, owner.clone()),
                    next_mutation(&scope, &owner, maintenance),
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ));
    }
    let staged_ctx = with_archive_credential(owner_ctx(&scope, owner.clone()));
    let namespace = ContentDigest::from_bytes([0xB2; 32]);
    store
        .reserve_archive_source_upload(&staged_ctx, source.clone(), 16, namespace)
        .await
        .expect("reserve import source");
    store
        .finish_archive_source_upload(
            &staged_ctx,
            notarium_canonical::peers::archive_import::ArchiveObject {
                id: source.clone(),
                kind: notarium_canonical::peers::archive_import::ArchiveObjectKind::Source,
                installation: store.installation_id().clone(),
                scope: scope.clone(),
                namespace,
                bytes: 16,
                digest: ContentDigest::from_bytes([0xB3; 32]),
                segments: Vec::new(),
            },
            Box::new(OkArchiveLease),
        )
        .await
        .expect("finish import source");
    let job_import = store
        .create_archive_job(
            with_archive_credential(owner_ctx(&scope, owner.clone())),
            next_mutation(&scope, &owner, ContentJobKind::Import { artifact: source }),
            Box::new(OkArchiveLease),
        )
        .await
        .expect("create Import job")
        .value;
    let job_reindex = store
        .create_job(
            owner_ctx(&scope, owner.clone()),
            next_mutation(&scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .expect("create Reindex job")
        .value;

    // `get_job` and multi-page `list_jobs` with `KeysetCursor`:
    let fetched_export = store
        .get_job(owner_ctx(&scope, owner.clone()), job_export.id.clone())
        .await
        .expect("get_job");
    assert_eq!(fetched_export.state, JobState::Queued);
    for job in [&job_export, &repeated.value, &fetched_export] {
        assert_eq!(job.total_units, Some(2));
        assert!(matches!(
            &job.kind,
            ContentJobKind::Export { notes, encrypted: false } if notes == &selection
        ));
    }

    let page1 = store
        .list_jobs(
            owner_ctx(&scope, owner.clone()),
            ReadRequest::Open {
                query: JobQuery {
                    states: vec![JobState::Queued],
                    limit: PageLimit::new(2).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .expect("list_jobs page 1");
    assert_eq!(page1.items.len(), 2);
    let cursor = page1.next.expect("has next cursor");

    // Wrong principal reusing cursor fails closed with `CursorScopeMismatch`!
    let outsider_grant = SpaceGrant {
        role: SpaceRole::Editor,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let outsider_ctx = SpaceContext::new(
        EngineAuthContext::for_human(VerifiedHuman::attest(
            outsider,
            GrantId::from_bytes([9u8; 16]),
            BTreeMap::from([(scope.space_id.clone(), outsider_grant)]),
            true,
        )),
        scope.clone(),
        make_budget(),
    )
    .unwrap();
    let bad_cursor_res = store
        .list_jobs(
            outsider_ctx,
            ReadRequest::Continue {
                cursor: cursor.clone(),
            },
        )
        .await;
    assert_validation_err(&bad_cursor_res, ValidationReason::CursorScopeMismatch);

    let retained_cursor = cursor.clone();
    let page2 = store
        .list_jobs(
            owner_ctx(&scope, owner.clone()),
            ReadRequest::Continue { cursor },
        )
        .await
        .expect("list_jobs page 2");
    assert_eq!(page2.items.len(), 1);
    assert!(page2.next.is_none());
    let listed_ids: BTreeSet<JobId> = page1
        .items
        .into_iter()
        .chain(page2.items)
        .map(|j| j.id)
        .collect();
    assert_eq!(
        listed_ids,
        BTreeSet::from([
            job_export.id.clone(),
            job_import.id.clone(),
            job_reindex.id.clone()
        ])
    );

    // Worker claims first job (`job_export`) with a short 1ms lease so we can test expired-lease steal!
    let claim1 = store
        .claim_next_job(&make_budget(), &scope, "worker-1", Duration::from_millis(1))
        .await
        .expect("claim_next_job 1")
        .expect("claimed job 1");
    assert_eq!(claim1.job.id, job_export.id);
    assert_eq!(claim1.job.state, JobState::Running);
    assert_eq!(claim1.attempts, 1);
    let stale = store
        .list_jobs(
            owner_ctx(&scope, owner.clone()),
            ReadRequest::Continue {
                cursor: retained_cursor,
            },
        )
        .await;
    assert_validation_err(&stale, ValidationReason::CursorStale);

    tokio::time::sleep(Duration::from_millis(10)).await;

    // Note: queued jobs come before expired-running or ordered by created_seq! Let's cancel `job_import`
    // and `job_reindex` first so `job_export` (expired running) is stolen cleanly by `worker-2`!
    // First test `cancel_job` with WRONG lease fails closed:
    let bad_cancel = store
        .cancel_job(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CancelJob {
                    job: job_import.id.clone(),
                    expected_lease: LeaseEpoch::new(99).unwrap(),
                },
            ),
        )
        .await;
    assert!(bad_cancel.is_err(), "cancel_job with wrong lease must fail");

    let cancelled_backup = store
        .cancel_job(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CancelJob {
                    job: job_import.id.clone(),
                    expected_lease: job_import.lease,
                },
            ),
        )
        .await
        .expect("cancel backup job")
        .value;
    assert_eq!(cancelled_backup.state, JobState::Cancelled);

    store
        .cancel_job(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CancelJob {
                    job: job_reindex.id.clone(),
                    expected_lease: job_reindex.lease,
                },
            ),
        )
        .await
        .expect("cancel reindex job");

    assert!(listed_for(ArchiveJobClass::Export).await);
    assert!(!listed_for(ArchiveJobClass::Import).await);

    // Expiration alone fences effects, even before the next worker claims it.
    tokio::time::sleep(Duration::from_millis(2)).await;
    let expired_heartbeat = store
        .heartbeat_job_lease(
            &make_budget(),
            &scope,
            &claim1.job.id,
            "worker-1",
            claim1.job.lease,
            Duration::from_secs(30),
            0,
            None,
        )
        .await;
    assert_validation_err(&expired_heartbeat, ValidationReason::InvalidAuthority);
    let expired_completion = store
        .complete_job(
            &make_budget(),
            &scope,
            &claim1.job.id,
            "worker-1",
            claim1.job.lease,
            JobCompletionOutcome::Succeeded {
                completed_units: 1,
                total_units: Some(1),
                artifacts: vec![ArtifactId::from_bytes([0xEE; 16])],
                result_msgpack: None,
            },
        )
        .await;
    assert_validation_err(&expired_completion, ValidationReason::InvalidAuthority);

    // Now `worker-2` steals expired `job_export` (`attempts == 2`, `lease_epoch` incremented)!
    let claim2 = store
        .claim_next_job(&make_budget(), &scope, "worker-2", Duration::from_secs(30))
        .await
        .expect("claim_next_job steal")
        .expect("stolen job");
    assert_eq!(claim2.job.id, job_export.id);
    assert_eq!(claim2.attempts, 2);
    assert!(claim2.job.lease > claim1.job.lease);

    assert!(!listed_for(ArchiveJobClass::Export).await);

    // `heartbeat_job_lease` updates progress without advancing `spaces.last_seq`!
    let progress_cursor = store
        .list_jobs(
            owner_ctx(&scope, owner.clone()),
            ReadRequest::Open {
                query: JobQuery {
                    states: Vec::new(),
                    limit: PageLimit::new(1).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap()
        .next
        .unwrap();
    let seq_before_hb = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let hb_job = store
        .heartbeat_job_lease(
            &make_budget(),
            &scope,
            &claim2.job.id,
            "worker-2",
            claim2.job.lease,
            Duration::from_secs(30),
            5,
            Some(10),
        )
        .await
        .expect("heartbeat_job_lease");
    let seq_after_hb = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert_eq!(
        seq_before_hb, seq_after_hb,
        "heartbeat_job_lease must not advance SpaceSeq"
    );
    assert_eq!(hb_job.completed_units, 5);
    assert_eq!(hb_job.total_units, Some(10));
    let stale = store
        .list_jobs(
            owner_ctx(&scope, owner.clone()),
            ReadRequest::Continue {
                cursor: progress_cursor,
            },
        )
        .await;
    assert_validation_err(&stale, ValidationReason::CursorStale);

    // Complete `job_export` as `Succeeded`:
    let art_id = ArtifactId::from_bytes([0xCC; 16]);
    let completed = store
        .complete_job(
            &make_budget(),
            &scope,
            &claim2.job.id,
            "worker-2",
            claim2.job.lease,
            JobCompletionOutcome::Succeeded {
                completed_units: 10,
                total_units: Some(10),
                artifacts: vec![art_id.clone()],
                result_msgpack: Some(vec![0x91, 0x01]),
            },
        )
        .await
        .expect("complete_job")
        .value;
    assert_eq!(completed.state, JobState::Succeeded);
    assert_eq!(completed.artifacts, vec![art_id.clone()]);
    let pre_purge_art_rows = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM content_jobs WHERE space_id = '{}' AND job_id = '{}' AND artifacts_json LIKE '%{}%'",
                scope.space_id.as_str(),
                job_export.id.as_str(),
                art_id.as_str(),
            ),
        )
        .await
        .expect("check raw artifacts_json before purge");
    assert_eq!(
        pre_purge_art_rows, 1,
        "persisted content_jobs.artifacts_json must contain artifact ID before purge"
    );

    // Purge `secret_note` -> `job_export` payload & `command_receipts` are sanitized so `secret_note` is gone!
    store
        .delete_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                DeleteNote {
                    note: secret_note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .expect("purge secret_note");

    let post_purge_empty_rows = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM content_jobs WHERE space_id = '{}' AND job_id = '{}' AND artifacts_json = '[]'",
                scope.space_id.as_str(),
                job_export.id.as_str(),
            ),
        )
        .await
        .expect("check raw artifacts_json = '[]' after purge");
    assert_eq!(
        post_purge_empty_rows, 1,
        "hard-purge must physically overwrite persisted content_jobs.artifacts_json to '[]'"
    );
    let post_purge_leaked_rows = store
        .execute_diagnostic_read_sql_for_test(
            None,
            &format!(
                "SELECT COUNT(*) FROM content_jobs WHERE space_id = '{}' AND job_id = '{}' AND artifacts_json LIKE '%{}%'",
                scope.space_id.as_str(),
                job_export.id.as_str(),
                art_id.as_str(),
            ),
        )
        .await
        .expect("check raw artifacts_json does not retain artifact ID after purge");
    assert_eq!(
        post_purge_leaked_rows, 0,
        "hard-purge must physically erase artifact ID from content_jobs.artifacts_json"
    );

    let sanitized_export = store
        .get_job(owner_ctx(&scope, owner.clone()), job_export.id.clone())
        .await
        .expect("get_job after purge");
    assert!(
        sanitized_export.artifacts.is_empty(),
        "hard-purge must clear persisted content_jobs.artifacts_json"
    );
    match sanitized_export.kind {
        ContentJobKind::Export { notes, encrypted } => {
            assert!(
                !notes.contains(&secret_note),
                "purged NoteId must be scrubbed from Export job payload"
            );
            assert!(
                encrypted,
                "erased Export job must be marked encrypted=true after hard-purge"
            );
        }
        other => panic!("expected Export job kind, got {other:?}"),
    }
    // Replaying the purged `create_archive_job` mutation with the purged `secret_note` fails closed
    // with `ResourceNotFound` (preventing purged note existence probes).
    let replayed_create = store
        .create_archive_job(
            with_archive_credential(owner_ctx(&scope, owner.clone())),
            export_create_mutation,
            Box::new(OkArchiveLease),
        )
        .await;
    assert!(
        matches!(
            replayed_create,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "replaying create_job referencing a purged note must fail closed ResourceNotFound, got {replayed_create:?}"
    );

    // Verify `cancel_job` sanitized receipt replay preserves `encrypted == true` and empty
    // notes after hard-purge, while rejecting callers without `DocClass::EncryptedNote`.
    let secret_note_2 = sample_note_id(0xB4);
    store
        .create_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    note: secret_note_2.clone(),
                    parent: None,
                    slug: "secret-export-2".into(),
                    folder_page: false,
                    class: DocClass::UserDoc,
                    carrier: "# Secret Export Note 2\n\nSensitive.\n".to_owned(),
                },
            ),
        )
        .await
        .unwrap();
    let job_export_to_cancel = store
        .create_archive_job(
            with_archive_credential(owner_ctx(&scope, owner.clone())),
            next_mutation(
                &scope,
                &owner,
                ContentJobKind::Export {
                    notes: vec![secret_note_2.clone()],
                    encrypted: false,
                },
            ),
            Box::new(OkArchiveLease),
        )
        .await
        .expect("create second export job for cancel replay")
        .value;
    let cancel_export_mutation = next_mutation(
        &scope,
        &owner,
        CancelJob {
            job: job_export_to_cancel.id.clone(),
            expected_lease: job_export_to_cancel.lease,
        },
    );
    store
        .cancel_job(
            owner_ctx(&scope, owner.clone()),
            cancel_export_mutation.clone(),
        )
        .await
        .expect("cancel second export job");
    store
        .delete_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                DeleteNote {
                    note: secret_note_2,
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .expect("purge secret_note_2");
    let replayed_cancel = store
        .cancel_job(
            owner_ctx(&scope, owner.clone()),
            cancel_export_mutation.clone(),
        )
        .await
        .expect("replay sanitized cancel_job receipt");
    assert!(replayed_cancel.replayed);
    match replayed_cancel.value.kind {
        ContentJobKind::Export { notes, encrypted } => {
            assert!(notes.is_empty());
            assert!(
                encrypted,
                "sanitized cancel_job receipt must record encrypted=true"
            );
        }
        other => panic!("expected sanitized Export receipt on cancel replay, got {other:?}"),
    }

    // A caller without `DocClass::EncryptedNote` cannot read or list the erased Export job,
    // and heartbeating a hidden running encrypted Export job must NOT invalidate their cursor.
    let mut non_enc_classes = DocClass::all();
    non_enc_classes.remove(&DocClass::EncryptedNote);
    let no_enc_ctx = || {
        SpaceContext::new(
            EngineAuthContext::for_human(VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([0xEE; 16]),
                BTreeMap::from([(
                    scope.space_id.clone(),
                    SpaceGrant {
                        role: SpaceRole::Owner,
                        read_classes: non_enc_classes.clone(),
                        write_classes: non_enc_classes.clone(),
                        project_root: None,
                    },
                )]),
                false,
            )),
            scope.clone(),
            make_budget(),
        )
        .unwrap()
    };
    let hidden_get = store.get_job(no_enc_ctx(), job_export.id.clone()).await;
    assert!(
        matches!(
            hidden_get,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "non-EncryptedNote caller must get ResourceNotFound for erased Export job, got {hidden_get:?}"
    );
    let hidden_cancel_replay = store.cancel_job(no_enc_ctx(), cancel_export_mutation).await;
    assert!(
        matches!(
            hidden_cancel_replay,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "non-EncryptedNote caller must get ResourceNotFound on erased cancel_job receipt replay, got {hidden_cancel_replay:?}"
    );
    let listed_no_enc = store
        .list_jobs(
            no_enc_ctx(),
            ReadRequest::Open {
                query: JobQuery {
                    states: Vec::new(),
                    limit: PageLimit::new(20).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .expect("list_jobs without EncryptedNote");
    assert!(
        listed_no_enc.items.iter().all(|j| j.id != job_export.id),
        "erased Export job must be omitted from non-EncryptedNote list_jobs"
    );

    // Queue + claim a hidden encrypted Export and a visible Reindex job, then verify
    // heartbeat on the hidden job does NOT stale `no_enc_ctx`'s cursor whereas
    // heartbeat on the visible Reindex job DOES stale it.
    let hidden_running_export = store
        .create_archive_job(
            with_archive_credential(owner_ctx(&scope, owner.clone())),
            next_mutation(
                &scope,
                &owner,
                ContentJobKind::Export {
                    notes: Vec::new(),
                    encrypted: true,
                },
            ),
            Box::new(OkArchiveLease),
        )
        .await
        .expect("create encrypted export")
        .value;
    let visible_running_reindex = store
        .create_job(
            owner_ctx(&scope, owner.clone()),
            next_mutation(&scope, &owner, ContentJobKind::Reindex),
        )
        .await
        .expect("create visible reindex")
        .value;
    let claimed_a = store
        .claim_next_job(&make_budget(), &scope, "worker-hb", Duration::from_secs(30))
        .await
        .unwrap()
        .unwrap();
    let claimed_b = store
        .claim_next_job(&make_budget(), &scope, "worker-hb", Duration::from_secs(30))
        .await
        .unwrap()
        .unwrap();
    let (hidden_claim, visible_claim) = if claimed_a.job.id == hidden_running_export.id {
        (claimed_a, claimed_b)
    } else {
        (claimed_b, claimed_a)
    };
    assert_eq!(hidden_claim.job.id, hidden_running_export.id);
    assert_eq!(visible_claim.job.id, visible_running_reindex.id);

    let no_enc_cursor = store
        .list_jobs(
            no_enc_ctx(),
            ReadRequest::Open {
                query: JobQuery {
                    states: Vec::new(),
                    limit: PageLimit::new(1).unwrap(),
                },
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap()
        .next
        .expect("non-EncryptedNote caller has >1 visible job");
    store
        .heartbeat_job_lease(
            &make_budget(),
            &scope,
            &hidden_claim.job.id,
            "worker-hb",
            hidden_claim.job.lease,
            Duration::from_secs(30),
            3,
            Some(10),
        )
        .await
        .expect("heartbeat hidden encrypted export");
    let still_valid = store
        .list_jobs(
            no_enc_ctx(),
            ReadRequest::Continue {
                cursor: no_enc_cursor.clone(),
            },
        )
        .await;
    assert!(
        still_valid.is_ok(),
        "heartbeating a hidden encrypted export must not stale a non-EncryptedNote list_jobs cursor: {still_valid:?}"
    );
    store
        .heartbeat_job_lease(
            &make_budget(),
            &scope,
            &visible_claim.job.id,
            "worker-hb",
            visible_claim.job.lease,
            Duration::from_secs(30),
            2,
            Some(5),
        )
        .await
        .expect("heartbeat visible reindex");
    let now_stale = store
        .list_jobs(
            no_enc_ctx(),
            ReadRequest::Continue {
                cursor: no_enc_cursor,
            },
        )
        .await;
    assert_validation_err(&now_stale, ValidationReason::CursorStale);

    // 2. Collaborative room persistence & `ClosedRoomReservation` fence races:
    let interceptor = Arc::new(TestCollabInterceptor::new(
        Arc::clone(store.room_fences()),
        owner.clone(),
    ));
    let _ = interceptor.store_slot.set(store.clone());
    store
        .register_collab_interceptor(Arc::clone(&interceptor) as Arc<dyn LiveCollabInterceptor>)
        .expect("register collab interceptor");

    let collab_note = sample_note_id(0xC1);
    let initial_carrier = "# Collab Doc\n\nBase line.\n".to_owned();
    let c_rev0 = store
        .create_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: collab_note.clone(),
                    parent: None,
                    slug: "collab-doc".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: initial_carrier.clone(),
                },
            ),
        )
        .await
        .unwrap()
        .value
        .revision;

    // Open collaborative session -> `room_state == Active`.
    let opened = store
        .open_collab_session(
            &make_budget(),
            OpenCollabSession {
                scope: scope.clone(),
                note: collab_note.clone(),
                owner_id: "room-worker-1".to_owned(),
                expected_carrier_rev: c_rev0.clone(),
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: Some(vec![1, 2, 3]),
                allow_fenced_recovery: false,
            },
        )
        .await
        .expect("open_collab_session");
    assert_eq!(opened.room_state, CollabRoomState::Active);

    // Direct `edit_note` while room is active MUST fail closed!
    let make_edit_plan = |base: &str, suffix: &str| {
        let hdr = frontmatter::analyze(base, DocClass::UserDoc).unwrap();
        patch::plan(
            base,
            hdr.carrier.body,
            vec![(
                CarrierEditOrigin::Body,
                ByteSpan::new(base.len(), base.len()).unwrap(),
                suffix.to_owned(),
            )],
        )
        .unwrap()
    };

    let active_edit = store
        .edit_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                EditNote {
                    note: collab_note.clone(),
                    plan: make_edit_plan(&initial_carrier, "blocked\n"),
                },
            ),
        )
        .await;
    assert!(
        active_edit.is_err(),
        "direct edit_note must be blocked while collab room is active"
    );

    // Append incremental Yrs updates (monotonic `update_seq`, wrong lease rejected):
    store
        .append_collab_update(
            &make_budget(),
            AppendCollabUpdate {
                scope: scope.clone(),
                note: collab_note.clone(),
                owner_id: "room-worker-1".to_owned(),
                expected_lease: opened.lease_epoch,
                expected_lineage: opened.lineage_epoch,
                update_seq: 1,
                update_bytes: vec![10, 11],
            },
        )
        .await
        .expect("append update 1");
    store
        .append_collab_update(
            &make_budget(),
            AppendCollabUpdate {
                scope: scope.clone(),
                note: collab_note.clone(),
                owner_id: "room-worker-1".to_owned(),
                expected_lease: opened.lease_epoch,
                expected_lineage: opened.lineage_epoch,
                update_seq: 2,
                update_bytes: vec![20, 21],
            },
        )
        .await
        .expect("append update 2");

    let bad_lease_upd = store
        .append_collab_update(
            &make_budget(),
            AppendCollabUpdate {
                scope: scope.clone(),
                note: collab_note.clone(),
                owner_id: "room-worker-1".to_owned(),
                expected_lease: LeaseEpoch::new(999).unwrap(),
                expected_lineage: opened.lineage_epoch,
                update_seq: 3,
                update_bytes: vec![30],
            },
        )
        .await;
    assert!(bad_lease_upd.is_err());

    let locked_checkpoint = CheckpointCollabSession {
        unchanged_carrier_digest: None,
        scope: scope.clone(),
        note: collab_note.clone(),
        owner_id: "room-worker-1".into(),
        expected_lease: opened.lease_epoch,
        expected_lineage: opened.lineage_epoch,
        yrs_snapshot: vec![9],
        compacted_through_update_seq: Some(1),
        carrier_settlement: Some(CollabCarrierSettlement {
            actor: notarium_canonical::CollabSettlementActor::writer(
                owner_ctx(&scope, owner.clone()).auth().clone(),
            ),
            carrier: "# Locked settlement\n".into(),
        }),
    };
    let before = store
        .read_collab_session(None, &scope, &collab_note)
        .await
        .unwrap()
        .unwrap();
    let before_seq = store.read_space(&scope.space_id).await.unwrap().last_seq;
    for (field, reason) in [
        ("id: spoofed", ValidationReason::ProtectedField),
        ("class: user-doc", ValidationReason::ProtectedField),
        ("space_id: spoofed", ValidationReason::ProtectedField),
        ("folder_id: spoofed", ValidationReason::ProtectedField),
        ("revision_id: spoofed", ValidationReason::ProtectedField),
        ("ability_id: spoofed", ValidationReason::ProtectedField),
        ("__proto__: spoofed", ValidationReason::ForbiddenKey),
        (
            "id: spoofed\nstatus: first\nstatus: again",
            ValidationReason::FmNotWritable,
        ),
    ] {
        let settlement = CollabCarrierSettlement {
            actor: notarium_canonical::CollabSettlementActor::writer(
                owner_ctx(&scope, owner.clone()).auth().clone(),
            ),
            carrier: format!("---\n{field}\n---\nChanged carrier\n"),
        };
        let denied = store
            .checkpoint_collab_session(
                &make_budget(),
                CheckpointCollabSession {
                    carrier_settlement: Some(settlement.clone()),
                    ..locked_checkpoint.clone()
                },
            )
            .await;
        assert_validation_err(&denied, reason);
        let denied = store
            .close_collab_session(
                &make_budget(),
                CloseCollabSession {
                    unchanged_carrier_digest: None,
                    scope: scope.clone(),
                    note: collab_note.clone(),
                    owner_id: Some("room-worker-1".into()),
                    expected_lease: opened.lease_epoch,
                    expected_lineage: opened.lineage_epoch,
                    final_yrs_snapshot: Some(vec![9]),
                    compacted_through_update_seq: Some(1),
                    carrier_settlement: Some(settlement),
                },
            )
            .await;
        assert_validation_err(&denied, reason);
    }
    let unchanged = store
        .read_collab_session(None, &scope, &collab_note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.session, before.session);
    assert_eq!(unchanged.updates, before.updates);
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        before_seq
    );

    if sqlite {
        // Admission to the paused writer proves preflight completed, including deferred staging.
        let pause = store.acquire_writer_safe_point().await.unwrap();
        let mut late = locked_checkpoint.clone();
        let settlement = late.carrier_settlement.as_mut().unwrap();
        let writer = owner_ctx(&scope, owner.clone()).auth().clone();
        let taint = writer.taint().clone();
        settlement.actor = notarium_canonical::CollabSettlementActor::writer(writer);
        settlement.carrier = "# Settlement revoked after staging\n".into();
        let task_store = store.clone();
        let pending = tokio::spawn(async move {
            task_store
                .checkpoint_collab_session(&make_budget(), late)
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !store.has_active_sqlite_writes_for_test().unwrap() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("settlement reached Phase 1");
        taint.mark_external_read();
        drop(pause);
        let denied = pending.await.unwrap();
        assert!(matches!(
            denied,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ));
    }
    let folder = sample_folder_id(0x04);
    store
        .set_folder_write_lock(owner_ctx(&scope, owner.clone()), folder.clone(), true)
        .await
        .unwrap();
    let denied = store
        .checkpoint_collab_session(&make_budget(), locked_checkpoint)
        .await;
    assert!(matches!(
        denied,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    store
        .set_folder_write_lock(owner_ctx(&scope, owner.clone()), folder, false)
        .await
        .unwrap();
    let persisted = store
        .read_collab_session(None, &scope, &collab_note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.session.carrier_rev_id, c_rev0);
    assert_eq!(persisted.updates.len(), 2);

    // Checkpoint session compacting through `update_seq = 1` + settling canonical carrier!
    let settled_carrier_1 = "# Collab Doc\n\nCheckpoint settled.\n".to_owned();
    let ckpt = store
        .checkpoint_collab_session(
            &make_budget(),
            CheckpointCollabSession {
                unchanged_carrier_digest: None,
                scope: scope.clone(),
                note: collab_note.clone(),
                owner_id: "room-worker-1".to_owned(),
                expected_lease: opened.lease_epoch,
                expected_lineage: opened.lineage_epoch,
                yrs_snapshot: vec![9, 9, 9],
                compacted_through_update_seq: Some(1),
                carrier_settlement: Some(CollabCarrierSettlement {
                    actor: notarium_canonical::CollabSettlementActor::writer(
                        owner_ctx(&scope, owner.clone()).auth().clone(),
                    ),
                    carrier: settled_carrier_1.clone(),
                }),
            },
        )
        .await
        .expect("checkpoint_collab_session");
    assert_ne!(ckpt.carrier_rev_id, c_rev0);

    let snap_after_ckpt = store
        .read_collab_session(None, &scope, &collab_note)
        .await
        .unwrap()
        .expect("collab session exists");
    assert_eq!(snap_after_ckpt.updates.len(), 1);
    assert_eq!(snap_after_ckpt.updates[0].update_seq, 2);

    let newest = CheckpointCollabSession {
        unchanged_carrier_digest: None,
        scope: scope.clone(),
        note: collab_note.clone(),
        owner_id: "room-worker-1".into(),
        expected_lease: ckpt.lease_epoch,
        expected_lineage: ckpt.lineage_epoch,
        yrs_snapshot: vec![7, 7],
        compacted_through_update_seq: Some(2),
        carrier_settlement: None,
    };
    let covered = store
        .checkpoint_collab_session(&make_budget(), newest.clone())
        .await
        .unwrap();
    assert_eq!(covered.snapshot_coverage, Some((ckpt.lease_epoch, 2)));
    assert!(covered.carrier_dirty);
    for through in [Some(1), Some(2), None] {
        let stale = CheckpointCollabSession {
            yrs_snapshot: vec![9, 9, 9],
            compacted_through_update_seq: through,
            ..newest.clone()
        };
        assert!(
            store
                .checkpoint_collab_session(&make_budget(), stale)
                .await
                .is_err()
        );
    }
    let stale_close = CloseCollabSession {
        unchanged_carrier_digest: None,
        scope: scope.clone(),
        note: collab_note.clone(),
        owner_id: Some("room-worker-1".into()),
        expected_lease: ckpt.lease_epoch,
        expected_lineage: ckpt.lineage_epoch,
        final_yrs_snapshot: Some(vec![9, 9, 9]),
        compacted_through_update_seq: Some(1),
        carrier_settlement: Some(CollabCarrierSettlement {
            actor: notarium_canonical::CollabSettlementActor::writer(
                owner_ctx(&scope, owner.clone()).auth().clone(),
            ),
            carrier: "# Stale snapshot\n".to_owned(),
        }),
    };
    assert!(
        store
            .close_collab_session(&make_budget(), stale_close)
            .await
            .is_err()
    );
    let persisted = store
        .read_collab_session(None, &scope, &collab_note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.session, covered);
    assert!(persisted.updates.is_empty());

    // Close collaborative session settling final carrier -> `room_state == Closed`, updates cleared!
    let settled_carrier_2 = "# Collab Doc\n\nClosed settled.\n".to_owned();
    let closed = store
        .close_collab_session(
            &make_budget(),
            CloseCollabSession {
                unchanged_carrier_digest: None,
                scope: scope.clone(),
                note: collab_note.clone(),
                owner_id: Some("room-worker-1".to_owned()),
                expected_lease: ckpt.lease_epoch,
                expected_lineage: ckpt.lineage_epoch,
                final_yrs_snapshot: Some(vec![7, 7]),
                compacted_through_update_seq: Some(2),
                carrier_settlement: Some(CollabCarrierSettlement {
                    actor: notarium_canonical::CollabSettlementActor::writer(
                        owner_ctx(&scope, owner.clone()).auth().clone(),
                    ),
                    carrier: settled_carrier_2.clone(),
                }),
            },
        )
        .await
        .expect("close_collab_session");
    assert_eq!(closed.room_state, CollabRoomState::Closed);

    check_reopened_room_concurrency(store, &scope, &owner, &collab_note, &closed).await;

    // Simulate open-room race AFTER `ClosedRoomReservation` is minted -> direct edit MUST fail closed!
    interceptor
        .open_race_after_reserve
        .store(true, Ordering::SeqCst);
    let raced_edit = store
        .edit_note(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                EditNote {
                    note: collab_note.clone(),
                    plan: make_edit_plan(&settled_carrier_2, "raced-edit\n"),
                },
            ),
        )
        .await;
    assert_validation_err(&raced_edit, ValidationReason::SourceMismatch);

    // Close the in-memory fence that `open_race_after_reserve` opened so room is closed again.
    store
        .room_fences()
        .close_room(&scope, &collab_note)
        .await
        .unwrap();

    // Failed closed-room commit (RevisionConflict after reserve) MUST NOT mutate
    // `RoomFenceState.epoch` in memory before SQL commit: a concurrent valid
    // reservation captured before that failed edit remains usable, whereas once
    // a direct write actually commits, any earlier reservation fails with SourceMismatch.
    let direct_edit = next_mutation(
        &scope,
        &owner,
        EditNote {
            note: collab_note.clone(),
            plan: make_edit_plan(&settled_carrier_2, "Direct post-close edit.\n"),
        },
    );
    let RollbackReservation::Closed(res_before_fail) = store
        .room_fences()
        .reserve_rollback(&scope, &collab_note, direct_edit.identity.clone())
        .await
        .unwrap()
    else {
        panic!("expected closed reservation before failing edit");
    };
    let stale_edit = next_mutation(
        &scope,
        &owner,
        EditNote {
            note: collab_note.clone(),
            plan: make_edit_plan(&settled_carrier_2, "Stale post-commit edit.\n"),
        },
    );
    let RollbackReservation::Closed(stale_res) = store
        .room_fences()
        .reserve_rollback(&scope, &collab_note, stale_edit.identity.clone())
        .await
        .unwrap()
    else {
        panic!("expected closed reservation for stale check");
    };

    let failing_edit = next_mutation(
        &scope,
        &owner,
        EditNote {
            note: collab_note.clone(),
            plan: make_edit_plan(&settled_carrier_2, "will-conflict\n"),
        },
    );
    interceptor
        .concurrent_rev_bump_after_reserve
        .store(true, Ordering::SeqCst);
    let failed_res = store
        .edit_note(owner_ctx(&scope, owner.clone()), failing_edit)
        .await;
    assert!(matches!(
        failed_res,
        Err(PortError::Domain(DomainError::RevisionConflict { .. }))
    ));

    // Reusing `res_before_fail` succeeds because the rolled-back `failing_edit`
    // left `RoomFenceState.epoch` untouched, and this committed direct write now
    // bumps both `RoomFenceState.epoch` and persisted `collab_sessions.lineage_epoch`.
    *interceptor
        .override_next_reservation
        .lock()
        .expect("override reservation mutex") = Some(res_before_fail);
    let direct_edit_rev = store
        .edit_note(owner_ctx(&scope, owner.clone()), direct_edit)
        .await
        .expect("closed-room direct edit_note after rolled-back sibling must succeed")
        .value
        .revision;

    // Trying to execute `stale_edit` with `stale_res` minted BEFORE the committed
    // `direct_edit` MUST fail with `SourceMismatch`!
    *interceptor
        .override_next_reservation
        .lock()
        .expect("override reservation mutex") = Some(stale_res);
    let reuse_stale = store
        .edit_note(owner_ctx(&scope, owner.clone()), stale_edit)
        .await;
    assert_validation_err(&reuse_stale, ValidationReason::SourceMismatch);

    let snap_after_direct = store
        .read_collab_session(None, &scope, &collab_note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snap_after_direct.session.carrier_rev_id, direct_edit_rev);
    assert!(
        snap_after_direct.session.lineage_epoch > closed.lineage_epoch,
        "direct closed-room write must advance collab_sessions.lineage_epoch"
    );
    let read_ctx = owner_ctx(&scope, owner);
    let snap_note = store
        .get_note(
            read_ctx.clone(),
            GetNote {
                note: collab_note,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert!(
        snap_note
            .document
            .explicit_read(read_ctx.auth())
            .unwrap()
            .contains("Direct post-close edit.")
    );
    authority::check(store).await;
}

#[tokio::test]
async fn l7_sqlite_chats_jobs_collab_and_crash_fenced_recovery() {
    let temp = TempDataRoot::new("l7-sqlite");
    let config = CanonicalConfig::local_default(sample_installation_id(0x70), temp.data_root());

    let staging_thread = sample_thread_id(0xd4);
    let stale;
    {
        let (store, runtime) = CanonicalRuntime::open(config.clone())
            .await
            .expect("open SQLite canonical runtime");

        // Keep the large independent scenario futures off the test thread stack.
        stale = Box::pin(run_chat_skip_pointers_inline_cas_queue_and_redaction_suite(
            &store,
            QueuePhysical::Local(temp.data_root()),
        ))
        .await;
        Box::pin(run_ten_thousand_entry_chat_dag_read_suite(&store)).await;
        Box::pin(run_jobs_and_collab_lifecycle_suite(&store, true)).await;

        // Leave an active collaborative session open and shut down WITHOUT closing the room
        // to simulate a single-writer SQLite process restart after an unclean termination!
        let crash_scope = HistoryScope {
            space_id: sample_space_id(0x79),
            incarnation: sample_incarnation(0x79),
        };
        let owner = sample_principal_id(0x19);
        store
            .create_space(CreateSpaceSpec {
                space_id: crash_scope.space_id.clone(),
                incarnation: crash_scope.incarnation,
                root_folder_id: sample_folder_id(0x09),
                slug: "crash-fenced".to_owned(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let crash_note = sample_note_id(0xD9);
        let rev0 = store
            .create_note(
                owner_ctx(&crash_scope, owner.clone()),
                next_mutation(
                    &crash_scope,
                    &owner,
                    CreateNote {
                        folder_page: false,
                        note: crash_note.clone(),
                        parent: None,
                        slug: "crash-doc".to_owned(),
                        class: DocClass::UserDoc,
                        carrier: "# Crash Doc\n\nInitial.\n".to_owned(),
                    },
                ),
            )
            .await
            .unwrap()
            .value
            .revision;
        store
            .open_collab_session(
                &make_budget(),
                OpenCollabSession {
                    scope: crash_scope.clone(),
                    note: crash_note,
                    owner_id: "crashed-worker".to_owned(),
                    expected_carrier_rev: rev0,
                    expected_lease: None,
                    expected_lineage: None,
                    initial_yrs_snapshot: Some(vec![42]),
                    allow_fenced_recovery: false,
                },
            )
            .await
            .unwrap();

        store
            .create_chat(
                owner_ctx(&crash_scope, owner.clone()),
                next_mutation(
                    &crash_scope,
                    &owner,
                    CreateChat {
                        thread: staging_thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner.clone(),
                        project_folder: None,
                        title: "Staging provenance".into(),
                    },
                ),
            )
            .await
            .unwrap();
        runtime.shutdown().await.expect("shutdown SQLite runtime");
    }

    // Reopen SQLite runtime: `reconcile_collab_fences_on_startup` must fence the orphaned `'active'` room!
    let (store2, runtime2) = CanonicalRuntime::open(config)
        .await
        .expect("reopen SQLite canonical runtime");
    stale.check(&store2).await;
    let crash_scope = HistoryScope {
        space_id: sample_space_id(0x79),
        incarnation: sample_incarnation(0x79),
    };
    let owner = sample_principal_id(0x19);
    let crash_note = sample_note_id(0xD9);

    let large_body = "same large chat body ".repeat(1700);
    for expected_taint in [false, true] {
        let writer = owner_ctx(&crash_scope, owner.clone());
        if expected_taint {
            writer.auth().taint().mark_external_read();
        }
        let request = next_mutation(
            &crash_scope,
            &owner,
            AppendChat {
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                thread: staging_thread.clone(),
                parent: ThreadEntrySeq::ZERO,
                kind: ChatEntryKind::Human,
                body: ChatInputBody::Text(large_body.clone()),
                referenced_notes: Vec::new(),
                tainted: false,
            },
        );
        let result = store2
            .append_chat(writer.clone(), request.clone())
            .await
            .unwrap();
        assert!(matches!(result.value.body, ChatBody::Blob(_)));
        assert_eq!(result.value.tainted, expected_taint);
        assert_eq!(writer.auth().taint().is_tainted(), expected_taint);
        let fresh = owner_ctx(&crash_scope, owner.clone());
        let replay = store2.append_chat(fresh.clone(), request).await.unwrap();
        assert_eq!(replay.receipt, result.receipt);
        assert_eq!(replay.value.tainted, expected_taint);
        assert_eq!(fresh.auth().taint().is_tainted(), expected_taint);
    }

    let fenced_snap = store2
        .read_collab_session(None, &crash_scope, &crash_note)
        .await
        .unwrap()
        .expect("fenced session exists");
    assert_eq!(fenced_snap.session.room_state, CollabRoomState::Fenced);
    assert_eq!(fenced_snap.session.owner_id, None);
    assert_eq!(fenced_snap.session.lease_epoch, LeaseEpoch::new(2).unwrap());
    assert!(
        store2
            .room_fences()
            .is_room_fenced(&crash_scope.space_id, &crash_note)
    );

    // Direct `edit_note` (even WITHOUT registering a `LiveCollabInterceptor`!) MUST be blocked while `'fenced'`!
    let base = "# Crash Doc\n\nInitial.\n";
    let hdr = frontmatter::analyze(base, DocClass::UserDoc).unwrap();
    let plan = patch::plan(
        base,
        hdr.carrier.body,
        vec![(
            CarrierEditOrigin::Body,
            ByteSpan::new(base.len(), base.len()).unwrap(),
            "Unrecovered overwrite.\n".to_owned(),
        )],
    )
    .unwrap();
    let blocked_fenced_edit = store2
        .edit_note(
            owner_ctx(&crash_scope, owner.clone()),
            next_mutation(
                &crash_scope,
                &owner,
                EditNote {
                    note: crash_note.clone(),
                    plan: plan.clone(),
                },
            ),
        )
        .await;
    assert!(
        blocked_fenced_edit.is_err(),
        "direct edit must fail closed while collab session is fenced"
    );

    // Recover fenced session (`allow_fenced_recovery: true`) and close cleanly with settlement!
    let recovered = store2
        .open_collab_session(
            &make_budget(),
            OpenCollabSession {
                scope: crash_scope.clone(),
                note: crash_note.clone(),
                owner_id: "recovery-worker".to_owned(),
                expected_carrier_rev: fenced_snap.session.carrier_rev_id,
                expected_lease: Some(fenced_snap.session.lease_epoch),
                expected_lineage: Some(fenced_snap.session.lineage_epoch),
                initial_yrs_snapshot: None,
                allow_fenced_recovery: true,
            },
        )
        .await
        .expect("recover fenced collab session");
    assert_eq!(recovered.room_state, CollabRoomState::Active);

    store2
        .close_collab_session(
            &make_budget(),
            CloseCollabSession {
                unchanged_carrier_digest: None,
                scope: crash_scope.clone(),
                note: crash_note.clone(),
                owner_id: Some("recovery-worker".to_owned()),
                expected_lease: recovered.lease_epoch,
                expected_lineage: recovered.lineage_epoch,
                final_yrs_snapshot: Some(vec![42, 43]),
                compacted_through_update_seq: Some(0),
                carrier_settlement: Some(CollabCarrierSettlement {
                    actor: notarium_canonical::CollabSettlementActor::writer(
                        owner_ctx(&crash_scope, owner.clone()).auth().clone(),
                    ),
                    carrier: "# Crash Doc\n\nRecovered cleanly.\n".to_owned(),
                }),
            },
        )
        .await
        .expect("close recovered collab session");

    let final_ctx = owner_ctx(&crash_scope, owner);
    let final_snap = store2
        .get_note(
            final_ctx.clone(),
            GetNote {
                note: crash_note,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        final_snap.document.explicit_read(final_ctx.auth()).unwrap(),
        "# Crash Doc\n\nRecovered cleanly.\n"
    );

    runtime2
        .shutdown()
        .await
        .expect("shutdown reopened SQLite runtime");
}

#[tokio::test]
async fn l7_postgres_s3_chats_jobs_and_collab_parity() {
    let fixtures = StorageTestFixtures::load_required();
    let pg_schema = fixtures.fresh_pg_schema();
    let bucket = fixtures.fresh_s3_bucket("l7");
    let s3_cfg = fixtures.s3_config(&bucket, S3BucketModePolicy::DetectFromBucket);
    admin_ensure_bucket(&s3_cfg, Some("Enabled"))
        .await
        .expect("provision versioned S3 bucket");

    let audit = Arc::new(QueueS3Audit::new(&s3_cfg));
    let config = fixtures.pg_s3_config(sample_installation_id(0x78), &pg_schema, s3_cfg);
    let (store, runtime) =
        CanonicalRuntime::open_with_s3_transport(config.clone(), Some(audit.clone()))
            .await
            .expect("open PG16 + MinIO CE S3 canonical runtime");

    // Opaque staging cursors must paginate identically under a linguistic
    // database collation and the bytewise collation of the default fixture.
    store
        .execute_diagnostic_write_sql_for_test(
            r#"ALTER TABLE blob_references ALTER COLUMN owner_rev_id TYPE TEXT COLLATE "en-US-x-icu""#,
        )
        .await
        .unwrap();
    let stale = Box::pin(run_chat_skip_pointers_inline_cas_queue_and_redaction_suite(
        &store,
        QueuePhysical::S3(&audit),
    ))
    .await;
    Box::pin(run_ten_thousand_entry_chat_dag_read_suite(&store)).await;
    Box::pin(run_jobs_and_collab_lifecycle_suite(&store, false)).await;

    let (successor, successor_runtime) = CanonicalRuntime::open(config).await.unwrap();
    successor
        .advance_space_lease(
            &support::maintenance_ctx(notarium_core::ports::ServicePurpose::Revocation),
            &stale.scope,
            LeaseEpoch::new(2).unwrap(),
        )
        .await
        .unwrap();
    stale.check(&successor).await;
    let scope = HistoryScope {
        space_id: sample_space_id(0x74),
        incarnation: sample_incarnation(0x74),
    };
    let note = sample_note_id(0xc1);
    let session = store
        .read_collab_session(None, &scope, &note)
        .await
        .unwrap()
        .unwrap()
        .session;
    let spec = OpenCollabSession {
        scope: scope.clone(),
        note: note.clone(),
        owner_id: "previous".into(),
        expected_carrier_rev: session.carrier_rev_id,
        expected_lineage: Some(session.lineage_epoch),
        expected_lease: Some(session.lease_epoch),
        initial_yrs_snapshot: None,
        allow_fenced_recovery: false,
    };
    let active = store
        .open_collab_session(&make_budget(), spec.clone())
        .await
        .unwrap();
    let old_update = AppendCollabUpdate {
        scope: scope.clone(),
        note: note.clone(),
        owner_id: "previous".into(),
        expected_lease: active.lease_epoch,
        expected_lineage: active.lineage_epoch,
        update_seq: 1,
        update_bytes: vec![42],
    };
    store
        .append_collab_update(&make_budget(), old_update.clone())
        .await
        .unwrap();
    successor
        .advance_space_lease(
            &support::maintenance_ctx(notarium_core::ports::ServicePurpose::Revocation),
            &scope,
            LeaseEpoch::new(2).unwrap(),
        )
        .await
        .unwrap();
    let stale = store
        .append_collab_update(
            &make_budget(),
            AppendCollabUpdate {
                update_seq: 2,
                ..old_update
            },
        )
        .await;
    assert_validation_err(&stale, ValidationReason::InvalidAuthority);
    let persisted = successor
        .read_collab_session(None, &scope, &note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(persisted.session.room_state, CollabRoomState::Fenced);
    assert_eq!(persisted.updates.last().unwrap().update_bytes, vec![42]);
    assert!(
        successor
            .room_fences()
            .is_room_fenced(&scope.space_id, &note)
    );
    successor
        .open_collab_session(
            &make_budget(),
            OpenCollabSession {
                owner_id: "successor".into(),
                expected_lease: Some(persisted.session.lease_epoch),
                allow_fenced_recovery: true,
                ..spec
            },
        )
        .await
        .unwrap();
    successor_runtime.shutdown().await.unwrap();
    runtime.shutdown().await.expect("shutdown PG+S3 runtime");
    fixtures.drop_pg_schema(&pg_schema).await;
}

#[tokio::test]
async fn rejected_chat_uploads_commit_taint_before_terminal_put() {
    use tokio::{sync::oneshot, time::timeout};

    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let bucket = fixtures.fresh_s3_bucket("chat-discard");
    let s3 = fixtures.s3_config(bucket, S3BucketModePolicy::DetectFromBucket);
    admin_ensure_bucket(&s3, Some("Enabled")).await.unwrap();
    let audit = Arc::new(QueueS3Audit::new(&s3));
    let cfg = fixtures.pg_s3_config(sample_installation_id(177), &schema, s3);
    let (store, runtime) = CanonicalRuntime::open_with_s3_transport(cfg, Some(audit.clone()))
        .await
        .unwrap();
    let actor = sample_principal_id(177);
    let scope = store
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(177),
            incarnation: sample_incarnation(177),
            root_folder_id: sample_folder_id(177),
            slug: "chat-discard".into(),
            kind: SpaceKind::Personal,
            owner: actor.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let thread = sample_thread_id(177);
    let caller = || owner_ctx(&scope, actor.clone());
    let created = store
        .create_chat(
            caller(),
            next_mutation(
                &scope,
                &actor,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: actor.clone(),
                    project_folder: None,
                    title: "Discard".into(),
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let append = |parent, body| {
        next_mutation(
            &scope,
            &actor,
            AppendChat {
                thread: thread.clone(),
                parent,
                kind: ChatEntryKind::Human,
                body: ChatInputBody::Text(body),
                referenced_notes: Vec::new(),
                tainted: false,
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
            },
        )
    };
    let tainted = caller();
    tainted.auth().taint().mark_external_read();
    let mask = tainted.auth().taint().bits();
    let mut head = store
        .append_chat(tainted, append(created.head, "seed".into()))
        .await
        .unwrap()
        .value;
    assert!(head.tainted);
    let input = |expected_leaf, body| SubmitUserChatInput {
        identity: next_mutation(&scope, &actor, ()).identity,
        id: PendingInputId::from_bytes(random_bytes_16()),
        thread: thread.clone(),
        expected_leaf,
        body,
        mentions_agent: false,
    };
    let limit = Duration::from_secs(10);
    for case in ["changed", "conflict", "full"] {
        if case == "full" {
            claim_run(
                &store,
                caller(),
                ChatAudience::Personal,
                &thread,
                &sample_run_id(177),
                head.seq,
            )
            .await;
            for n in 0..15 {
                assert!(matches!(
                    store
                        .submit_user_chat_input(caller(), input(head.seq, format!("slot {n}")))
                        .await
                        .unwrap(),
                    SubmitUserChatOutcome::Queued(_)
                ));
            }
        }
        let ctx = caller();
        assert_eq!(ctx.auth().taint().bits(), 0);
        let body = format!("{case}-{}", "x".repeat(33_000));
        let prepared = store.prepare_blob(body.as_bytes()).unwrap();
        let hash = blake3::hash(&prepared.s3_parts()[0].compressed);
        let (reached, marker) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        *audit.marker.lock().unwrap() = Some(PausedMarker { reached, resume });
        if case == "conflict" {
            let mut request = append(head.seq, body);
            request.preconditions.revision = Some(created.revision.clone());
            assert_eq!(
                timeout(limit, store.append_chat(ctx.clone(), request))
                    .await
                    .expect("append waited for retirement")
                    .unwrap_err(),
                PortError::Domain(DomainError::RevisionConflict {
                    current: head.thread_revision.clone().unwrap(),
                    lineage: None,
                })
            );
        } else {
            // Change the admission decision after preflight but before the writer.
            let (reached, uploaded) = oneshot::channel();
            let (proceed, resume) = oneshot::channel();
            *audit.takeover.lock().unwrap() = Some(PausedQueuePut {
                hash,
                uploaded: true,
                reached,
                resume,
            });
            let mut submit = store.submit_user_chat_input(ctx.clone(), input(head.seq, body));
            tokio::select! {
                result = &mut submit => panic!("missing data PUT: {result:?}"),
                result = timeout(limit, uploaded) => { result.unwrap().unwrap(); }
            }
            if case == "changed" {
                head = store
                    .append_chat(caller(), append(head.seq, "advance".into()))
                    .await
                    .unwrap()
                    .value;
            } else {
                assert!(matches!(
                    store
                        .submit_user_chat_input(caller(), input(head.seq, "last slot".into()))
                        .await
                        .unwrap(),
                    SubmitUserChatOutcome::Queued(_)
                ));
            }
            proceed.send(()).unwrap();
            let outcome = timeout(limit, submit)
                .await
                .expect("submission waited for retirement")
                .unwrap();
            match case {
                "changed" => assert!(matches!(outcome, SubmitUserChatOutcome::Changed)),
                "full" => assert!(matches!(outcome, SubmitUserChatOutcome::Full { limit: 16 })),
                _ => unreachable!(),
            }
        }
        assert_eq!(ctx.auth().taint().bits(), mask, "{case}");
        let key = timeout(limit, marker).await.unwrap().unwrap();
        assert!(audit.puts.lock().unwrap().contains(&(hash, key.clone())));
        assert_eq!(
            store
                .execute_diagnostic_read_sql_for_test(None, "SELECT COUNT(*) FROM blob_references")
                .await
                .unwrap(),
            0
        );
        release.send(()).unwrap();
        wait_for_discard(&store, &scope, &prepared, &key).await;
    }
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn l7_queue_takeover_fences_delayed_s3_uploads_and_preserves_new_owner() {
    for (versioned, uploaded, enable_at_cut) in [
        (false, false, false),
        (false, true, false),
        (true, false, false),
        (true, true, false),
        (false, true, true),
    ] {
        exercise_interrupted_queue_upload(versioned, uploaded, enable_at_cut, false).await;
    }
}

#[tokio::test]
async fn l7_queue_cancelled_upload_retires_on_the_same_lease_while_backup_holds() {
    for (versioned, uploaded) in [(false, false), (true, true)] {
        exercise_interrupted_queue_upload(versioned, uploaded, false, true).await;
    }
}

async fn exercise_interrupted_queue_upload(
    versioned: bool,
    uploaded: bool,
    enable_at_cut: bool,
    cancel: bool,
) {
    use notarium_core::{
        ids::BackupId,
        ports::{BackupParticipantPort, ServicePurpose},
    };
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let bucket = fixtures.fresh_s3_bucket("queue-takeover");
    let s3 = fixtures.s3_config(&bucket, S3BucketModePolicy::DetectFromBucket);
    admin_ensure_bucket(&s3, versioned.then_some("Enabled"))
        .await
        .unwrap();
    let audit = Arc::new(QueueS3Audit::new(&s3));
    let cfg = fixtures.pg_s3_config(
        sample_installation_id(if cancel { 0xaf } else { 0xad }),
        &schema,
        s3.clone(),
    );
    let (old, rt) = CanonicalRuntime::open_with_s3_transport(cfg.clone(), Some(audit.clone()))
        .await
        .unwrap();
    let actor = sample_principal_id(0xad);
    let epoch = LeaseEpoch::new(1).unwrap();
    let scope = old
        .create_space(CreateSpaceSpec {
            space_id: sample_space_id(0xad),
            incarnation: sample_incarnation(0xad),
            root_folder_id: sample_folder_id(0xad),
            slug: "queued".into(),
            kind: SpaceKind::Personal,
            owner: actor.clone(),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap()
        .scope;
    let thread = sample_thread_id(0xad);
    old.create_chat(
        owner_ctx(&scope, actor.clone()),
        next_mutation(
            &scope,
            &actor,
            CreateChat {
                thread: thread.clone(),
                kind: ChatThreadKind::Personal,
                owner: actor.clone(),
                project_folder: None,
                title: "Queue".into(),
            },
        ),
    )
    .await
    .unwrap();
    let old_run = sample_run_id(0xad);
    let new_run = sample_run_id(0xae);
    claim_run(
        &old,
        owner_ctx(&scope, actor.clone()),
        ChatAudience::Personal,
        &thread,
        &old_run,
        ThreadEntrySeq::ZERO,
    )
    .await;
    let body = "payload spanning queue takeover".repeat(1100);
    let prepared = old.prepare_blob(body.as_bytes()).unwrap();
    let (reached, until_put) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    *audit.takeover.lock().unwrap() = Some(PausedQueuePut {
        hash: blake3::hash(&prepared.s3_parts()[0].compressed),
        uploaded,
        reached,
        resume,
    });
    let input = |id| SubmitUserChatInput {
        identity: next_mutation(&scope, &actor, ()).identity,
        id: PendingInputId::from_bytes([id; 16]),
        thread: thread.clone(),
        expected_leaf: ThreadEntrySeq::ZERO,
        body: body.clone(),
        mentions_agent: false,
    };
    let backup_hold = if cancel {
        let mut backup = old
            .prepare(
                support::maintenance_ctx(ServicePurpose::Backup),
                BackupId::from_bytes([0x62; 16]),
                old.default_backup_budget(),
            )
            .await
            .unwrap();
        let hold = backup.acquire_hold().await.unwrap();
        Some((backup, hold))
    } else {
        None
    };
    let lease_owner = old.clone();
    let old_ctx = owner_ctx(&scope, actor.clone());
    let cancellation = old_ctx.budget.cancellation.clone();
    let old_req = input(0xe1);
    let old_task = tokio::spawn(async move { old.submit_user_chat_input(old_ctx, old_req).await });
    let (key, version_id) = tokio::time::timeout(Duration::from_secs(10), until_put)
        .await
        .unwrap()
        .unwrap();
    if enable_at_cut {
        notarium_canonical::blobs::s3::admin_set_bucket_versioning(&s3, "Enabled")
            .await
            .unwrap();
    }
    let (current, current_rt) = if cancel {
        (lease_owner, None)
    } else {
        let (current, current_rt) =
            CanonicalRuntime::open_with_s3_transport(cfg, Some(audit.clone()))
                .await
                .unwrap();
        let lease_result = current
            .advance_space_lease(
                &support::maintenance_ctx(ServicePurpose::Revocation),
                &scope,
                epoch.checked_next().unwrap(),
            )
            .await;
        if enable_at_cut {
            // v1.0 bucket mode is immutable: enabling versioning mid-flight over an
            // unversioned object must fail closed without `?versionId=null` deletes.
            assert!(
                lease_result.is_err(),
                "mid-flight Unversioned -> Enabled transition must fail closed"
            );
            let _ = release.send(());
            let _ = old_task.await;
            drop(current);
            current_rt.shutdown().await.unwrap();
            drop(lease_owner);
            rt.shutdown().await.unwrap();
            fixtures.drop_pg_schema(&schema).await;
            return;
        }
        lease_result.unwrap();
        assert_eq!(
            current
                .recover_active_run(
                    owner_ctx(&scope, actor.clone()),
                    ChatRunRequest {
                        thread: thread.clone(),
                        expected_run: old_run.clone(),
                    }
                )
                .await
                .unwrap()
                .outcome,
            FinishChatRunOutcome::Cleared,
        );
        claim_run(
            &current,
            owner_ctx(&scope, actor.clone()),
            ChatAudience::Personal,
            &thread,
            &new_run,
            ThreadEntrySeq::ZERO,
        )
        .await;
        (current, Some(current_rt))
    };
    let accepted = current
        .submit_user_chat_input(owner_ctx(&scope, actor.clone()), input(0xe2))
        .await
        .unwrap();
    assert!(matches!(accepted, SubmitUserChatOutcome::Queued(_)));
    if cancel {
        if uploaded {
            old_task.abort();
            assert!(old_task.await.unwrap_err().is_cancelled());
        } else {
            cancellation.cancel();
            let result = tokio::time::timeout(Duration::from_secs(5), old_task)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(result, Err(PortError::Cancelled(_))));
        }
        assert!(release.send(()).is_err());
        // Observe completion on the original lease and with the original hold still active.
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let pending = current
                    .execute_diagnostic_read_sql_for_test(
                        None,
                        "SELECT COUNT(*) FROM blob_retirements WHERE status='pending'",
                    )
                    .await
                    .unwrap();
                if pending == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        let (backup, hold) = backup_hold.unwrap();
        hold.release().await.unwrap();
        drop(backup);
        let mut next = current
            .prepare(
                support::maintenance_ctx(ServicePurpose::Backup),
                BackupId::from_bytes([0x63; 16]),
                current.default_backup_budget(),
            )
            .await
            .unwrap();
        next.acquire_hold().await.unwrap().release().await.unwrap();
        assert_eq!(
            current
                .read_space(&scope.space_id)
                .await
                .unwrap()
                .active_epoch,
            epoch
        );
    } else {
        release.send(()).unwrap();
        assert!(old_task.await.unwrap().is_err());
    }
    let get = |version: Option<String>| S3RawRequest {
        method: http::Method::GET,
        key: Some(key.clone()),
        query: version
            .into_iter()
            .map(|v| ("versionId".into(), v))
            .collect(),
        headers: vec![],
        body: bytes::Bytes::new(),
    };
    let marker = audit.origin.send(get(None)).await.unwrap();
    assert_eq!(marker.status, 200);
    assert!(TerminalMarkerMeta::is_terminal_marker(&marker.body));
    if uploaded && versioned {
        let old_version = version_id.unwrap();
        assert_eq!(
            audit
                .origin
                .send(get(Some(old_version)))
                .await
                .unwrap()
                .status,
            404
        );
    }
    assert_eq!(
        current
            .read_verified_blob(&scope, prepared.digest())
            .await
            .unwrap(),
        body.as_bytes()
    );
    assert_eq!(
        current
            .execute_diagnostic_read_sql_for_test(
                None,
                "SELECT COUNT(*) FROM blob_references WHERE owner_kind='chat_pending_input'"
            )
            .await
            .unwrap(),
        1
    );
    if let Some(current_rt) = current_rt {
        current_rt.shutdown().await.unwrap();
    }
    rt.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn chat_receipts_preserve_body_and_reference_boundaries() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for postgres in [false, true] {
        let root = TempDataRoot::new("chat-reference-identity");
        let installation = sample_installation_id(0x64);
        let cfg = if postgres {
            fixtures.open_pg_s3_config(installation, &schema).await
        } else {
            CanonicalConfig::local_default(installation, root.data_root())
        };
        let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
        let scope = HistoryScope {
            space_id: sample_space_id(0x64),
            incarnation: sample_incarnation(0x64),
        };
        let owner = sample_principal_id(0x64);
        store
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: sample_folder_id(0x64),
                slug: "receipts".into(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let ctx = owner_ctx(&scope, owner.clone());
        let note = sample_note_id(0x64);
        store
            .create_note(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: None,
                        slug: "report".into(),
                        class: DocClass::UserDoc,
                        carrier: "Report.\n".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let thread = sample_thread_id(0x64);
        store
            .create_chat(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner.clone(),
                        project_folder: None,
                        title: "Notes".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let request = next_mutation(
            &scope,
            &owner,
            AppendChat {
                tool_calls: Vec::new(),
                compacts_through: None,
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
                thread: thread.clone(),
                parent: ThreadEntrySeq::ZERO,
                kind: ChatEntryKind::Human,
                body: ChatInputBody::Text("Report: ".into()),
                referenced_notes: vec![NoteRef {
                    space_id: scope.space_id.clone(),
                    note_id: note.clone(),
                }],
                tainted: false,
            },
        );
        let appended = store
            .append_chat(ctx.clone(), request.clone())
            .await
            .unwrap();
        let mut inline = request.clone();
        inline.input.referenced_notes.clear();
        inline.input.body = ChatInputBody::Text(format!(
            "Report: {}{}",
            scope.space_id.as_str(),
            note.as_str()
        ));
        assert!(matches!(
            store.append_chat(ctx.clone(), inline.clone()).await,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ));
        let exact = store
            .append_chat(ctx.clone(), request.clone())
            .await
            .unwrap();
        assert_eq!(exact.receipt, appended.receipt);
        assert_eq!(exact.value.referenced_notes, request.input.referenced_notes);
        assert_eq!(
            store.read_space(&scope.space_id).await.unwrap().last_seq,
            appended.receipt.seq()
        );
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn batched_chat_search_hydration_handles_multi_thread_deep_chains_and_branches() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    for postgres in [false, true] {
        let root = TempDataRoot::new("chat-search-batched-hydration");
        let installation = sample_installation_id(0x65);
        let cfg = if postgres {
            fixtures.open_pg_s3_config(installation, &schema).await
        } else {
            CanonicalConfig::local_default(installation, root.data_root())
        };
        let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
        let scope = HistoryScope {
            space_id: sample_space_id(0x65),
            incarnation: sample_incarnation(0x65),
        };
        let owner = sample_principal_id(0x65);
        store
            .create_space(CreateSpaceSpec {
                space_id: scope.space_id.clone(),
                incarnation: scope.incarnation,
                root_folder_id: sample_folder_id(0x65),
                slug: "batched-chat-search".into(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap();
        let ctx = owner_ctx(&scope, owner.clone());

        let t1 = sample_thread_id(0x71);
        let t2 = sample_thread_id(0x72);
        let t3 = sample_thread_id(0x73);
        for (thread, title) in [
            (&t1, "Deep Thread"),
            (&t2, "Redacted Thread"),
            (&t3, "Short Thread"),
        ] {
            store
                .create_chat(
                    ctx.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        CreateChat {
                            thread: thread.clone(),
                            kind: ChatThreadKind::Personal,
                            owner: owner.clone(),
                            project_folder: None,
                            title: title.into(),
                        },
                    ),
                )
                .await
                .unwrap();
        }

        // Thread 1: build depth 0..=19 (crossing anc_16_seq) plus an orphaned
        // sibling branch off entry 3 so active head_leaf_seq is entry 20.
        let mut parent = ThreadEntrySeq::ZERO;
        let mut t1_e1 = ThreadEntrySeq::ZERO;
        let mut t1_e3 = ThreadEntrySeq::ZERO;
        for step in 1..=3u32 {
            let entry = store
                .append_chat(
                    ctx.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        AppendChat {
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            thread: t1.clone(),
                            parent,
                            kind: ChatEntryKind::Human,
                            body: ChatInputBody::Text(format!("t1 entry {step}")),
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .unwrap()
                .value;
            if step == 1 {
                t1_e1 = entry.seq;
            }
            if step == 3 {
                t1_e3 = entry.seq;
            }
            parent = entry.seq;
        }
        let t1_orphan = store
            .append_chat(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        thread: t1.clone(),
                        parent: t1_e3,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("t1 orphaned sibling".into()),
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value
            .seq;
        parent = t1_e3;
        for step in 4..=20u32 {
            parent = store
                .append_chat(
                    ctx.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        AppendChat {
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            thread: t1.clone(),
                            parent,
                            kind: ChatEntryKind::Human,
                            body: ChatInputBody::Text(format!("t1 entry {step}")),
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .unwrap()
                .value
                .seq;
        }

        // Thread 2: 5 entries with entry 2 redacted.
        let mut t2_parent = ThreadEntrySeq::ZERO;
        let mut t2_e1 = ThreadEntrySeq::ZERO;
        let mut t2_e2 = ThreadEntrySeq::ZERO;
        for step in 1..=5u32 {
            let entry = store
                .append_chat(
                    ctx.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        AppendChat {
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            thread: t2.clone(),
                            parent: t2_parent,
                            kind: ChatEntryKind::Human,
                            body: ChatInputBody::Text(format!("t2 entry {step}")),
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .unwrap()
                .value;
            if step == 1 {
                t2_e1 = entry.seq;
            }
            if step == 2 {
                t2_e2 = entry.seq;
            }
            t2_parent = entry.seq;
        }
        let t2_head = store
            .read_chat(
                ctx.clone(),
                ChatRead {
                    thread: t2.clone(),
                    leaf: t2_parent,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(2).unwrap(),
                },
            )
            .await
            .unwrap()
            .thread;
        store
            .redact_chat_entry(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    RedactChatEntry {
                        thread: t2.clone(),
                        entry: t2_e2,
                        expected_thread_revision: t2_head.revision,
                    },
                ),
            )
            .await
            .unwrap();

        // Thread 3: 4 entries.
        let mut t3_parent = ThreadEntrySeq::ZERO;
        let mut t3_e2 = ThreadEntrySeq::ZERO;
        for step in 1..=4u32 {
            let entry = append_as_run(
                &store,
                ctx.clone(),
                ChatAudience::Personal,
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        tool_calls: Vec::new(),
                        compacts_through: None,
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                        thread: t3.clone(),
                        parent: t3_parent,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text(format!("t3 entry {step}")),
                        referenced_notes: Vec::new(),
                        tainted: false,
                    },
                ),
            )
            .await
            .0
            .value;
            if step == 2 {
                t3_e2 = entry.seq;
            }
            t3_parent = entry.seq;
        }
        let t3_tip = t3_parent;

        let candidates = vec![
            (t1.clone(), t1_e1),
            (t1.clone(), t1_orphan),
            (t2.clone(), t2_e2),
            (t2.clone(), t2_e1),
            (t3.clone(), t3_tip),
            (t3.clone(), t3_e2),
        ];

        let visible = store
            .visible_chat_hit_keys(&ctx, &candidates, None)
            .await
            .unwrap();
        assert_eq!(
            visible,
            vec![
                (t1.clone(), t1_e1),
                (t2.clone(), t2_e1),
                (t3.clone(), t3_tip),
                (t3.clone(), t3_e2),
            ]
        );

        let (page, truncated) = store
            .hydrate_live_visible_chat_hits(&ctx, &candidates, PageLimit::new(2).unwrap())
            .await
            .unwrap();
        assert!(truncated);
        assert_eq!(page.len(), 2);
        assert_eq!(
            (&page[0].thread, page[0].entry, page[0].text.as_str()),
            (&t1, t1_e1, "t1 entry 1")
        );
        assert_eq!(
            (&page[1].thread, page[1].entry, page[1].text.as_str()),
            (&t2, t2_e1, "t2 entry 1")
        );

        let (full, truncated_full) = store
            .hydrate_live_visible_chat_hits(&ctx, &candidates, PageLimit::new(4).unwrap())
            .await
            .unwrap();
        assert!(!truncated_full);
        assert_eq!(
            full.iter()
                .map(|hit| (hit.thread.clone(), hit.entry, hit.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (t1.clone(), t1_e1, "t1 entry 1"),
                (t2.clone(), t2_e1, "t2 entry 1"),
                (t3.clone(), t3_tip, "t3 entry 4"),
                (t3.clone(), t3_e2, "t3 entry 2"),
            ]
        );

        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn chat_hydration_rejects_oversized_blob_before_decompression() {
    let temp = TempDataRoot::new("chat-hydration-budget-cap");
    let cfg = CanonicalConfig::local_default(sample_installation_id(0x66), temp.data_root());
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    let scope = HistoryScope {
        space_id: sample_space_id(0x66),
        incarnation: sample_incarnation(0x66),
    };
    let owner = sample_principal_id(0x66);
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: sample_folder_id(0x66),
            slug: "hydrate-cap".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let ctx = owner_ctx(&scope, owner.clone());
    let thread = sample_thread_id(0x66);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Hydration cap".into(),
                },
            ),
        )
        .await
        .unwrap();
    let body = "b".repeat(ChatInputBody::INLINE_MAX_BYTES as usize + 128);
    let entry = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text(body),
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    assert!(matches!(entry.body, ChatBody::Blob(_)));

    // Inflate `blob_catalog.raw_size` past the 16 MiB per-read chat hydration budget:
    // `read_chat_contents` must reject with `BudgetExceeded` before decompressing.
    let updated = store
        .execute_diagnostic_write_sql_for_test(
            "UPDATE blob_catalog SET raw_size = 20971520 WHERE space_id = (SELECT space_id FROM spaces LIMIT 1)",
        )
        .await
        .unwrap();
    assert_eq!(updated, 1);

    let res = store
        .read_chat_contents(
            ctx,
            notarium_core::ports::ChatContentRead {
                thread,
                leaf: entry.seq,
                entries: vec![entry.seq],
            },
        )
        .await;
    assert_validation_err(&res, ValidationReason::BudgetExceeded);
    runtime.shutdown().await.unwrap();
}

async fn run_compaction_cas_human_and_egress_bucket_collapse_suite(store: &CanonicalStore) {
    use notarium_core::{
        classes::ProviderOrigin,
        ports::{
            AccountContext, BranchEgressScope, FolderBucketEgressWitness, MintAndPurge, MoveNote,
            NoteBucketEgressWitness, NoteEgressWitness, ProviderEgressCatalogPort,
            ProviderEgressRequest,
        },
    };

    let owner = sample_principal_id(0x71);
    let root_folder = sample_folder_id(0x71);
    let alt_folder = sample_folder_id(0x72);
    let scope = HistoryScope {
        space_id: sample_space_id(0x71),
        incarnation: sample_incarnation(0x71),
    };
    let active_epoch = LeaseEpoch::new(1).unwrap();
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: root_folder.clone(),
            slug: "compaction-egress-hardening".into(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch,
            folder_id: alt_folder.clone(),
            parent: Some(root_folder.clone()),
            slug: "moved-target".into(),
            display_name: "Moved Target".into(),
            is_project: false,
            project_slug: None,
            actor: owner.clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let ctx = owner_ctx(&scope, owner.clone());

    // -----------------------------------------------------------------------
    // Part A: Compaction cut with >32 KiB CAS-backed Human entry (`inline_text IS NULL`)
    //         followed by redacted Model + Tool must succeed; empty-inline Human `""`
    //         followed by redacted Model + Tool must still fail closed (`SourceMismatch`).
    // -----------------------------------------------------------------------
    let comp_thread = sample_thread_id(0x71);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: comp_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Compaction CAS Human".into(),
                },
            ),
        )
        .await
        .unwrap();
    let h1 = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("First prompt".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let large_human_body = "H".repeat(ChatInputBody::INLINE_MAX_BYTES as usize + 256);
    let h2_cas = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_thread.clone(),
                    parent: h1.seq,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text(large_human_body),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    assert!(matches!(h2_cas.body, ChatBody::Blob(_)));

    let run_comp = sample_run_id(0x71);
    let agent_comp = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &comp_thread,
        &run_comp,
        h2_cas.seq,
    )
    .await;
    let call_key = CommandKey::from_bytes([0x71; 16]);
    let m1 = store
        .append_chat(
            agent_comp.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_thread.clone(),
                    parent: h2_cas.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("calling tool".into()),
                    tool_calls: vec![notarium_core::ports::ProviderToolCall {
                        id: notarium_core::ports::ProviderToolCallId::new(call_key.to_string())
                            .unwrap(),
                        name: "get_note".into(),
                        arguments: BTreeMap::new(),
                    }],
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let t1 = store
        .append_chat(
            agent_comp.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_thread.clone(),
                    parent: m1.seq,
                    kind: ChatEntryKind::Tool { call_id: call_key },
                    body: ChatInputBody::Text("tool output".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let comp_thread_rev = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: comp_thread.clone(),
                leaf: t1.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap()
        .thread
        .revision;
    store
        .redact_chat_entry(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                RedactChatEntry {
                    thread: comp_thread.clone(),
                    entry: m1.seq,
                    expected_thread_revision: comp_thread_rev,
                },
            ),
        )
        .await
        .unwrap();
    // Suffix starts at `h2_cas` (a non-empty CAS-backed Human entry) BEFORE the redacted Model + Tool.
    // Compaction at `h1.seq` MUST succeed (no false orphan rejection from SQL `inline_text <> ''` NULL).
    let comp_ok = store
        .append_chat(
            agent_comp.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_thread.clone(),
                    parent: t1.seq,
                    kind: ChatEntryKind::Compaction,
                    body: ChatInputBody::Text("Compacted prefix through h1".into()),
                    tool_calls: Vec::new(),
                    compacts_through: Some(h1.seq),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert!(
        comp_ok.is_ok(),
        "compacting before a >32 KiB CAS-backed Human entry + redacted Model + Tool must succeed, got {comp_ok:?}"
    );
    store
        .finish_run_if_queue_empty(
            agent_comp,
            ChatRunRequest {
                thread: comp_thread.clone(),
                expected_run: run_comp,
            },
        )
        .await
        .unwrap();

    // Negative control: empty-inline Human `""` between `nh1` and redacted Model MUST be
    // skipped by the prompt-visible suffix filter, leaving Tool `nt1` as the first
    // prompt-visible suffix entry so compacting through `nh1` fails closed (`SourceMismatch`).
    let comp_neg_thread = sample_thread_id(0x72);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: comp_neg_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Compaction Empty Human Negative".into(),
                },
            ),
        )
        .await
        .unwrap();
    let nh1 = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_neg_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Start".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let nh2 = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_neg_thread.clone(),
                    parent: nh1.seq,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("placeholder".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let updated_empty = store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_entries SET inline_text = '' WHERE space_id = '{}' AND thread_id = '{}' AND entry_seq = {}",
            scope.space_id.as_str(),
            comp_neg_thread.as_str(),
            nh2.seq.get(),
        ))
        .await
        .unwrap();
    assert_eq!(
        updated_empty, 1,
        "must blank nh2 inline_text to empty string"
    );
    let run_neg = sample_run_id(0x72);
    let agent_neg = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &comp_neg_thread,
        &run_neg,
        nh2.seq,
    )
    .await;
    let call_key2 = CommandKey::from_bytes([0x72; 16]);
    let nm1 = store
        .append_chat(
            agent_neg.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_neg_thread.clone(),
                    parent: nh2.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("tool call".into()),
                    tool_calls: vec![notarium_core::ports::ProviderToolCall {
                        id: notarium_core::ports::ProviderToolCallId::new(call_key2.to_string())
                            .unwrap(),
                        name: "get_note".into(),
                        arguments: BTreeMap::new(),
                    }],
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let nt1 = store
        .append_chat(
            agent_neg.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_neg_thread.clone(),
                    parent: nm1.seq,
                    kind: ChatEntryKind::Tool { call_id: call_key2 },
                    body: ChatInputBody::Text("tool result".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let neg_thread_rev = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: comp_neg_thread.clone(),
                leaf: nt1.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap()
        .thread
        .revision;
    store
        .redact_chat_entry(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                RedactChatEntry {
                    thread: comp_neg_thread.clone(),
                    entry: nm1.seq,
                    expected_thread_revision: neg_thread_rev,
                },
            ),
        )
        .await
        .unwrap();
    let comp_orphan = store
        .append_chat(
            agent_neg.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: comp_neg_thread.clone(),
                    parent: nt1.seq,
                    kind: ChatEntryKind::Compaction,
                    body: ChatInputBody::Text("Illegal cut".into()),
                    tool_calls: Vec::new(),
                    compacts_through: Some(nh1.seq),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert_validation_err(&comp_orphan, ValidationReason::SourceMismatch);
    store
        .finish_run_if_queue_empty(
            agent_neg,
            ChatRunRequest {
                thread: comp_neg_thread,
                expected_run: run_neg,
            },
        )
        .await
        .unwrap();

    // -----------------------------------------------------------------------
    // Part B: Fail-closed conservative bucket-level egress collapse + watermark
    // -----------------------------------------------------------------------
    let egress_thread = sample_thread_id(0x73);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: egress_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Bucket Collapse Fail-Closed".into(),
                },
            ),
        )
        .await
        .unwrap();
    let eh0 = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: egress_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Read 65 notes".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;

    let run_egress = sample_run_id(0x73);
    let agent_egress = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &egress_thread,
        &run_egress,
        eh0.seq,
    )
    .await;

    // 1. Caller-supplied `note_buckets` / `folder_buckets` in `egress_delta` MUST be rejected (`InvalidQuery`).
    let mut forged_note_bucket = BranchEgressScope::default();
    forged_note_bucket.insert_note_bucket(NoteBucketEgressWitness {
        space_id: scope.space_id.clone(),
        class: DocClass::UserDoc,
        project: None,
        all_space_service: false,
        verified_incarnation: scope.incarnation,
        verified_at_seq: SpaceSeq::new(1).unwrap(),
    });
    let forged_res = store
        .append_chat(
            agent_egress.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: egress_thread.clone(),
                    parent: eh0.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Forged note bucket".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(forged_note_bucket),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert_validation_err(&forged_res, ValidationReason::InvalidQuery);

    let mut forged_folder_bucket = BranchEgressScope::default();
    forged_folder_bucket.insert_folder_bucket(FolderBucketEgressWitness {
        space_id: scope.space_id.clone(),
        project: None,
        verified_incarnation: scope.incarnation,
        verified_at_seq: SpaceSeq::new(1).unwrap(),
    });
    let forged_folder_res = store
        .append_chat(
            agent_egress.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: egress_thread.clone(),
                    parent: eh0.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Forged folder bucket".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(forged_folder_bucket),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert_validation_err(&forged_folder_res, ValidationReason::InvalidQuery);

    // 2. Create 65 live UserDoc notes (> MAX_EXACT_NOTE_WITNESSES_PER_BUCKET = 64).
    let mut created_notes = Vec::with_capacity(65);
    let mut delta_65 = BranchEgressScope::default();
    for i in 0..65u8 {
        let note_id = NoteId::from_bytes([0x90, 0x01, i, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let carrier = format!("# Note {i}\nBody {i}\n");
        let created = store
            .create_note(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    CreateNote {
                        note: note_id.clone(),
                        parent: Some(root_folder.clone()),
                        slug: format!("bucket-note-{i:02}"),
                        carrier: carrier.clone(),
                        class: DocClass::UserDoc,
                        folder_page: false,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        delta_65.insert_note_witness(NoteEgressWitness {
            reference: NoteRef {
                space_id: scope.space_id.clone(),
                note_id: note_id.clone(),
            },
            class: DocClass::UserDoc,
            project: None,
        });
        created_notes.push((note_id, created.revision, carrier));
    }
    // Duplicate NoteId slots in `hydrate_cards` must preserve every slot in request order.
    {
        let cut_seq = store.read_space(&scope.space_id).await.unwrap().last_seq;
        let cut = notarium_core::model::SnapshotCut {
            scope: scope.clone(),
            generation: notarium_core::ids::ProjectionGeneration::new(1).unwrap(),
            projected_seq: cut_seq,
            canonical_seq: cut_seq,
        };
        let n0 = created_notes[0].0.clone();
        let n1 = created_notes[1].0.clone();
        let cards = store
            .hydrate_cards(ctx.clone(), cut, vec![n0.clone(), n1.clone(), n0.clone()])
            .await
            .unwrap();
        assert_eq!(cards.len(), 3);
        let c0 = cards[0]
            .as_ref()
            .expect("first duplicate slot must hydrate");
        let c1 = cards[1].as_ref().expect("middle slot must hydrate");
        let c2 = cards[2]
            .as_ref()
            .expect("second duplicate slot must also hydrate");
        assert_eq!(c0.document.provenance().reference().note_id, n0);
        assert_eq!(c1.document.provenance().reference().note_id, n1);
        assert_eq!(c2.document.provenance().reference().note_id, n0);
        assert_eq!(c0.title, c2.title);
    }

    let collapsed_entry = store
        .append_chat(
            agent_egress.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: egress_thread.clone(),
                    parent: eh0.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Summarized 65 notes".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(delta_65),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;

    let collapsed_origin = store
        .read_chat_contents(
            ctx.clone(),
            notarium_core::ports::ChatContentRead {
                thread: egress_thread.clone(),
                leaf: collapsed_entry.seq,
                entries: vec![collapsed_entry.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();

    let check_egress = |origin: ProviderOrigin| {
        let account = AccountContext::new(ctx.auth().clone(), make_budget());
        let req = ProviderEgressRequest {
            origins: vec![origin],
            primary: scope.clone(),
            project: None,
            extra_spaces: BTreeSet::new(),
            project_folders: BTreeSet::new(),
            approved_abilities: None,
        };
        store.acquire_egress(account, req, Cancellation::default())
    };
    let assert_source_mismatch =
        |res: Result<Box<dyn notarium_core::ports::ProviderEgressLease>, PortError>,
         label: &str| {
            let err = res
                .err()
                .unwrap_or_else(|| panic!("{label}: expected SourceMismatch, got Ok"));
            assert!(
                matches!(
                    err,
                    PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                        if diagnostic.reason == ValidationReason::SourceMismatch
                ),
                "{label}: expected SourceMismatch, got {err:?}"
            );
        };

    // Untouched: acquire_egress MUST succeed and return collapsed NoteBucketEgressWitness.
    let mut lease = check_egress(collapsed_origin.clone())
        .await
        .expect("untouched collapsed bucket must pass acquire_egress");
    let collapsed_scope = lease.current()[0]
        .egress_scope_arc()
        .expect("collapsed entry must carry egress_scope");
    assert!(
        collapsed_scope.notes.is_empty(),
        "65 notes in one bucket must collapse exact witnesses"
    );
    assert_eq!(collapsed_scope.note_buckets.len(), 1);
    assert!(
        collapsed_scope
            .note_buckets
            .iter()
            .next()
            .unwrap()
            .verified_at_seq
            .get()
            > 0
    );
    lease.close().await.unwrap();

    // Plain note edit (`op_kind = 'edit'`): acquire_egress MUST still succeed!
    let edit_note_id = created_notes[0].0.clone();
    let edit_base = created_notes[0].2.clone();
    let edit_hdr = frontmatter::analyze(&edit_base, DocClass::UserDoc).unwrap();
    let edit_plan = patch::plan(
        &edit_base,
        edit_hdr.carrier.body,
        vec![(
            CarrierEditOrigin::Body,
            ByteSpan::new(edit_base.len(), edit_base.len()).unwrap(),
            "Edited line.\n".to_owned(),
        )],
    )
    .unwrap();
    let edited = store
        .edit_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                EditNote {
                    note: edit_note_id.clone(),
                    plan: edit_plan,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    created_notes[0].1 = edited.revision;
    let mut lease_after_edit = check_egress(collapsed_origin.clone())
        .await
        .expect("ordinary note edit must not invalidate collapsed bucket watermark");
    lease_after_edit.close().await.unwrap();

    // Move one note (`op_kind = 'move'`): acquire_egress MUST fail closed (`SourceMismatch`)!
    store
        .move_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                MoveNote {
                    note: created_notes[1].0.clone(),
                    parent: Some(alt_folder.clone()),
                    slug: "bucket-note-01-moved".into(),
                },
            ),
        )
        .await
        .unwrap();
    let after_move = check_egress(collapsed_origin).await;
    assert_source_mismatch(after_move, "after move_note");

    // Fresh thread + collapse -> trash (`delete_note(Trash)`) -> `SourceMismatch`.
    let trash_thread = sample_thread_id(0x74);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: trash_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Bucket Trash".into(),
                },
            ),
        )
        .await
        .unwrap();
    let th0 = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: trash_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Read 65".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let mut delta_trash = BranchEgressScope::default();
    for (nid, _, _) in &created_notes {
        delta_trash.insert_note_witness(NoteEgressWitness {
            reference: NoteRef {
                space_id: scope.space_id.clone(),
                note_id: nid.clone(),
            },
            class: DocClass::UserDoc,
            project: None,
        });
    }
    let run_trash = sample_run_id(0x74);
    let agent_trash = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &trash_thread,
        &run_trash,
        th0.seq,
    )
    .await;
    let tm1 = store
        .append_chat(
            agent_trash.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: trash_thread.clone(),
                    parent: th0.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Collapsed before trash".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(delta_trash),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let trash_origin = store
        .read_chat_contents(
            ctx.clone(),
            notarium_core::ports::ChatContentRead {
                thread: trash_thread.clone(),
                leaf: tm1.seq,
                entries: vec![tm1.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();
    let mut trash_lease = check_egress(trash_origin.clone())
        .await
        .expect("collapsed bucket before trash must pass acquire_egress");
    trash_lease.close().await.unwrap();
    store
        .delete_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                DeleteNote {
                    note: created_notes[2].0.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    let after_trash = check_egress(trash_origin).await;
    assert_source_mismatch(after_trash, "after delete_note(Trash)");

    // 3. Retroactive witness laundering attack:
    //    Record 1 exact witness N0 on entry #1 -> mint_and_purge N0 ->
    //    append entry #2 with 64 live notes (pushing total to 65 to trigger collapse).
    //    `append_chat` MUST fail closed (`ResourceNotFound`) before collapsing N0!
    let launder_thread = sample_thread_id(0x75);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: launder_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Retroactive Launder".into(),
                },
            ),
        )
        .await
        .unwrap();
    let lh0 = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: launder_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Start launder test".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let run_launder = sample_run_id(0x75);
    let agent_launder = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &launder_thread,
        &run_launder,
        lh0.seq,
    )
    .await;
    let victim_note = NoteId::from_bytes([0x90, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    let victim_created = store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    note: victim_note.clone(),
                    parent: Some(root_folder.clone()),
                    slug: "launder-victim".into(),
                    carrier: "# Victim\nBefore encrypt\n".into(),
                    class: DocClass::UserDoc,
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let mut delta_victim = BranchEgressScope::default();
    delta_victim.insert_note_witness(NoteEgressWitness {
        reference: NoteRef {
            space_id: scope.space_id.clone(),
            note_id: victim_note.clone(),
        },
        class: DocClass::UserDoc,
        project: None,
    });
    let lm1 = store
        .append_chat(
            agent_launder.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: launder_thread.clone(),
                    parent: lh0.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Read victim".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(delta_victim),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    // Owner encrypts `victim_note` via `mint_and_purge` (purges old note).
    store
        .mint_and_purge(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                MintAndPurge {
                    old_note: victim_note,
                    expected_revision: victim_created.revision,
                    new_note: NoteId::from_bytes([
                        0x90, 0x02, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                    ]),
                    new_slug: Some("launder-victim-encrypted".into()),
                    encrypted_carrier: "---\nclass: encrypted-note\ntitle: Launder Victim\n---\n# Launder Victim\n\n```age\n-----BEGIN AGE ENCRYPTED FILE-----\nYWdlLWVuY3J5cHRpb24ub3JnL3YxCi0+IFgyNTUxOSBURWlGMHlwcXIrYnB2Y3FY\nTnlDVkpwTDdPdXdQZFZ3UEw3S1FFYkZET0NjCmhqYWJHWHdTTFE5YzNTNkx3Mmkr\nUzJUdTJmaXdRSEhzbGJCTjZCNDFGTEUKLS0tIFd5SnA5Ri85Rk9aaDdnSmRoZXEy\nV0lKY3dIZ1ljOE5JVmgzZGR3aHJjTmcK7s9ix86RtDMnTmjU8vkTTLdMW/73vqpS\nyPC8DpksHoMx+2Y=\n-----END AGE ENCRYPTED FILE-----\n```\n"
                        .into(),
                },
            ),
        )
        .await
        .unwrap();
    // Attempt to push the bucket over 64 with 64 live notes to trigger collapse and launder victim_note.
    let mut delta_64_live = BranchEgressScope::default();
    // Pick 64 live notes (skipping created_notes[2] which was trashed above).
    for (nid, _, _) in created_notes
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 2)
        .map(|(_, v)| v)
    {
        delta_64_live.insert_note_witness(NoteEgressWitness {
            reference: NoteRef {
                space_id: scope.space_id.clone(),
                note_id: nid.clone(),
            },
            class: DocClass::UserDoc,
            project: None,
        });
    }
    let launder_attempt = store
        .append_chat(
            agent_launder.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: launder_thread.clone(),
                    parent: lm1.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Attempt collapse launder".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(delta_64_live),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await;
    assert!(
        matches!(
            launder_attempt,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "retroactive collapse of purged witness must fail closed with ResourceNotFound, got {launder_attempt:?}"
    );

    store
        .finish_run_if_queue_empty(
            agent_launder,
            ChatRunRequest {
                thread: launder_thread,
                expected_run: run_launder,
            },
        )
        .await
        .unwrap();
    store
        .finish_run_if_queue_empty(
            agent_trash,
            ChatRunRequest {
                thread: trash_thread,
                expected_run: run_trash,
            },
        )
        .await
        .unwrap();
    store
        .finish_run_if_queue_empty(
            agent_egress,
            ChatRunRequest {
                thread: egress_thread,
                expected_run: run_egress,
            },
        )
        .await
        .unwrap();

    // 4. Foreign-Space collapsed bucket binds `verified_incarnation`: restoring the
    //    foreign Space to a new incarnation (even at the same `SpaceSeq` with zero
    //    post-watermark structural ops) MUST invalidate both `acquire_egress` and
    //    subsequent `contains_all` bucket-covered appends (`SourceMismatch`).
    use notarium_core::ports::BackupParticipantPort;
    let foreign_scope = HistoryScope {
        space_id: sample_space_id(0x75),
        incarnation: sample_incarnation(0x75),
    };
    let foreign_root = sample_folder_id(0x75);
    store
        .create_space(CreateSpaceSpec {
            space_id: foreign_scope.space_id.clone(),
            incarnation: foreign_scope.incarnation,
            root_folder_id: foreign_root.clone(),
            slug: "foreign-bucket".into(),
            kind: SpaceKind::Shared,
            owner: owner.clone(),
            active_epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let both_auth = {
        let mut grants = BTreeMap::new();
        for sp in [&scope.space_id, &foreign_scope.space_id] {
            grants.insert(
                sp.clone(),
                SpaceGrant {
                    role: SpaceRole::Owner,
                    read_classes: DocClass::all(),
                    write_classes: DocClass::all(),
                    project_root: None,
                },
            );
        }
        EngineAuthContext::for_human(VerifiedHuman::attest(
            owner.clone(),
            GrantId::from_bytes([0x75; 16]),
            grants,
            true,
        ))
    };
    let foreign_ctx =
        SpaceContext::new(both_auth.clone(), foreign_scope.clone(), make_budget()).unwrap();
    let mut foreign_notes = Vec::new();
    for idx in 0..(BranchEgressScope::BUCKET_COLLAPSE_THRESHOLD + 1) {
        let mut b = [0u8; 16];
        b[0] = 0x95;
        b[14..16].copy_from_slice(&(idx as u16).to_be_bytes());
        let note_id = NoteId::from_bytes(b);
        store
            .create_note(
                foreign_ctx.clone(),
                next_mutation(
                    &foreign_scope,
                    &owner,
                    CreateNote {
                        note: note_id.clone(),
                        class: DocClass::UserDoc,
                        parent: Some(foreign_root.clone()),
                        slug: format!("f-note-{idx:03}"),
                        carrier: format!("# Foreign {idx}\n\nbody\n"),
                        folder_page: false,
                    },
                ),
            )
            .await
            .unwrap();
        foreign_notes.push(note_id);
    }
    let inc_thread = sample_thread_id(0x76);
    let both_primary_ctx =
        SpaceContext::new(both_auth.clone(), scope.clone(), make_budget()).unwrap();
    store
        .create_chat(
            both_primary_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: inc_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Bucket Incarnation".into(),
                },
            ),
        )
        .await
        .unwrap();
    let ih0 = store
        .append_chat(
            both_primary_ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: inc_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Read foreign notes".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let run_inc = sample_run_id(0x76);
    let agent_inc = claim_run(
        store,
        both_primary_ctx.clone(),
        ChatAudience::Personal,
        &inc_thread,
        &run_inc,
        ih0.seq,
    )
    .await;
    let mut foreign_delta = BranchEgressScope::default();
    for nid in &foreign_notes {
        foreign_delta.insert_note_witness(NoteEgressWitness {
            reference: NoteRef {
                space_id: foreign_scope.space_id.clone(),
                note_id: nid.clone(),
            },
            class: DocClass::UserDoc,
            project: None,
        });
    }
    let collapsed_foreign = store
        .append_chat(
            agent_inc.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: inc_thread.clone(),
                    parent: ih0.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Collapsed foreign bucket".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(foreign_delta),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let foreign_origin = store
        .read_chat_contents(
            both_primary_ctx.clone(),
            notarium_core::ports::ChatContentRead {
                thread: inc_thread.clone(),
                leaf: collapsed_foreign.seq,
                entries: vec![collapsed_foreign.seq],
            },
        )
        .await
        .unwrap()[0]
        .content
        .origin();
    let check_foreign_egress = |origin: ProviderOrigin| {
        let account = AccountContext::new(both_auth.clone(), make_budget());
        let req = ProviderEgressRequest {
            origins: vec![origin],
            primary: scope.clone(),
            project: None,
            extra_spaces: BTreeSet::from([foreign_scope.space_id.clone()]),
            project_folders: BTreeSet::new(),
            approved_abilities: None,
        };
        store.acquire_egress(account, req, Cancellation::default())
    };
    let mut lease_ok = check_foreign_egress(foreign_origin.clone())
        .await
        .expect("foreign collapsed bucket must pass before restore");
    let foreign_bucket = lease_ok.current()[0]
        .egress_scope_arc()
        .unwrap()
        .note_buckets
        .iter()
        .next()
        .unwrap()
        .clone();
    assert_eq!(
        foreign_bucket.verified_incarnation,
        foreign_scope.incarnation
    );
    lease_ok.close().await.unwrap();

    // Restore foreign Space with a new HistoryIncarnation at the exact same SpaceSeq.
    let foreign_head = store
        .read_space(&foreign_scope.space_id)
        .await
        .unwrap()
        .last_seq;
    store
        .restore_cursors(
            support::maintenance_ctx(ServicePurpose::Restore),
            vec![ChangeCursor {
                scope: HistoryScope {
                    space_id: foreign_scope.space_id.clone(),
                    incarnation: sample_incarnation(0x77),
                },
                after: foreign_head,
            }],
        )
        .await
        .unwrap();
    let after_restore = check_foreign_egress(foreign_origin).await;
    assert_source_mismatch(after_restore, "after foreign Space incarnation restore");

    // Even a subsequent bucket-covered append (`contains_all` fast path) MUST fail closed.
    let mut covered_delta = BranchEgressScope::default();
    covered_delta.insert_note_witness(NoteEgressWitness {
        reference: NoteRef {
            space_id: foreign_scope.space_id.clone(),
            note_id: foreign_notes[0].clone(),
        },
        class: DocClass::UserDoc,
        project: None,
    });
    let append_after_restore = store
        .append_chat(
            agent_inc.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: inc_thread.clone(),
                    parent: collapsed_foreign.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Covered append after restore".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(covered_delta),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: true,
                },
            ),
        )
        .await;
    assert_validation_err(&append_after_restore, ValidationReason::SourceMismatch);

    store
        .finish_run_if_queue_empty(
            agent_inc,
            ChatRunRequest {
                thread: inc_thread,
                expected_run: run_inc,
            },
        )
        .await
        .unwrap();

    // 5. Repeat `redact_chat_entry` (with a new CommandKey) on an already-redacted
    //    tombstone must NOT invalidate post-redaction compactions or poison
    //    `acquire_egress` for descendants built after the original redaction.
    let repeat_thread = sample_thread_id(0x77);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: repeat_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Repeat Redact Idempotence".into(),
                },
            ),
        )
        .await
        .unwrap();
    let r_e1 = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: repeat_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Sensitive initial turn".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let run_repeat = sample_run_id(0x77);
    let agent_repeat = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &repeat_thread,
        &run_repeat,
        r_e1.seq,
    )
    .await;
    let r_e2 = store
        .append_chat(
            agent_repeat.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: repeat_thread.clone(),
                    parent: r_e1.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Reply before redaction".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(BranchEgressScope::default()),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    store
        .finish_run_if_queue_empty(
            agent_repeat,
            ChatRunRequest {
                thread: repeat_thread.clone(),
                expected_run: run_repeat,
            },
        )
        .await
        .unwrap();
    // First redaction of E1.
    let before_first_redact = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: repeat_thread.clone(),
                leaf: r_e2.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap();
    store
        .redact_chat_entry(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                RedactChatEntry {
                    thread: repeat_thread.clone(),
                    entry: r_e1.seq,
                    expected_thread_revision: before_first_redact.thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    // Append post-redaction Human E3, Compaction C1, and Model descendant E5.
    let r_e3 = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: repeat_thread.clone(),
                    parent: r_e2.seq,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Clean post-redaction turn".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let run_repeat_2 = sample_run_id(0x78);
    let agent_repeat_2 = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &repeat_thread,
        &run_repeat_2,
        r_e3.seq,
    )
    .await;
    let r_c1 = store
        .append_chat(
            agent_repeat_2.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: repeat_thread.clone(),
                    parent: r_e3.seq,
                    kind: ChatEntryKind::Compaction,
                    body: ChatInputBody::Text("Post-redaction summary".into()),
                    tool_calls: Vec::new(),
                    compacts_through: Some(r_e3.seq),
                    egress_delta: Some(BranchEgressScope::default()),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let r_e5 = store
        .append_chat(
            agent_repeat_2.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: repeat_thread.clone(),
                    parent: r_c1.seq,
                    kind: ChatEntryKind::Model,
                    body: ChatInputBody::Text("Descendant after compaction".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: Some(BranchEgressScope::default()),
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    store
        .finish_run_if_queue_empty(
            agent_repeat_2,
            ChatRunRequest {
                thread: repeat_thread.clone(),
                expected_run: run_repeat_2,
            },
        )
        .await
        .unwrap();
    // Repeat redaction of already-redacted E1 with a brand-new CommandKey.
    let before_repeat_redact = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: repeat_thread.clone(),
                leaf: r_e5.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap();
    let repeat_redacted = store
        .redact_chat_entry(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                RedactChatEntry {
                    thread: repeat_thread.clone(),
                    entry: r_e1.seq,
                    expected_thread_revision: before_repeat_redact.thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    assert!(
        repeat_redacted.value.invalidated_contexts.is_empty(),
        "re-redacting an already-redacted tombstone must not invalidate post-redaction compactions, got {:?}",
        repeat_redacted.value.invalidated_contexts
    );
    let post_repeat_branch = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: repeat_thread.clone(),
                leaf: r_e5.seq,
                before: None,
                after: None,
                max_entries: PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap();
    let c1_after = post_repeat_branch
        .entries
        .iter()
        .find(|entry| entry.seq == r_c1.seq)
        .expect("compaction entry must remain readable");
    assert_eq!(
        c1_after.kind,
        ChatEntryKind::Compaction,
        "post-redaction compaction C1 must NOT be wiped to Redacted on repeat redaction of E1"
    );
    let post_repeat_entries = store
        .read_chat_contents(
            ctx.clone(),
            notarium_core::ports::ChatContentRead {
                thread: repeat_thread.clone(),
                leaf: r_e5.seq,
                entries: vec![r_e5.seq],
            },
        )
        .await
        .unwrap();
    let e5_origin = post_repeat_entries
        .iter()
        .find(|item| item.content.entry == r_e5.seq)
        .expect("descendant E5 must remain readable")
        .content
        .origin();
    let mut e5_lease = store
        .acquire_egress(
            AccountContext::new(ctx.auth().clone(), make_budget()),
            ProviderEgressRequest {
                origins: vec![e5_origin],
                primary: scope.clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("acquire_egress for descendant E5 must stay valid after repeat redaction of E1");
    e5_lease.close().await.unwrap();

    // 6. Multi-branch derived chat egress (`is_single_chain == false`):
    //    Chain-collapsing + bounded-chunk redacted-ancestor checks must accept clean multi-branch
    //    origins despite sibling redactions, reject any branch with an affected redacted ancestor,
    //    and preserve per-member `created_space_seq` precision when an earlier member on a collapsed
    //    chain predated the redaction while the tip postdated it.
    let multi_thread = sample_thread_id(0x78);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: multi_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Multi-Branch Redacted Ancestors".into(),
                },
            ),
        )
        .await
        .unwrap();
    let root_e = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: multi_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Root prompt".into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap()
        .value;
    let append_human = |parent_seq: ThreadEntrySeq, tag: &str| {
        let store = store.clone();
        let ctx = ctx.clone();
        let scope = scope.clone();
        let owner = owner.clone();
        let multi_thread = multi_thread.clone();
        let tag = tag.to_owned();
        async move {
            store
                .append_chat(
                    ctx,
                    next_mutation(
                        &scope,
                        &owner,
                        AppendChat {
                            thread: multi_thread,
                            parent: parent_seq,
                            kind: ChatEntryKind::Human,
                            body: ChatInputBody::Text(tag),
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .unwrap()
                .value
        }
    };
    let append_model = |parent_seq: ThreadEntrySeq, tag: &str, run_byte: u8| {
        let store = store.clone();
        let ctx = ctx.clone();
        let scope = scope.clone();
        let owner = owner.clone();
        let multi_thread = multi_thread.clone();
        let tag = tag.to_owned();
        async move {
            let run_id = sample_run_id(run_byte);
            let agent = claim_run(
                &store,
                ctx,
                ChatAudience::Personal,
                &multi_thread,
                &run_id,
                parent_seq,
            )
            .await;
            let entry = store
                .append_chat(
                    agent.clone(),
                    next_mutation(
                        &scope,
                        &owner,
                        AppendChat {
                            thread: multi_thread.clone(),
                            parent: parent_seq,
                            kind: ChatEntryKind::Model,
                            body: ChatInputBody::Text(tag),
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: Some(BranchEgressScope::default()),
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .unwrap()
                .value;
            store
                .finish_run_if_queue_empty(
                    agent,
                    ChatRunRequest {
                        thread: multi_thread,
                        expected_run: run_id,
                    },
                )
                .await
                .unwrap();
            entry
        }
    };
    // Branch A: root -> A1 -> A2 -> (H_A3) -> A3 (A1 will be redacted AFTER A2, BEFORE A3)
    let a1 = append_model(root_e.seq, "A1 sensitive", 0x81).await;
    let a2 = append_model(a1.seq, "A2 before redact", 0x82).await;
    // Branch B: root -> H_B0 -> B1 -> B2 (clean sibling branch)
    let h_b0 = append_human(root_e.seq, "Fork B").await;
    let b1 = append_model(h_b0.seq, "B1 clean", 0x83).await;
    let b2 = append_model(b1.seq, "B2 clean", 0x84).await;
    // Branch C: root -> H_C0 -> C1 -> C2 (C2 redacted later; C1 stays clean)
    let h_c0 = append_human(root_e.seq, "Fork C").await;
    let c1 = append_model(h_c0.seq, "C1 clean", 0x85).await;
    let c2 = append_model(c1.seq, "C2 sibling redact", 0x86).await;

    // Redact A1 and C2 (after A2, B2, C1 were created).
    for target in [a1.seq, c2.seq] {
        let rev = store
            .read_chat(
                ctx.clone(),
                ChatRead {
                    thread: multi_thread.clone(),
                    leaf: target,
                    before: None,
                    after: None,
                    max_entries: PageLimit::new(1).unwrap(),
                },
            )
            .await
            .unwrap()
            .thread
            .revision;
        store
            .redact_chat_entry(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    RedactChatEntry {
                        thread: multi_thread.clone(),
                        entry: target,
                        expected_thread_revision: rev,
                    },
                ),
            )
            .await
            .unwrap();
    }
    // Append H_A3 -> A3 on Branch A AFTER A1 was redacted (same chain as A2, created post-redaction).
    let h_a3 = append_human(a2.seq, "Continue A post-redact").await;
    let a3 = append_model(h_a3.seq, "A3 after redact", 0x87).await;

    let read_origin = |leaf: ThreadEntrySeq, target: ThreadEntrySeq| {
        let store = store.clone();
        let ctx = ctx.clone();
        let multi_thread = multi_thread.clone();
        async move {
            store
                .read_chat_contents(
                    ctx,
                    notarium_core::ports::ChatContentRead {
                        thread: multi_thread,
                        leaf,
                        entries: vec![target],
                    },
                )
                .await
                .unwrap()
                .into_iter()
                .find(|item| item.content.entry == target)
                .expect("entry readable")
                .content
                .origin()
        }
    };
    let origin_b1 = read_origin(b2.seq, b1.seq).await;
    let origin_b2 = read_origin(b2.seq, b2.seq).await;
    let origin_c1 = read_origin(c1.seq, c1.seq).await;
    let origin_a2 = read_origin(a3.seq, a2.seq).await;
    let origin_a3 = read_origin(a3.seq, a3.seq).await;

    // Clean multi-branch request (B1 + B2 + C1) passes despite redacted A1 & C2 on other branches.
    let mut clean_multi = store
        .acquire_egress(
            AccountContext::new(ctx.auth().clone(), make_budget()),
            ProviderEgressRequest {
                origins: vec![origin_b1.clone(), origin_b2.clone(), origin_c1.clone()],
                primary: scope.clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect("clean multi-branch origins must pass acquire_egress");
    clean_multi.close().await.unwrap();

    // Multi-branch request containing A2 (affected by redacted A1) + A3 (post-redaction tip on
    // same chain) + B2 (other branch) must fail closed `SourceMismatch`.
    let poisoned_multi = store
        .acquire_egress(
            AccountContext::new(ctx.auth().clone(), make_budget()),
            ProviderEgressRequest {
                origins: vec![origin_a2, origin_a3.clone(), origin_b2.clone()],
                primary: scope.clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await;
    assert!(
        matches!(
            poisoned_multi,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::SourceMismatch
        ),
        "multi-branch origins with affected member A2 under collapsed tip A3 must fail SourceMismatch, got {:?}",
        poisoned_multi.err()
    );

    // Multi-branch request with ONLY post-redaction A3 + clean B2 passes (A1 was redacted before A3).
    let mut post_redact_multi = store
        .acquire_egress(
            AccountContext::new(ctx.auth().clone(), make_budget()),
            ProviderEgressRequest {
                origins: vec![origin_a3, origin_b2],
                primary: scope.clone(),
                project: None,
                extra_spaces: BTreeSet::new(),
                project_folders: BTreeSet::new(),
                approved_abilities: None,
            },
            Cancellation::default(),
        )
        .await
        .expect(
            "multi-branch origins created strictly after A1 redaction must pass acquire_egress",
        );
    post_redact_multi.close().await.unwrap();
}

#[tokio::test]
async fn sqlite_compaction_cas_human_and_egress_bucket_collapse_fail_closed() {
    let root = TempDataRoot::new("l7_compaction_egress_sqlite");
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        sample_installation_id(0x71),
        root.data_root(),
    ))
    .await
    .unwrap();
    run_compaction_cas_human_and_egress_bucket_collapse_suite(&store).await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_compaction_cas_human_and_egress_bucket_collapse_fail_closed() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(0x72), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    run_compaction_cas_human_and_egress_bucket_collapse_suite(&store).await;
    runtime.shutdown().await.unwrap();
}

async fn run_title_alias_recording_suite(store: &CanonicalStore, raw_db: &RawDbInspector<'_>) {
    let scope = HistoryScope {
        space_id: sample_space_id(0x88),
        incarnation: sample_incarnation(0x88),
    };
    let owner = sample_principal_id(0x88);
    let root_folder = sample_folder_id(0x88);
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: root_folder.clone(),
            slug: "alias-paths".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let ctx = owner_ctx(&scope, owner.clone());
    let note_id = sample_note_id(0x89);
    let created = store
        .create_note(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateNote {
                    folder_page: false,
                    note: note_id.clone(),
                    parent: None,
                    slug: "alias-slug".to_owned(),
                    class: DocClass::UserDoc,
                    carrier: "---\ntitle: Original Collab Title\n---\n# Original Collab Title\n"
                        .to_owned(),
                },
            ),
        )
        .await
        .unwrap();

    // 1. Collab carrier flush changing title must record `Original Collab Title` alias.
    let budget = make_budget();
    let active = store
        .open_collab_session(
            &budget,
            OpenCollabSession {
                scope: scope.clone(),
                note: note_id.clone(),
                owner_id: "alias-writer".to_owned(),
                expected_carrier_rev: created.value.revision.clone(),
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: None,
                allow_fenced_recovery: false,
            },
        )
        .await
        .unwrap();
    store
        .append_collab_update(
            &budget,
            AppendCollabUpdate {
                scope: scope.clone(),
                note: note_id.clone(),
                owner_id: "alias-writer".to_owned(),
                expected_lease: active.lease_epoch,
                expected_lineage: active.lineage_epoch,
                update_seq: 1,
                update_bytes: vec![1, 2, 3],
            },
        )
        .await
        .unwrap();
    let flushed_carrier = "---\ntitle: Flushed Collab Title\n---\n# Flushed Collab Title\n";
    let checkpointed = store
        .checkpoint_collab_session(
            &budget,
            CheckpointCollabSession {
                scope: scope.clone(),
                note: note_id.clone(),
                owner_id: "alias-writer".to_owned(),
                expected_lease: active.lease_epoch,
                expected_lineage: active.lineage_epoch,
                yrs_snapshot: vec![9, 9],
                compacted_through_update_seq: Some(1),
                carrier_settlement: Some(notarium_canonical::CollabCarrierSettlement {
                    actor: notarium_canonical::CollabSettlementActor::writer(ctx.auth().clone()),
                    carrier: flushed_carrier.to_owned(),
                }),
                unchanged_carrier_digest: None,
            },
        )
        .await
        .unwrap();
    store
        .close_collab_session(
            &budget,
            CloseCollabSession {
                scope: scope.clone(),
                note: note_id.clone(),
                owner_id: Some("alias-writer".to_owned()),
                expected_lease: checkpointed.lease_epoch,
                expected_lineage: checkpointed.lineage_epoch,
                final_yrs_snapshot: None,
                compacted_through_update_seq: None,
                carrier_settlement: None,
                unchanged_carrier_digest: None,
            },
        )
        .await
        .unwrap();
    raw_db
        .assert_title_fold_and_alias(
            &scope.space_id,
            &note_id,
            "flushed collab title",
            "original collab title",
        )
        .await;
    assert_eq!(
        store
            .resolve_note_alias(ctx.clone(), None, "Original Collab Title")
            .await
            .unwrap(),
        Some(NoteRef {
            space_id: scope.space_id.clone(),
            note_id: note_id.clone(),
        }),
        "collab carrier flush must record prior title alias"
    );

    // 2. External observation changing title must record `Flushed Collab Title` alias.
    let obs_carrier = "---\ntitle: Observed External Title\n---\n# Observed External Title\n";
    let obs_res = store
        .accept_external_observation(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                notarium_core::ports::ExternalObservation {
                    note: note_id.clone(),
                    observed_digest: notarium_syntax::content_digest(obs_carrier),
                    base_revision: checkpointed.carrier_rev_id.clone(),
                    disk_identity: ContentDigest::from_bytes([0x89; 32]),
                    content: notarium_core::ports::ObservedContent::Carrier(obs_carrier.to_owned()),
                },
            ),
        )
        .await
        .unwrap();
    assert!(matches!(
        obs_res,
        notarium_core::ports::ExternalObservationResult::Committed(_)
    ));
    raw_db
        .assert_title_fold_and_alias(
            &scope.space_id,
            &note_id,
            "observed external title",
            "flushed collab title",
        )
        .await;
    assert_eq!(
        store
            .resolve_note_alias(ctx.clone(), None, "Flushed Collab Title")
            .await
            .unwrap(),
        Some(NoteRef {
            space_id: scope.space_id.clone(),
            note_id: note_id.clone(),
        }),
        "external observation must record prior title alias"
    );

    // 3. `update_space_schema` moving & retitling existing schema note must record old aliases.
    let dir_a = sample_folder_id(0x8A);
    let dir_b = sample_folder_id(0x8B);
    for (fid, slug) in [(&dir_a, "schema-a"), (&dir_b, "schema-b")] {
        store
            .create_folder(notarium_canonical::CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                folder_id: fid.clone(),
                parent: None,
                slug: slug.to_owned(),
                display_name: slug.to_owned(),
                is_project: false,
                project_slug: None,
                actor: owner.clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let schema_note = sample_note_id(0x8C);
    let mut schema_map = std::collections::BTreeMap::new();
    schema_map.insert(
        "status".to_owned(),
        notarium_core::query::FieldSchema {
            kind: notarium_core::query::FieldType::Scalar(notarium_core::query::ScalarType::String),
            nullable: true,
        },
    );
    let schema_v1 = store
        .update_space_schema(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                notarium_canonical::UpdateSpaceSchema {
                    schema_note: schema_note.clone(),
                    parent: Some(dir_a.clone()),
                    slug: "schema-v1".to_owned(),
                    carrier: "---\ntitle: Old Schema Title\n---\n# Old Schema Title\n".to_owned(),
                    schema: schema_map.clone(),
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();
    let schema_v2 = store
        .update_space_schema(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                notarium_canonical::UpdateSpaceSchema {
                    schema_note: schema_note.clone(),
                    parent: Some(dir_b.clone()),
                    slug: "schema-v2".to_owned(),
                    carrier: "---\ntitle: New Schema Title\n---\n# New Schema Title\n".to_owned(),
                    schema: schema_map.clone(),
                    expected_schema_revision: Some(schema_v1.value.schema_revision),
                },
            ),
        )
        .await
        .unwrap();
    for old_key in ["schema-v1", "Old Schema Title"] {
        assert_eq!(
            store
                .resolve_note_alias(ctx.clone(), Some(dir_a.clone()), old_key)
                .await
                .unwrap(),
            Some(NoteRef {
                space_id: scope.space_id.clone(),
                note_id: schema_note.clone(),
            }),
            "update_space_schema must record prior slug/title/parent alias for {old_key}"
        );
    }
    // Same-parent slug change via `update_space_schema` must record prior slug alias and emit `"rename"`.
    let schema_v3 = store
        .update_space_schema(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                notarium_canonical::UpdateSpaceSchema {
                    schema_note: schema_note.clone(),
                    parent: Some(dir_b.clone()),
                    slug: "schema-v3".to_owned(),
                    carrier: "---\ntitle: Renamed Schema Title\n---\n# Renamed Schema Title\n"
                        .to_owned(),
                    schema: schema_map,
                    expected_schema_revision: Some(schema_v2.value.schema_revision),
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .resolve_note_alias(ctx.clone(), Some(dir_b.clone()), "schema-v2")
            .await
            .unwrap(),
        Some(NoteRef {
            space_id: scope.space_id.clone(),
            note_id: schema_note.clone(),
        }),
        "same-parent update_space_schema rename must record old slug alias"
    );
    let changes = store
        .read_changes(
            ctx.clone(),
            notarium_core::ports::ChangeRead::Log {
                after: notarium_core::receipt::ChangeCursor {
                    scope: scope.clone(),
                    after: schema_v2.receipt.seq(),
                },
                through: schema_v3.receipt.seq(),
                limit: notarium_core::ports::PageLimit::new(10).unwrap(),
            },
        )
        .await
        .unwrap();
    let ChangeReadResult::Log(page) = changes else {
        panic!("expected change log page");
    };
    assert!(
        page.changes.iter().any(|change| {
            change.cursor.after == schema_v3.receipt.seq()
                && matches!(change.kind, notarium_core::ports::ChangeKind::Rename)
        }),
        "same-parent update_space_schema slug change must emit ChangeKind::Rename, got {:?}",
        page.changes
    );
}

#[tokio::test]
async fn sqlite_title_aliases_recorded_on_collab_observation_and_schema() {
    let root = TempDataRoot::new("l7_aliases_sqlite");
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        sample_installation_id(0x88),
        root.data_root(),
    ))
    .await
    .unwrap();
    run_title_alias_recording_suite(&store, &RawDbInspector::Sqlite(&root)).await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_title_aliases_recorded_on_collab_observation_and_schema() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(0x89), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    run_title_alias_recording_suite(
        &store,
        &RawDbInspector::Postgres {
            fixtures: &fixtures,
            schema: &schema,
        },
    )
    .await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

async fn check_redaction_spine_budget(store: &CanonicalStore, ctx: &SpaceContext) {
    let scope = ctx.scope();
    let owner = ctx.auth().principal();
    let thread = ChatThreadId::from_bytes(random_bytes_16());
    let created = store
        .create_chat(
            ctx.clone(),
            next_mutation(
                scope,
                owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Redaction on sibling branches".to_owned(),
                },
            ),
        )
        .await
        .unwrap();

    // Root 1 has three branches of 2, 257 and 2,048 entries.
    // Each checkpoint summarizes through its immediate human parent.
    let space = scope.space_id.as_str();
    let id = thread.as_str();
    store
        .execute_diagnostic_write_sql_for_test(&format!(
            "WITH RECURSIVE seq(g) AS (
                 SELECT 1 UNION ALL SELECT g + 1 FROM seq WHERE g < 2308
             ), nodes AS (
                 SELECT g, CASE WHEN g <= 3 THEN g - 1 WHEN g <= 260 THEN g - 3 ELSE g - 260 END AS depth,
                        g IN (3, 260) OR (g > 260 AND (g - 260) % 4 = 0) AS checkpoint
                 FROM seq
             )
             INSERT INTO chat_entries (
                 space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                 author_id, inline_text, referenced_notes_json, ext_space_tainted,
                 human_origin, is_chain_node, branch_depth, anc_16_seq, anc_256_seq,
                 created_space_seq, compacts_through
             )
             SELECT '{space}', '{id}', g, CASE WHEN g = 1 THEN NULL WHEN g IN (4, 261) THEN 1 ELSE g - 1 END,
                    'rev_' || CAST(10000000 + g AS TEXT) || '000000000000000000000000',
                    CASE WHEN checkpoint THEN 'compaction' ELSE 'human' END,
                    '{}', 'text', '[]', 0,
                    CASE WHEN checkpoint THEN 0 ELSE 1 END,
                    1, depth,
                    CASE WHEN depth = 16 THEN 1 WHEN depth > 16 THEN g - 16 END,
                    CASE WHEN depth = 256 THEN 1 WHEN depth > 256 THEN g - 256 END,
                    1, CASE WHEN checkpoint THEN g - 1 END
             FROM nodes",
            owner.as_str(),
        ))
        .await
        .unwrap();
    store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_threads SET head_leaf_seq = 2308, next_entry_seq = 2309
             WHERE space_id = '{space}' AND thread_id = '{id}'"
        ))
        .await
        .unwrap();

    // The 257-entry branch outgrows the first two probes. Its only checkpoint
    // is at the tip. Scanning sibling checkpoints would exhaust a budget of 1.
    // The long branch needs two pages with 4 and 8 spine rows. Each fits
    // separately, but their combined cost exceeds a single budget of 8.
    let mut revision = created.value.revision;
    let mut fallbacks = Vec::new();
    for (entry, budget) in [(2, 1), (4, 1), (261, 8)] {
        let before = store.downward_compaction_fallback_hits_for_test();
        store.set_max_anc256_spine_rows_for_test(Some(budget));
        let result = store
            .redact_chat_entry(
                ctx.clone(),
                next_mutation(
                    scope,
                    owner,
                    RedactChatEntry {
                        thread: thread.clone(),
                        entry: ThreadEntrySeq::new(entry).unwrap(),
                        expected_thread_revision: revision,
                    },
                ),
            )
            .await
            .unwrap();
        store.set_max_anc256_spine_rows_for_test(None);
        fallbacks.push(store.downward_compaction_fallback_hits_for_test() - before);
        revision = result.value.thread_revision;
        let expected = match entry {
            2 => vec![3],
            4 => vec![260],
            _ => (264..=2308).step_by(4).collect(),
        };
        let invalidated = result
            .value
            .invalidated_contexts
            .iter()
            .map(|seq| seq.get())
            .collect::<Vec<_>>();
        assert_eq!(invalidated, expected);
    }
    assert_eq!(fallbacks, [0, 0, 1], "local probes, then two pages");
}

/// Verify chat replay, `ChatRead.after` SQL pushdown, and adaptive redaction
/// invariants on both SQLite and PostgreSQL:
/// - `AppendChat` idempotent replay returns `replayed == true`.
/// - `ChatRead.after` pushes `entry_seq > after` into SQL on `read_chat`,
///   `read_chat_context`, and `read_chat_compaction_prefix`, including
///   `before + after` combinations and untainted `InvalidRange` rejection.
/// - Adaptive redaction checkpoint invalidation marks ONLY on-branch descendant
///   compactions stale across the bounded subtree probe, paged ancestor
///   checks and downward CTE fallback, preserving sibling compactions.
async fn run_chat_replay_after_and_redaction_suite(store: &CanonicalStore, is_pg: bool) {
    let scope = HistoryScope {
        space_id: sample_space_id(0x9A),
        incarnation: sample_incarnation(0x9A),
    };
    let owner = sample_principal_id(0x9A);
    let root_folder = sample_folder_id(0x9A);
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: root_folder,
            slug: "chat-replay-after-suite".to_owned(),
            kind: SpaceKind::Personal,
            owner: owner.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let ctx = owner_ctx(&scope, owner.clone());
    let thread = ChatThreadId::from_bytes([0x9B; 16]);
    let create = next_mutation(
        &scope,
        &owner,
        CreateChat {
            thread: thread.clone(),
            kind: ChatThreadKind::Personal,
            owner: owner.clone(),
            project_folder: None,
            title: "Chat Replay After Suite".to_owned(),
        },
    );
    let created = store
        .create_chat(ctx.clone(), create.clone())
        .await
        .unwrap();
    let repeated = store.create_chat(ctx.clone(), create).await.unwrap();
    assert!(!created.replayed);
    assert!(repeated.replayed);
    assert_eq!(created.receipt, repeated.receipt);

    // 1. AppendChat idempotent replay must report `replayed == true`.
    let append_cmd = next_mutation(
        &scope,
        &owner,
        AppendChat {
            thread: thread.clone(),
            parent: ThreadEntrySeq::ZERO,
            kind: ChatEntryKind::Human,
            body: ChatInputBody::Text("first-turn".to_owned()),
            tainted: false,
            referenced_notes: Vec::new(),
            compacts_through: None,
            tool_calls: Vec::new(),
            egress_delta: None,
            interruption: None,
            proposed_diff: None,
            proposed_effect: None,
        },
    );
    let first = store
        .append_chat(ctx.clone(), append_cmd.clone())
        .await
        .unwrap();
    assert!(
        !first.replayed,
        "fresh AppendChat must report replayed=false"
    );
    let replayed = store.append_chat(ctx.clone(), append_cmd).await.unwrap();
    assert!(
        replayed.replayed,
        "idempotent AppendChat replay must report replayed=true"
    );
    assert_eq!(replayed.value.seq, first.value.seq);

    // 2. Build a 530-entry main branch with compactions at depths 10, 265, and 525
    //    (exercising multi-hop `anc_256_seq` Align-then-Spine + memoization) PLUS
    //    an off-branch sibling compaction forked from `seqs[0]` (`first`) that MUST
    //    NOT be invalidated when redacting `seqs[1]`.
    let mut tip = first.value.seq;
    let mut seqs = vec![tip];
    for step in 2..=530usize {
        let is_cp = step == 10 || step == 265 || step == 525;
        let req = next_mutation(
            &scope,
            &owner,
            AppendChat {
                thread: thread.clone(),
                parent: tip,
                kind: if is_cp {
                    ChatEntryKind::Compaction
                } else {
                    ChatEntryKind::Human
                },
                body: ChatInputBody::Text(format!("turn-{step}")),
                tainted: false,
                referenced_notes: Vec::new(),
                compacts_through: is_cp.then_some(tip),
                tool_calls: Vec::new(),
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
            },
        );
        let appended = if is_cp {
            append_as_run(store, ctx.clone(), ChatAudience::Personal, req)
                .await
                .0
        } else {
            store.append_chat(ctx.clone(), req).await.unwrap()
        };
        tip = appended.value.seq;
        seqs.push(tip);
    }

    // Fork a sibling branch off `seqs[0]` with its own compaction so redacting `seqs[1]`
    // proves off-branch compactions are NOT invalidated by Align-then-Spine.
    let sib_msg = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: seqs[0],
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("sibling-branch-turn".to_owned()),
                    tainted: false,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let sib_cp = append_as_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                thread: thread.clone(),
                parent: sib_msg,
                kind: ChatEntryKind::Compaction,
                body: ChatInputBody::Text("sibling-cp".to_owned()),
                tainted: false,
                referenced_notes: Vec::new(),
                compacts_through: Some(sib_msg),
                tool_calls: Vec::new(),
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
            },
        ),
    )
    .await
    .0
    .value
    .seq;

    // `ChatRead.after` pushdown tests on `read_chat`, `read_chat_context`,
    // `read_chat_compaction_prefix`, and `before + after` combinations.
    let floor = seqs[525]; // 526th entry -> leaves 4 entries after it (527..=530)
    let after_branch = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: tip,
                before: None,
                after: Some(floor),
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(after_branch.entries.len(), 4);
    assert!(after_branch.entries.iter().all(|e| e.seq > floor));
    assert_eq!(
        after_branch.next_ancestor, None,
        "next_ancestor must be None when oldest entry's parent <= after"
    );

    // Valid `before > after` window exercises PG multi-statement + SQLite ancestor checks.
    let before_and_after = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: tip,
                before: Some(seqs[528]), // inclusive upper bound (529th entry)
                after: Some(floor),      // exclusive lower bound (526th entry)
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(before_and_after.entries.len(), 3);
    assert!(
        before_and_after
            .entries
            .iter()
            .all(|e| e.seq > floor && e.seq <= seqs[528])
    );
    assert_eq!(before_and_after.next_ancestor, None);

    // Invalid `before <= after` must fail `InvalidRange` identically on SQLite & PG.
    let bad_before_after = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: tip,
                before: Some(floor),
                after: Some(floor),
                max_entries: PageLimit::new(10).unwrap(),
            },
        )
        .await;
    assert!(matches!(
        bad_before_after,
        Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));

    let after_leaf = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: tip,
                before: None,
                after: Some(tip),
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(after_leaf.entries.is_empty());
    assert_eq!(after_leaf.next_ancestor, None);

    // Cross-Space `after > leaf` and `before <= after` must fail `InvalidRange`
    // with ZERO branch taint on both dialects (while a valid cross-Space read does taint).
    let home_space = sample_space_id(0x9E);
    let dual_grant = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let dual_grants = BTreeMap::from([
        (home_space.clone(), dual_grant.clone()),
        (scope.space_id.clone(), dual_grant),
    ]);
    let dual_human = EngineAuthContext::for_human(VerifiedHuman::attest(
        owner.clone(),
        GrantId::from_bytes([0x9F; 16]),
        dual_grants.clone(),
        true,
    ));
    let foreign_run_auth = dual_human
        .for_agent_run(
            AgentRunId::from_bytes([0x9D; 16]),
            home_space,
            ChatAudience::Personal,
            dual_grants,
        )
        .unwrap();
    let foreign_ctx =
        SpaceContext::new(foreign_run_auth, scope.clone(), ctx.budget.clone()).unwrap();
    let bad_after = store
        .read_chat(
            foreign_ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: floor,
                before: None,
                after: Some(tip),
                max_entries: PageLimit::new(10).unwrap(),
            },
        )
        .await;
    assert!(matches!(
        bad_after,
        Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidRange
    ));
    assert!(
        !foreign_ctx.auth().taint().is_tainted(),
        "rejected InvalidRange read_chat must never commit cross-space taint"
    );
    let _valid_foreign = store
        .read_chat(
            foreign_ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: tip,
                before: None,
                after: Some(floor),
                max_entries: PageLimit::new(2).unwrap(),
            },
        )
        .await
        .unwrap();
    assert!(
        foreign_ctx.auth().taint().is_tainted(),
        "valid cross-space read_chat must commit branch taint on positive delivery"
    );

    let context_after = store
        .read_chat_context(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: tip,
                before: None,
                after: Some(floor),
                max_entries: PageLimit::new(200).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(context_after.entries.len(), 4);
    assert!(context_after.entries.iter().all(|e| e.seq > floor));

    let prefix_after = store
        .read_chat_compaction_prefix(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: tip,
                before: None,
                after: Some(floor),
                max_entries: PageLimit::new(2).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(prefix_after.branch.entries.len(), 2);
    assert!(prefix_after.branch.entries.iter().all(|e| e.seq > floor));
    assert!(prefix_after.has_tail);

    // 3. Redact entry #2 (`seqs[1]`) -> must stale all 3 on-branch compactions
    //    (depths 10, 265, 525 via multi-hop Align-then-Spine) and MUST NOT stale `sib_cp`.
    let latest_thread = after_branch.thread.clone();
    let redacted_spine = store
        .redact_chat_entry(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                RedactChatEntry {
                    thread: thread.clone(),
                    entry: seqs[1],
                    expected_thread_revision: latest_thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    assert!(
        redacted_spine.value.invalidated_contexts.contains(&seqs[9])
            && redacted_spine
                .value
                .invalidated_contexts
                .contains(&seqs[264])
            && redacted_spine
                .value
                .invalidated_contexts
                .contains(&seqs[524]),
        "Align-then-Spine redaction must stale near + multi-hop far descendant compactions: {:?}",
        redacted_spine.value.invalidated_contexts
    );
    assert!(
        !redacted_spine.value.invalidated_contexts.contains(&sib_cp),
        "Align-then-Spine redaction must NOT invalidate off-branch sibling compaction"
    );

    // Off-branch `ChatRead.after` must stay a strict lower bound across multi-band
    // `read_chat_compaction_prefix` scans even when all main-branch checkpoints are stale
    // and the first band's anchor falls below `after` (`anchor < sib_msg < after_sib_tip`).
    let after_sib_tip = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent: tip,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("main-after-sibling".to_owned()),
                    tainted: false,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let off_branch_prefix = store
        .read_chat_compaction_prefix(
            ctx.clone(),
            ChatRead {
                thread: thread.clone(),
                leaf: after_sib_tip,
                before: None,
                after: Some(sib_msg),
                max_entries: PageLimit::new(2).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        off_branch_prefix
            .branch
            .entries
            .iter()
            .map(|e| e.seq)
            .collect::<Vec<_>>(),
        vec![after_sib_tip],
        "off-branch ChatRead.after must never let compaction band_floor drop below after"
    );
    assert!(!off_branch_prefix.has_tail);
    assert!(off_branch_prefix.branch.next_ancestor.is_none());

    // 4. Create a second thread with a root turn, a target branch containing 260 active
    //    compactions (`> 256` downward recursive CTE path), AND an off-branch sibling
    //    compaction forked from `root_msg` that MUST NOT be invalidated when redacting `branch_start`.
    let thread2 = ChatThreadId::from_bytes([0x9C; 16]);
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: thread2.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Downward CTE Suite".to_owned(),
                },
            ),
        )
        .await
        .unwrap();
    let root_msg = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread2.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("root".to_owned()),
                    tainted: false,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let branch_start = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread2.clone(),
                    parent: root_msg,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("target-branch-start".to_owned()),
                    tainted: false,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let run2 = AgentRunId::from_bytes(random_bytes_16());
    let agent2 = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &thread2,
        &run2,
        branch_start,
    )
    .await;
    let mut cur = branch_start;
    for i in 0..260usize {
        let msg = store
            .append_chat(
                agent2.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        thread: thread2.clone(),
                        parent: cur,
                        kind: ChatEntryKind::Model,
                        body: ChatInputBody::Text(format!("msg-{i}")),
                        tainted: false,
                        referenced_notes: Vec::new(),
                        compacts_through: None,
                        tool_calls: Vec::new(),
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                    },
                ),
            )
            .await
            .unwrap()
            .value
            .seq;
        let cp = store
            .append_chat(
                agent2.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        thread: thread2.clone(),
                        parent: msg,
                        kind: ChatEntryKind::Compaction,
                        body: ChatInputBody::Text(format!("cp-{i}")),
                        tainted: false,
                        referenced_notes: Vec::new(),
                        compacts_through: Some(msg),
                        tool_calls: Vec::new(),
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        cur = cp.seq;
    }
    assert_eq!(
        store
            .finish_run_if_queue_empty(
                agent2,
                ChatRunRequest {
                    thread: thread2.clone(),
                    expected_run: run2,
                },
            )
            .await
            .unwrap()
            .outcome,
        FinishChatRunOutcome::Cleared
    );
    // Fork an off-branch sibling compaction directly off `root_msg` (outside `branch_start`'s subtree).
    let off_branch_msg = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread2.clone(),
                    parent: root_msg,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("off-branch-root".to_owned()),
                    tainted: false,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let off_branch_cp = append_as_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        next_mutation(
            &scope,
            &owner,
            AppendChat {
                thread: thread2.clone(),
                parent: off_branch_msg,
                kind: ChatEntryKind::Compaction,
                body: ChatInputBody::Text("off-branch-cp".to_owned()),
                tainted: false,
                referenced_notes: Vec::new(),
                compacts_through: Some(off_branch_msg),
                tool_calls: Vec::new(),
                egress_delta: None,
                interruption: None,
                proposed_diff: None,
                proposed_effect: None,
            },
        ),
    )
    .await
    .0
    .value
    .seq;
    let expected_rev = store
        .read_chat(
            ctx.clone(),
            ChatRead {
                thread: thread2.clone(),
                leaf: cur,
                before: None,
                after: Some(cur),
                max_entries: PageLimit::new(1).unwrap(),
            },
        )
        .await
        .unwrap()
        .thread
        .revision;
    let redact_mut = next_mutation(
        &scope,
        &owner,
        RedactChatEntry {
            thread: thread2.clone(),
            entry: branch_start,
            expected_thread_revision: expected_rev,
        },
    );
    let redacted_downward = store
        .redact_chat_entry(ctx.clone(), redact_mut.clone())
        .await
        .unwrap();
    assert!(
        !redacted_downward.replayed,
        "fresh redact_chat_entry must report replayed == false"
    );
    assert_eq!(
        redacted_downward.value.invalidated_contexts.len(),
        260,
        "multi-page Align-then-Spine path (260 compactions) must stale all 260 on-branch descendant compactions"
    );
    assert!(
        !redacted_downward
            .value
            .invalidated_contexts
            .contains(&off_branch_cp),
        "Align-then-Spine path must NOT invalidate off-branch sibling compaction"
    );
    // Replaying the exact same `RedactChatEntry` mutation must report `replayed == true`.
    let redacted_replayed = store
        .redact_chat_entry(ctx.clone(), redact_mut)
        .await
        .unwrap();
    assert!(
        redacted_replayed.replayed,
        "replayed redact_chat_entry must report replayed == true"
    );
    assert_eq!(
        redacted_replayed.value.invalidated_contexts,
        redacted_downward.value.invalidated_contexts
    );

    check_redaction_spine_budget(store, &ctx).await;

    // More than 4,096 checkpoints still fit the default budget. Force a
    // downward walk only in the middle case by lowering the spine limit.
    for raw_total in [4096u64, 4097, 4098] {
        let count = raw_total - 1;
        let th_id = ChatThreadId::from_bytes(random_bytes_16());
        store
            .create_chat(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    CreateChat {
                        thread: th_id.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner.clone(),
                        project_folder: None,
                        title: format!("Threshold {count}"),
                    },
                ),
            )
            .await
            .unwrap();
        let seed_root = store
            .append_chat(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        thread: th_id.clone(),
                        parent: ThreadEntrySeq::ZERO,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("seed-root".to_owned()),
                        tainted: false,
                        referenced_notes: Vec::new(),
                        compacts_through: None,
                        tool_calls: Vec::new(),
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                    },
                ),
            )
            .await
            .unwrap()
            .value
            .seq;
        let target_start = store
            .append_chat(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    AppendChat {
                        thread: th_id.clone(),
                        parent: seed_root,
                        kind: ChatEntryKind::Human,
                        body: ChatInputBody::Text("target-start".to_owned()),
                        tainted: false,
                        referenced_notes: Vec::new(),
                        compacts_through: None,
                        tool_calls: Vec::new(),
                        egress_delta: None,
                        interruption: None,
                        proposed_diff: None,
                        proposed_effect: None,
                    },
                ),
            )
            .await
            .unwrap()
            .value
            .seq;
        // On-branch chain: entries 3..(3 + count - 1) are `compaction` nodes descending
        // from `target_start` (entry_seq=2), plus 1 off-branch compaction sibling at
        // entry_seq = count + 3 descending directly from `seed_root` (entry_seq=1).
        let max_on = count + 2;
        let off_seq = count + 3;
        let rev_tag = format!("a{raw_total}");
        let (seed_on_sql, seed_off_sql) = if is_pg {
            (
                format!(
                    "INSERT INTO chat_entries(
                        space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                        tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                        referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                        anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                        checkpoint_stale, human_origin, body_format, compacts_through
                    )
                    SELECT '{sp}', '{th}', g, g - 1,
                           'rev_{rev_tag}' || lpad(to_hex(g), 27, '0'), 'compaction',
                           NULL, '{actor}', NULL, 'cp-' || g::text, NULL,
                           '[]', 0, 1, g - 1,
                           CASE WHEN g > 16 THEN g - 16 ELSE NULL END,
                           CASE WHEN g > 256 THEN g - 256 ELSE NULL END,
                           1, NULL, 0, 0, 0, 2
                    FROM generate_series(3, {max_on}) AS g",
                    sp = scope.space_id.as_str(),
                    th = th_id.as_str(),
                    actor = owner.as_str(),
                ),
                format!(
                    "INSERT INTO chat_entries(
                        space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                        tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                        referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                        anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                        checkpoint_stale, human_origin, body_format, compacts_through
                    )
                    VALUES (
                        '{sp}', '{th}', {off_seq}, 1,
                        'rev_{rev_tag}' || lpad(to_hex({off_seq}), 27, '0'), 'compaction',
                        NULL, '{actor}', NULL, 'off-cp', NULL,
                        '[]', 0, 1, 1, NULL, NULL, 1, NULL, 0, 0, 0, 1
                    )",
                    sp = scope.space_id.as_str(),
                    th = th_id.as_str(),
                    actor = owner.as_str(),
                ),
            )
        } else {
            (
                format!(
                    "WITH RECURSIVE seq(g) AS (
                        SELECT 3
                        UNION ALL
                        SELECT g + 1 FROM seq WHERE g < {max_on}
                    )
                    INSERT INTO chat_entries(
                        space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                        tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                        referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                        anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                        checkpoint_stale, human_origin, body_format, compacts_through
                    )
                    SELECT '{sp}', '{th}', g, g - 1,
                           'rev_{rev_tag}' || printf('%027x', g), 'compaction',
                           NULL, '{actor}', NULL, 'cp-' || g, NULL,
                           '[]', 0, 1, g - 1,
                           CASE WHEN g > 16 THEN g - 16 ELSE NULL END,
                           CASE WHEN g > 256 THEN g - 256 ELSE NULL END,
                           1, NULL, 0, 0, 0, 2
                    FROM seq",
                    sp = scope.space_id.as_str(),
                    th = th_id.as_str(),
                    actor = owner.as_str(),
                ),
                format!(
                    "INSERT INTO chat_entries(
                        space_id, thread_id, entry_seq, parent_seq, revision_id, kind,
                        tool_call_id, author_id, agent_run_id, inline_text, payload_blake3,
                        referenced_notes_json, ext_space_tainted, is_chain_node, branch_depth,
                        anc_16_seq, anc_256_seq, created_space_seq, redacted_at_seq,
                        checkpoint_stale, human_origin, body_format, compacts_through
                    )
                    VALUES (
                        '{sp}', '{th}', {off_seq}, 1,
                        'rev_{rev_tag}' || printf('%027x', {off_seq}), 'compaction',
                        NULL, '{actor}', NULL, 'off-cp', NULL,
                        '[]', 0, 1, 1, NULL, NULL, 1, NULL, 0, 0, 0, 1
                    )",
                    sp = scope.space_id.as_str(),
                    th = th_id.as_str(),
                    actor = owner.as_str(),
                ),
            )
        };
        store
            .execute_diagnostic_write_sql_for_test(&seed_on_sql)
            .await
            .unwrap();
        store
            .execute_diagnostic_write_sql_for_test(&seed_off_sql)
            .await
            .unwrap();
        store
            .execute_diagnostic_write_sql_for_test(&format!(
                "UPDATE chat_threads SET head_leaf_seq={max_on} WHERE space_id='{}' AND thread_id='{}'",
                scope.space_id.as_str(),
                th_id.as_str(),
            ))
            .await
            .unwrap();
        let rev_before = store
            .read_chat(
                ctx.clone(),
                ChatRead {
                    thread: th_id.clone(),
                    leaf: ThreadEntrySeq::new(max_on).unwrap(),
                    before: None,
                    after: Some(ThreadEntrySeq::new(max_on).unwrap()),
                    max_entries: PageLimit::new(1).unwrap(),
                },
            )
            .await
            .unwrap()
            .thread
            .revision;
        let hits_before = store.downward_compaction_fallback_hits_for_test();
        if raw_total == 4097 {
            // Exercise the downward CTE fallback deterministically by bounding
            // the mod-256 spine cap below this 4,096-deep chain's 16 spine nodes.
            store.set_max_anc256_spine_rows_for_test(Some(8));
        } else {
            store.set_max_anc256_spine_rows_for_test(None);
        }
        let res = store
            .redact_chat_entry(
                ctx.clone(),
                next_mutation(
                    &scope,
                    &owner,
                    RedactChatEntry {
                        thread: th_id.clone(),
                        entry: target_start,
                        expected_thread_revision: rev_before,
                    },
                ),
            )
            .await
            .unwrap();
        store.set_max_anc256_spine_rows_for_test(None);
        let hits_after = store.downward_compaction_fallback_hits_for_test();
        if raw_total == 4097 {
            assert!(
                hits_after > hits_before,
                "count={count} redaction with spine cap 8 must exercise downward CTE fallback"
            );
        } else {
            assert_eq!(
                hits_after, hits_before,
                "count={count} redaction must complete via paged Align-then-Spine without fallback"
            );
        }
        assert_eq!(
            res.value.invalidated_contexts.len() as u64,
            count,
            "count={count} redaction must invalidate all {count} on-branch compactions"
        );
        assert!(
            !res.value
                .invalidated_contexts
                .contains(&ThreadEntrySeq::new(off_seq).unwrap()),
            "count={count} redaction must NOT invalidate off-branch sibling compaction"
        );
    }

    // Verify `submit_user_chat_input` and `consume_chat_input` preserve leaf taint
    // across non-append outcomes (`Queued`, `Changed`, `AlreadyConsumed`, `BranchChanged`).
    let taint_thread = ChatThreadId::from_bytes(random_bytes_16());
    store
        .create_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: taint_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "Taint Preservation".to_owned(),
                },
            ),
        )
        .await
        .unwrap();
    let tainted_leaf = store
        .append_chat(
            ctx.clone(),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: taint_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("tainted-seed".to_owned()),
                    tainted: true,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let run_taint = AgentRunId::from_bytes(random_bytes_16());
    let agent_taint = claim_run(
        store,
        ctx.clone(),
        ChatAudience::Personal,
        &taint_thread,
        &run_taint,
        tainted_leaf,
    )
    .await;
    // Submit while a run is active -> `Queued` must taint a genuinely clean caller's
    // BranchTaint while keeping monotonic `chat_threads.ext_space_tainted_mask` set.
    let queued_ctx = owner_ctx(&scope, owner.clone());
    assert!(
        !queued_ctx.auth().taint().is_tainted(),
        "test setup requires queued_ctx to start untainted"
    );
    let queued_auth = queued_ctx.auth().clone();
    let queued_input_id = PendingInputId::from_bytes(random_bytes_16());
    let queued_out = store
        .submit_user_chat_input(
            queued_ctx,
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes(random_bytes_16()),
                    hash: ContentDigest::from_bytes([0x9C; 32]),
                },
                id: queued_input_id.clone(),
                thread: taint_thread.clone(),
                expected_leaf: tainted_leaf,
                body: "queued-on-tainted".to_owned(),
                mentions_agent: true,
            },
        )
        .await
        .unwrap();
    assert!(matches!(queued_out, SubmitUserChatOutcome::Queued(_)));
    assert!(
        queued_auth.taint().is_tainted(),
        "submit_user_chat_input Queued on tainted leaf must taint BranchTaint"
    );
    // Verify `list_pending_chat_inputs` sees the persisted row cleanly and taints a clean run.
    let list_agent_ctx = SpaceContext::new(
        owner_ctx(&scope, owner.clone())
            .auth()
            .for_agent_run(
                run_taint.clone(),
                scope.space_id.clone(),
                ChatAudience::Personal,
                owner_ctx(&scope, owner.clone()).auth().spaces().clone(),
            )
            .unwrap(),
        scope.clone(),
        ctx.budget.clone(),
    )
    .unwrap();
    assert!(!list_agent_ctx.auth().taint().is_tainted());
    let list_agent_auth = list_agent_ctx.auth().clone();
    let listed_pending = store
        .list_pending_chat_inputs(list_agent_ctx, taint_thread.clone())
        .await
        .unwrap();
    assert_eq!(listed_pending.len(), 1);
    assert!(
        list_agent_auth.taint().is_tainted(),
        "list_pending_chat_inputs on tainted thread/row must taint BranchTaint"
    );

    // Submit with stale UNTAINTED `expected_leaf: ZERO` when live `head_leaf_seq` is tainted ->
    // `Changed` must STILL taint a genuinely clean caller's BranchTaint!
    let changed_ctx = owner_ctx(&scope, owner.clone());
    assert!(
        !changed_ctx.auth().taint().is_tainted(),
        "test setup requires changed_ctx to start untainted"
    );
    let changed_auth = changed_ctx.auth().clone();
    let changed_out = store
        .submit_user_chat_input(
            changed_ctx,
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes(random_bytes_16()),
                    hash: ContentDigest::from_bytes([0x9D; 32]),
                },
                id: PendingInputId::from_bytes(random_bytes_16()),
                thread: taint_thread.clone(),
                expected_leaf: ThreadEntrySeq::ZERO,
                body: "stale-leaf".to_owned(),
                mentions_agent: true,
            },
        )
        .await
        .unwrap();
    assert!(matches!(changed_out, SubmitUserChatOutcome::Changed));
    assert!(
        changed_auth.taint().is_tainted(),
        "submit_user_chat_input Changed against tainted live head must taint BranchTaint"
    );

    // Consume the queued input once, then re-consume with a genuinely clean auth AND
    // untainted `current_leaf: ZERO` -> `AlreadyConsumed` and its idempotent replay
    // must BOTH taint BranchTaint!
    let _ = agent_taint;
    let first_consume = store
        .consume_chat_input(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                ConsumePending {
                    thread: taint_thread.clone(),
                    input: queued_input_id.clone(),
                    expected_active_run: run_taint.clone(),
                    expected_run: run_taint.clone(),
                    current_leaf: tainted_leaf,
                },
            ),
        )
        .await
        .unwrap();
    assert!(matches!(
        first_consume.value,
        ConsumedPending::Appended { ref entry, .. } if entry.tainted
    ));
    let recon_ctx = owner_ctx(&scope, owner.clone());
    assert!(
        !recon_ctx.auth().taint().is_tainted(),
        "test setup requires recon_ctx to start untainted"
    );
    let recon_auth = recon_ctx.auth().clone();
    let already_mut = next_mutation(
        &scope,
        &owner,
        ConsumePending {
            thread: taint_thread.clone(),
            input: queued_input_id,
            expected_active_run: run_taint.clone(),
            expected_run: run_taint.clone(),
            current_leaf: ThreadEntrySeq::ZERO,
        },
    );
    let already = store
        .consume_chat_input(recon_ctx, already_mut.clone())
        .await
        .unwrap();
    assert!(matches!(already.value, ConsumedPending::AlreadyConsumed));
    assert!(
        recon_auth.taint().is_tainted(),
        "consume_chat_input AlreadyConsumed with untainted current_leaf must taint BranchTaint"
    );
    let recon_replay_ctx = owner_ctx(&scope, owner.clone());
    assert!(!recon_replay_ctx.auth().taint().is_tainted());
    let recon_replay_auth = recon_replay_ctx.auth().clone();
    let already_replayed = store
        .consume_chat_input(recon_replay_ctx, already_mut)
        .await
        .unwrap();
    assert!(already_replayed.replayed);
    assert!(matches!(
        already_replayed.value,
        ConsumedPending::AlreadyConsumed
    ));
    assert!(
        recon_replay_auth.taint().is_tainted(),
        "idempotent replay of tainted AlreadyConsumed must taint BranchTaint"
    );

    // `BranchChanged` with tainted pending input (`ext_space_tainted = 1`) queued on an
    // untainted branch and consumed against a different untainted sibling branch:
    // both the initial `BranchChanged` and its idempotent replay must taint a clean caller!
    let bc_thread = ChatThreadId::from_bytes(random_bytes_16());
    store
        .create_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                CreateChat {
                    thread: bc_thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.clone(),
                    project_folder: None,
                    title: "BranchChanged Taint".to_owned(),
                },
            ),
        )
        .await
        .unwrap();
    let clean_root = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: bc_thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("clean-root".to_owned()),
                    tainted: false,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let clean_branch_a = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: bc_thread.clone(),
                    parent: clean_root,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("clean-branch-a".to_owned()),
                    tainted: false,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    store
        .fork_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                ForkChat {
                    thread: bc_thread.clone(),
                    parent: clean_root,
                },
            ),
        )
        .await
        .unwrap();
    let clean_branch_b = store
        .append_chat(
            owner_ctx(&scope, owner.clone()),
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: bc_thread.clone(),
                    parent: clean_root,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("clean-branch-b".to_owned()),
                    tainted: false,
                    referenced_notes: Vec::new(),
                    compacts_through: None,
                    tool_calls: Vec::new(),
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .seq;
    let run_bc = AgentRunId::from_bytes(random_bytes_16());
    let _agent_bc = claim_run(
        store,
        owner_ctx(&scope, owner.clone()),
        ChatAudience::Personal,
        &bc_thread,
        &run_bc,
        clean_branch_b,
    )
    .await;
    let tainted_submitter = owner_ctx(&scope, owner.clone());
    tainted_submitter.auth().taint().mark_external_read();
    let bc_input_id = PendingInputId::from_bytes(random_bytes_16());
    let bc_queued = store
        .submit_user_chat_input(
            tainted_submitter,
            SubmitUserChatInput {
                identity: CommandIdentity {
                    scope: scope.clone(),
                    actor: owner.clone(),
                    key: CommandKey::from_bytes(random_bytes_16()),
                    hash: ContentDigest::from_bytes([0x9E; 32]),
                },
                id: bc_input_id.clone(),
                thread: bc_thread.clone(),
                expected_leaf: clean_branch_b,
                body: "tainted-pending-on-clean-leaf".to_owned(),
                mentions_agent: true,
            },
        )
        .await
        .unwrap();
    assert!(matches!(bc_queued, SubmitUserChatOutcome::Queued(_)));
    store
        .execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE chat_pending_inputs SET queued_base_leaf_seq = {} WHERE space_id = '{}' AND thread_id = '{}' AND input_id = '{}'",
            clean_branch_a.get(),
            scope.space_id.as_str(),
            bc_thread.as_str(),
            bc_input_id.as_str(),
        ))
        .await
        .unwrap();
    // Also verify `list_pending_chat_inputs` taints a clean AgentRun when the thread's
    // head_leaf_seq (`clean_branch_b`) is untainted but a pending row has `ext_space_tainted = 1`.
    let list_bc_ctx = SpaceContext::new(
        owner_ctx(&scope, owner.clone())
            .auth()
            .for_agent_run(
                run_bc.clone(),
                scope.space_id.clone(),
                ChatAudience::Personal,
                owner_ctx(&scope, owner.clone()).auth().spaces().clone(),
            )
            .unwrap(),
        scope.clone(),
        ctx.budget.clone(),
    )
    .unwrap();
    assert!(!list_bc_ctx.auth().taint().is_tainted());
    let list_bc_auth = list_bc_ctx.auth().clone();
    let listed_bc = store
        .list_pending_chat_inputs(list_bc_ctx, bc_thread.clone())
        .await
        .unwrap();
    assert_eq!(listed_bc.len(), 1);
    assert!(
        list_bc_auth.taint().is_tainted(),
        "list_pending_chat_inputs must taint when a pending row has ext_space_tainted = 1 on an untainted head"
    );
    let bc_ctx = owner_ctx(&scope, owner.clone());
    assert!(!bc_ctx.auth().taint().is_tainted());
    let bc_auth = bc_ctx.auth().clone();
    let bc_mut = next_mutation(
        &scope,
        &owner,
        ConsumePending {
            thread: bc_thread,
            input: bc_input_id,
            expected_active_run: run_bc.clone(),
            expected_run: run_bc,
            current_leaf: clean_branch_b,
        },
    );
    let bc_out = store
        .consume_chat_input(bc_ctx, bc_mut.clone())
        .await
        .unwrap();
    assert!(matches!(
        bc_out.value,
        ConsumedPending::BranchChanged { queued, current }
            if queued == clean_branch_a && current == clean_branch_b
    ));
    assert!(
        bc_auth.taint().is_tainted(),
        "consume_chat_input BranchChanged for tainted pending row must taint BranchTaint"
    );
    let bc_replay_ctx = owner_ctx(&scope, owner.clone());
    assert!(!bc_replay_ctx.auth().taint().is_tainted());
    let bc_replay_auth = bc_replay_ctx.auth().clone();
    let bc_replayed = store
        .consume_chat_input(bc_replay_ctx, bc_mut)
        .await
        .unwrap();
    assert!(bc_replayed.replayed);
    assert!(matches!(
        bc_replayed.value,
        ConsumedPending::BranchChanged { queued, current }
            if queued == clean_branch_a && current == clean_branch_b
    ));
    assert!(
        bc_replay_auth.taint().is_tainted(),
        "idempotent replay of tainted BranchChanged must taint BranchTaint"
    );
}

#[tokio::test]
async fn sqlite_chat_replay_after_pushdown_and_adaptive_redaction() {
    let root = TempDataRoot::new("l7_chat_replay_after_sqlite");
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        sample_installation_id(0x9A),
        root.data_root(),
    ))
    .await
    .unwrap();
    run_chat_replay_after_and_redaction_suite(&store, false).await;
    runtime.shutdown().await.unwrap();

    // Verify unanalyzed SQLite EXPLAIN QUERY PLAN for the actual production downward
    // CTE uses `idx_chat_entries_parent` (never `idx_chat_entries_projection`), and
    // verify the actual production `SQLITE_READ_CHAT_WIN_SQL` stops at `parent_seq > after`
    // (returning only the 4-row suffix instead of walking the full 530-entry chain).
    use sqlx::Connection;
    let url = format!("sqlite:{}", root.data_root().canonical().display());
    let mut conn = sqlx::SqliteConnection::connect(&url).await.unwrap();
    let explain_sql = format!(
        "EXPLAIN QUERY PLAN {}",
        notarium_canonical::SQLITE_DESC_COMPACTIONS_DOWNWARD_SQL
    );
    let downward_plan: Vec<(i64, i64, i64, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(explain_sql))
            .bind(sample_space_id(0x9A).as_str())
            .bind(ChatThreadId::from_bytes([0x9B; 16]).as_str())
            .bind(1i64)
            .fetch_all(&mut conn)
            .await
            .unwrap();
    let plan_joined = downward_plan
        .into_iter()
        .map(|(_, _, _, detail)| detail)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        plan_joined.contains("idx_chat_entries_parent"),
        "unanalyzed SQLite downward CTE must use idx_chat_entries_parent, got:\n{plan_joined}"
    );
    assert!(
        !plan_joined.contains("idx_chat_entries_projection"),
        "unanalyzed SQLite downward CTE must not fall back to idx_chat_entries_projection:\n{plan_joined}"
    );
    let win_rows = sqlx::query(notarium_canonical::SQLITE_READ_CHAT_WIN_SQL)
        .bind(sample_space_id(0x9A).as_str())
        .bind(ChatThreadId::from_bytes([0x9B; 16]).as_str())
        .bind(530i64)
        .bind(200i64)
        .bind(526i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
    assert_eq!(
        win_rows.len(),
        4,
        "production SQLITE_READ_CHAT_WIN_SQL with after=526 must return only the 4-entry suffix"
    );
    conn.close().await.unwrap();
}

#[tokio::test]
async fn postgres_chat_replay_after_pushdown_and_adaptive_redaction() {
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let cfg = fixtures
        .open_pg_s3_config(sample_installation_id(0x9B), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(cfg).await.unwrap();
    run_chat_replay_after_and_redaction_suite(&store, true).await;
    runtime.shutdown().await.unwrap();

    // Verify PostgreSQL EXPLAIN on the production downward CTE can use
    // `idx_chat_entries_parent` (disabling seqscan on the tiny 531-row single-thread
    // fixture so the planner verifies partial-index predicate and column-order match).
    use sqlx::Connection;
    let mut conn = fixtures.open_raw_pg().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET search_path TO \"{schema}\""
    )))
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query("ANALYZE chat_entries")
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("SET enable_seqscan = off")
        .execute(&mut conn)
        .await
        .unwrap();
    let explain_sql = format!(
        "EXPLAIN {}",
        notarium_canonical::PG_DESC_COMPACTIONS_DOWNWARD_SQL
    );
    let pg_plan: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(explain_sql))
        .bind(sample_space_id(0x9A).as_str())
        .bind(ChatThreadId::from_bytes([0x9B; 16]).as_str())
        .bind(1i64)
        .fetch_all(&mut conn)
        .await
        .unwrap();
    let pg_plan_joined = pg_plan.join("\n");
    assert!(
        pg_plan_joined.contains("idx_chat_entries_parent"),
        "PostgreSQL downward CTE must use idx_chat_entries_parent, got:\n{pg_plan_joined}"
    );
    conn.close().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

struct OkArchiveLease;
impl notarium_core::ports::RevocationLease for OkArchiveLease {
    fn check(&self) -> Result<(), PortError> {
        Ok(())
    }
}
impl notarium_core::ports::ArchiveRevocationLease for OkArchiveLease {
    fn revalidate_archive(&self) -> notarium_core::ports::PortFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn with_archive_credential(ctx: SpaceContext) -> SpaceContext {
    let auth = ctx.auth();
    let verified = VerifiedHuman::attest(
        auth.principal().clone(),
        auth.grant().clone(),
        auth.spaces().clone(),
        false,
    )
    .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone);
    SpaceContext::new(
        EngineAuthContext::for_human(verified),
        ctx.scope().clone(),
        ctx.budget,
    )
    .unwrap()
}

#[tokio::test]
async fn oversized_export_jobs_are_rejected_and_hidden_exports_preserve_pagination() {
    use notarium_canonical::{ArchiveJobClass, codec};
    use notarium_core::ids::SpaceId;

    let fixtures = StorageTestFixtures::load_required();
    let local = TempDataRoot::new("oversized-export");
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(0xd3);
    let sqlite = CanonicalConfig::local_default(installation.clone(), local.data_root());
    let pg = fixtures.open_pg_s3_config(installation, &schema).await;
    let note = sample_note_id(0xd3);
    let notes = vec![note.clone(); codec::MAX_MSGPACK_DECODE_BYTES / note.as_str().len() + 1];

    for (config, postgres) in [(sqlite, false), (pg, true)] {
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let owner = sample_principal_id(0xd3);
        let scope = store
            .create_space(CreateSpaceSpec {
                space_id: sample_space_id(0xd3),
                incarnation: sample_incarnation(0xd3),
                root_folder_id: sample_folder_id(0xd3),
                slug: "oversized-export".into(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap()
            .scope;
        let ctx = || owner_ctx(&scope, owner.clone());
        let cut = store.read_space(&scope.space_id).await.unwrap().last_seq;
        // Direct `create_job` rejects archive kinds without delegation.
        let non_delegated = store
            .create_job(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    ContentJobKind::ExportSpace { encrypted: false },
                ),
            )
            .await;
        assert_validation_err(&non_delegated, ValidationReason::InvalidAuthority);

        // Oversized Export selection is rejected before per-note checks.
        let rejected = store
            .create_archive_job(
                with_archive_credential(ctx()),
                next_mutation(
                    &scope,
                    &owner,
                    ContentJobKind::Export {
                        notes: notes.clone(),
                        encrypted: false,
                    },
                ),
                Box::new(OkArchiveLease),
            )
            .await;
        assert_validation_err(&rejected, ValidationReason::BudgetExceeded);
        assert_eq!(
            store.read_space(&scope.space_id).await.unwrap().last_seq,
            cut
        );

        let enqueue_reindex = async || {
            store
                .create_job(
                    ctx(),
                    next_mutation(&scope, &owner, ContentJobKind::Reindex),
                )
                .await
                .unwrap()
                .value
                .id
        };
        let earlier = enqueue_reindex().await;
        let healthy = store
            .create_archive_job(
                with_archive_credential(ctx()),
                next_mutation(
                    &scope,
                    &owner,
                    ContentJobKind::ExportSpace { encrypted: false },
                ),
                Box::new(OkArchiveLease),
            )
            .await
            .unwrap()
            .value;

        // Schema CHECK enforces the 4 MiB payload_msgpack bound at the database layer.
        let oversized = vec![0u8; codec::MAX_MSGPACK_DECODE_BYTES + 1];
        let schema_reject_err = if postgres {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE \"{schema}\".content_jobs SET payload_msgpack=$1 WHERE space_id=$2 AND job_id=$3"
            )))
            .bind(&oversized)
            .bind(scope.space_id.as_str())
            .bind(healthy.id.as_str())
            .execute(&mut fixtures.open_raw_pg().await)
            .await
            .is_err()
        } else {
            sqlx::query(
                "UPDATE content_jobs SET payload_msgpack=$1 WHERE space_id=$2 AND job_id=$3",
            )
            .bind(&oversized)
            .bind(scope.space_id.as_str())
            .bind(healthy.id.as_str())
            .execute(&mut local.open_raw_sqlite().await)
            .await
            .is_err()
        };
        assert!(
            schema_reject_err,
            "DDL CHECK must reject >4 MiB payload_msgpack"
        );

        let queued_jobs = || ReadRequest::Open {
            query: JobQuery {
                states: vec![JobState::Queued],
                limit: PageLimit::new(8).unwrap(),
            },
            causal: CausalBasis::Exact(ReceiptSet::default()),
        };
        let queued = store.list_jobs(ctx(), queued_jobs()).await.unwrap();
        assert_eq!(
            queued.items.iter().map(|job| &job.id).collect::<Vec<_>>(),
            vec![&healthy.id, &earlier]
        );

        // A whole-Space export still requires all classes when encrypted=false.
        let restricted = |class| {
            let mut grants = ctx().auth().spaces().clone();
            grants
                .get_mut(&scope.space_id)
                .unwrap()
                .read_classes
                .remove(&class);
            SpaceContext::new(
                EngineAuthContext::for_human(VerifiedHuman::attest(
                    owner.clone(),
                    ctx().auth().grant().clone(),
                    grants,
                    false,
                )),
                scope.clone(),
                make_budget(),
            )
            .unwrap()
        };
        for missing in DocClass::all() {
            let reader = restricted(missing);
            assert!(matches!(
                store.get_job(reader.clone(), healthy.id.clone()).await,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ));
            let queued = store.list_jobs(reader, queued_jobs()).await.unwrap();
            assert_eq!(queued.items.len(), 1, "missing {missing:?}");
            assert_eq!(queued.items[0].id, earlier);
        }
        let reader = restricted(DocClass::EncryptedNote);
        let later = enqueue_reindex().await;
        let first = store
            .list_jobs(
                reader.clone(),
                ReadRequest::Open {
                    query: JobQuery {
                        states: vec![JobState::Queued, JobState::Running],
                        limit: PageLimit::new(1).unwrap(),
                    },
                    causal: CausalBasis::Exact(ReceiptSet::default()),
                },
            )
            .await
            .unwrap();
        assert_eq!(first.items.len(), 1);
        assert_eq!(first.items[0].id, later);
        let cursor = first.next.expect("another visible job after hidden export");
        assert_eq!(cursor.last.entity_id, later);
        let next = store
            .list_jobs(reader, ReadRequest::Continue { cursor })
            .await
            .unwrap();
        assert_eq!(next.items.len(), 1);
        assert_eq!(next.items[0].id, earlier);
        assert!(next.next.is_none());

        let claim = async || {
            store
                .claim_next_archive_job(
                    &make_budget(),
                    &scope,
                    "export-worker",
                    Duration::from_secs(30),
                    ArchiveJobClass::Export,
                )
                .await
                .unwrap()
        };
        let poll = async |after: Option<&SpaceId>, through: Option<&SpaceId>| {
            store
                .archive_job_scopes(
                    &make_budget(),
                    ArchiveJobClass::Export,
                    after,
                    through,
                    PageLimit::new(1).unwrap(),
                )
                .await
                .unwrap()
        };
        // After wrapping, a drained Space still bounds discovery. A Space
        // exactly at the boundary can be claimed, even on a full page.
        let drained = sample_space_id(0xd2);
        let wrapped = poll(None, Some(&drained)).await;
        assert!(wrapped.scopes.is_empty());
        assert!(wrapped.next.is_none());
        let inclusive = poll(None, Some(&scope.space_id)).await;
        assert_eq!(inclusive.scopes, std::slice::from_ref(&scope));
        assert!(inclusive.next.is_none());

        let claimed = claim().await.unwrap().job;
        assert_eq!(claimed.id, healthy.id);
        assert_eq!(claimed.state, JobState::Running);
        // A live lease consumes one visited Space even when there is no runnable job.
        // The worker must advance before polling the next page.
        let visited = poll(None, None).await;
        assert!(visited.scopes.is_empty());
        assert_eq!(visited.next.as_ref(), Some(&scope.space_id));
        let end = poll(visited.next.as_ref(), None).await;
        assert!(end.scopes.is_empty());
        assert!(end.next.is_none());
        let wrapped = poll(None, Some(&drained)).await;
        assert!(wrapped.scopes.is_empty());
        assert!(wrapped.next.is_none());

        if postgres {
            let enqueue = async || {
                store
                    .create_archive_job(
                        with_archive_credential(ctx()),
                        next_mutation(
                            &scope,
                            &owner,
                            ContentJobKind::ExportSpace { encrypted: false },
                        ),
                        Box::new(OkArchiveLease),
                    )
                    .await
                    .unwrap()
                    .value
                    .id
            };
            let first = enqueue().await;
            let second = enqueue().await;
            let mut lock = fixtures.open_raw_pg().await;
            let lock_sql = format!(
                "SELECT 1 FROM \"{schema}\".content_jobs WHERE space_id=$1 AND job_id=$2 FOR UPDATE"
            );
            let lock_job = async |conn: &mut sqlx::PgConnection, job: &JobId| {
                sqlx::query("BEGIN").execute(&mut *conn).await.unwrap();
                sqlx::query(sqlx::AssertSqlSafe(lock_sql.as_str()))
                    .bind(scope.space_id.as_str())
                    .bind(job.as_str())
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
            };
            lock_job(&mut lock, &first).await;
            assert_eq!(claim().await.unwrap().job.id, second);
            sqlx::query("ROLLBACK").execute(&mut lock).await.unwrap();
            assert_eq!(claim().await.unwrap().job.id, first);

            let expire_sql = format!(
                "UPDATE \"{schema}\".content_jobs SET lease_until_ms=$1 WHERE space_id=$2 AND job_id=$3"
            );
            let expire = async |conn: &mut sqlx::PgConnection, job: &JobId, until: i64| {
                sqlx::query(sqlx::AssertSqlSafe(expire_sql.as_str()))
                    .bind(until)
                    .bind(scope.space_id.as_str())
                    .bind(job.as_str())
                    .execute(&mut *conn)
                    .await
                    .unwrap();
            };
            expire(&mut lock, &first, 1).await;
            expire(&mut lock, &second, 0).await;
            assert_eq!(claim().await.unwrap().job.id, second);
            expire(&mut lock, &second, 0).await;
            lock_job(&mut lock, &second).await;
            assert_eq!(claim().await.unwrap().job.id, first);
            sqlx::query("ROLLBACK").execute(&mut lock).await.unwrap();
            assert_eq!(claim().await.unwrap().job.id, second);
        }
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn paged_archive_export_keeps_chat_appends_out_of_the_cut() {
    use notarium_canonical::UpdateSpaceSchema;
    use notarium_canonical::peers::{
        archive_export::{ExportChatBody, ExportData, StoredExport},
        archive_import::{ArchiveObject, ArchiveObjectKind},
    };
    let local = TempDataRoot::new("paged-archive-export");
    let fixtures = StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let pg = fixtures
        .open_pg_s3_config(sample_installation_id(0xb9), &schema)
        .await;
    let sqlite = CanonicalConfig::local_default(sample_installation_id(0xb8), local.data_root());
    for config in [sqlite, pg] {
        let postgres = matches!(
            config.sql,
            notarium_canonical::SqlBackendConfig::Postgres { .. }
        );
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let owner = sample_principal_id(0xb7);
        let scope = store
            .create_space(CreateSpaceSpec {
                space_id: sample_space_id(0xb7),
                incarnation: sample_incarnation(0xb7),
                root_folder_id: sample_folder_id(0xb7),
                slug: "paged-export".into(),
                kind: SpaceKind::Personal,
                owner: owner.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap()
            .scope;
        let ctx = || owner_ctx(&scope, owner.clone());
        let deepest = sample_note_id(0xd1);
        store
            .create_note(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    CreateNote {
                        folder_page: false,
                        note: deepest.clone(),
                        parent: None,
                        slug: "deep".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Deep\n".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let original_schema = "# Schema at the cut\n";
        let schema_note = sample_note_id(0xbe);
        let installed_schema = store
            .update_space_schema(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    UpdateSpaceSchema {
                        schema_note: schema_note.clone(),
                        parent: None,
                        slug: "original-schema".into(),
                        carrier: original_schema.into(),
                        schema: BTreeMap::new(),
                        expected_schema_revision: None,
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        store
            .delete_note(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    notarium_core::ports::DeleteNote {
                        note: schema_note,
                        disposition: notarium_core::ports::DeleteDisposition::Trash,
                    },
                ),
            )
            .await
            .unwrap();
        let first = sample_note_id(0xb7);
        store
            .create_note(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    CreateNote {
                        folder_page: false,
                        note: first.clone(),
                        parent: None,
                        slug: "before".into(),
                        class: DocClass::UserDoc,
                        carrier: "# Before\n\nKeep this cut.\n".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let thread = sample_thread_id(0xb7);
        store
            .create_chat(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    CreateChat {
                        thread: thread.clone(),
                        kind: ChatThreadKind::Personal,
                        owner: owner.clone(),
                        project_folder: None,
                        title: "Versioned chat".into(),
                    },
                ),
            )
            .await
            .unwrap();
        let append = |parent, text: &str| {
            next_mutation(
                &scope,
                &owner,
                AppendChat {
                    thread: thread.clone(),
                    parent,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text(text.into()),
                    tool_calls: Vec::new(),
                    compacts_through: None,
                    egress_delta: None,
                    interruption: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    referenced_notes: Vec::new(),
                    tainted: false,
                },
            )
        };
        let entry = store
            .append_chat(ctx(), append(ThreadEntrySeq::ZERO, "visible at the cut"))
            .await
            .unwrap()
            .value;
        // The selected leaf can precede the last retained branch.
        let writer = ctx();
        let chat_taint_mask =
            notarium_core::auth::TAINT_SECRET_CONTENT | notarium_core::auth::TAINT_EXTERNAL_SPACE;
        writer.auth().taint().mark_bits(chat_taint_mask);
        let sibling = store
            .append_chat(writer, append(entry.seq, "other branch"))
            .await
            .unwrap()
            .value;
        store
            .fork_chat(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    ForkChat {
                        thread: thread.clone(),
                        parent: entry.seq,
                    },
                ),
            )
            .await
            .unwrap();
        let job = store
            .create_archive_job(
                with_archive_credential(ctx()),
                next_mutation(
                    &scope,
                    &owner,
                    ContentJobKind::ExportSpace { encrypted: false },
                ),
                Box::new(OkArchiveLease),
            )
            .await
            .unwrap()
            .value;
        let claim = store
            .claim_next_job(
                &make_budget(),
                &scope,
                "export-probe",
                Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.job.id, job.id);
        let check_schema =
            |entries: &[notarium_canonical::peers::archive_export::ExportEntry]| {
                let entry = entries
                    .iter()
                    .find(|entry| entry.path == ".notarium/fields/schema.yaml")
                    .unwrap();
                assert!(
                    matches!(entry.data, ExportData::Blob(hash) if hash == notarium_syntax::content_digest(original_schema))
                );
                assert!(
                    !entries
                        .iter()
                        .any(|entry| entry.path == "original-schema.md")
                );
            };
        let compact = store.capture_archive_export(&ctx(), &claim).await.unwrap();
        check_schema(&compact.entries);
        assert!(compact.entries.iter().any(|entry| entry.path == "deep.md"));
        // The automatic cut can fall back to pages when the compact
        // transaction exhausts its 50 ms budget, even for this small Space.
        let header = compact
            .entries
            .iter()
            .find_map(|entry| match &entry.data {
                ExportData::Chat(chat) => Some(&chat.header),
                ExportData::PagedChat(header, _) => Some(header),
                ExportData::Blob(_) => None,
            })
            .expect("missing exported chat");
        assert_eq!(header.thread, thread);
        assert_eq!(header.taint_mask(), chat_taint_mask);
        compact.release().await.unwrap();

        // Bulk-load the valid depth boundary to exercise both snapshot readers
        // without benchmarking 256 individual folder mutations.
        let mut parent = sample_folder_id(0xb7);
        let mut deep_folders = Vec::new();
        for depth in 1_u128..=256 {
            let folder = notarium_core::ids::FolderId::from_bytes(depth.to_be_bytes());
            deep_folders.push(format!(
                "('{}','{folder}','{parent}',0,'x','x','x',0,'active',0,'rev_{depth:032x}',0,0,0,0)",
                scope.space_id
            ));
            parent = folder;
        }
        store.execute_diagnostic_write_sql_for_test(&format!(
            "INSERT INTO folder_heads(space_id,folder_id,parent_folder_id,is_root,slug,slug_fold,display_name,
             is_project,lifecycle_state,rev_seq,head_rev_id,created_seq,updated_seq,updated_at_sec,updated_at_nsec)
             VALUES {}", deep_folders.join(",")
        )).await.unwrap();
        store.execute_diagnostic_write_sql_for_test(&format!(
            "UPDATE note_heads SET parent_folder_id='{parent}' WHERE space_id='{}' AND note_id='{deepest}'", scope.space_id
        )).await.unwrap();
        let deep_path = format!("{}deep.md", "x/".repeat(256));
        let deep = store.capture_archive_export(&ctx(), &claim).await.unwrap();
        check_schema(&deep.entries);
        assert!(deep.entries.iter().any(|entry| entry.path == deep_path));
        deep.release().await.unwrap();

        // The caller can run out of time between registration and page one.
        // An abandoned manifest must also release its registered cut.
        let mut short = ctx();
        short.budget.remaining = Duration::from_millis(250);
        let mut registered = false;
        let stalled = tokio::time::timeout(
            Duration::from_secs(3),
            store.capture_archive_export_paged(&short, &claim, async {
                registered = true;
                std::future::pending().await
            }),
        )
        .await
        .expect("capture must stop at the caller deadline");
        assert!(registered);
        assert!(matches!(stalled, Err(PortError::DeadlineExceeded(_))));
        let cuts = format!(
            "UPDATE archive_export_cuts SET cutoff_seq=cutoff_seq WHERE space_id='{}'",
            scope.space_id
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while store
                .execute_diagnostic_write_sql_for_test(&cuts)
                .await
                .unwrap()
                != 0
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed-out export cut leaked");

        // The first registration commits, but the writer loses the ACK.
        // Only the fresh cut may be visible when page reads begin.
        let faults = store.writer_faults().unwrap();
        let lose_ack = &faults.drop_auxiliary_commit_response_once;
        lose_ack.store(true, std::sync::atomic::Ordering::SeqCst);
        let recovered = store
            .capture_archive_export_paged(&ctx(), &claim, async {
                assert!(!lose_ack.load(std::sync::atomic::Ordering::SeqCst));
                assert_eq!(store.execute_diagnostic_write_sql_for_test(&cuts).await?, 1);
                Ok(())
            })
            .await
            .unwrap();
        check_schema(&recovered.entries);
        recovered.release().await.unwrap();
        assert_eq!(
            store
                .execute_diagnostic_write_sql_for_test(&cuts)
                .await
                .unwrap(),
            0
        );

        let rename = |note, slug: &str| {
            next_mutation(
                &scope,
                &owner,
                notarium_core::ports::RenameNote {
                    plan: None,
                    note,
                    slug: slug.into(),
                    title: None,
                },
            )
        };
        let mut latest_leaf = None;
        let cut = store
            .capture_archive_export_paged(
                &ctx(),
                &claim,
                Box::pin(async {
                    store
                        .update_space_schema(
                            ctx(),
                            next_mutation(
                                &scope,
                                &owner,
                                UpdateSpaceSchema {
                                    schema_note: sample_note_id(0xbd),
                                    parent: None,
                                    slug: "new-schema".into(),
                                    carrier: "# After the cut\n".into(),
                                    schema: BTreeMap::new(),
                                    expected_schema_revision: Some(
                                        installed_schema.schema_revision,
                                    ),
                                },
                            ),
                        )
                        .await?;
                    latest_leaf = Some(
                        store
                            .append_chat(ctx(), append(entry.seq, "written after the cut"))
                            .await?
                            .value
                            .seq,
                    );
                    store.rename_note(ctx(), rename(first, "after")).await?;
                    store
                        .create_note(
                            ctx(),
                            next_mutation(
                                &scope,
                                &owner,
                                CreateNote {
                                    folder_page: false,
                                    note: sample_note_id(0xbc),
                                    parent: None,
                                    slug: "new-after-cut".into(),
                                    class: DocClass::UserDoc,
                                    carrier: "# New\n\nNot in the retained snapshot.\n".into(),
                                },
                            ),
                        )
                        .await?;
                    Ok(())
                }),
            )
            .await
            .unwrap();
        eprintln!("versioned export registration: {:?}", cut.snapshot_elapsed);
        assert!(cut.snapshot_elapsed < Duration::from_millis(50));
        assert_eq!(cut.entries.len(), 4);
        check_schema(&cut.entries);
        assert!(cut.entries.iter().any(|entry| entry.path == deep_path));
        assert!(cut.entries.iter().any(|entry| entry.path == "before.md"));
        let (header, chat) = cut
            .entries
            .iter()
            .find_map(|entry| {
                if let ExportData::PagedChat(header, chat) = &entry.data {
                    Some((header, chat))
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(header.head, entry.seq.get());
        let contents = chat.page(&store, &make_budget(), 0).await.unwrap();
        assert_eq!(contents.len(), 2);
        assert_eq!(header.taint_mask(), chat_taint_mask);
        assert_eq!(contents[1].seq, sibling.seq.get());
        assert_eq!(contents[1].parent, Some(entry.seq.get()));
        assert!(
            matches!(&contents[0].body, ExportChatBody::Inline(text) if text == "visible at the cut")
        );
        assert!(
            chat.page(&store, &make_budget(), sibling.seq.get())
                .await
                .unwrap()
                .is_empty()
        );
        let latest_revision = store
            .read_chat(
                ctx(),
                ChatRead {
                    after: None,
                    thread: thread.clone(),
                    leaf: latest_leaf.unwrap(),
                    before: None,
                    max_entries: PageLimit::new(1).unwrap(),
                },
            )
            .await
            .unwrap()
            .thread
            .revision;
        store
            .redact_chat_entry(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    RedactChatEntry {
                        thread: thread.clone(),
                        entry: entry.seq,
                        expected_thread_revision: latest_revision,
                    },
                ),
            )
            .await
            .unwrap();
        assert!(chat.page(&store, &make_budget(), 0).await.is_err());
        let shadows = format!(
            "UPDATE archive_export_shadows SET payload=payload WHERE backup_id='{}'",
            cut.hold_id.as_str(),
        );
        assert_eq!(
            store
                .execute_diagnostic_write_sql_for_test(&shadows)
                .await
                .unwrap(),
            0
        );
        cut.release().await.unwrap();
        let purge_cut = store
            .capture_archive_export_paged(&ctx(), &claim, async { Ok(()) })
            .await
            .unwrap();
        store
            .delete_note(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    notarium_core::ports::DeleteNote {
                        note: sample_note_id(0xb7),
                        disposition: notarium_core::ports::DeleteDisposition::Purge,
                    },
                ),
            )
            .await
            .unwrap();
        assert!(
            store
                .read_verified_blob(
                    &scope,
                    notarium_syntax::content_digest("# Before\n\nKeep this cut.\n"),
                )
                .await
                .is_err()
        );
        let shadows = format!(
            "UPDATE archive_export_shadows SET payload=payload WHERE backup_id='{}'",
            purge_cut.hold_id.as_str(),
        );
        assert_eq!(
            store
                .execute_diagnostic_write_sql_for_test(&shadows)
                .await
                .unwrap(),
            0
        );
        purge_cut.release().await.unwrap();

        // Five heads include one purged note and a trashed old carrier.
        // Two ordinary notes, the installed schema and one chat fit exactly.
        let exact = store
            .capture_archive_export_paged_with_limit(&ctx(), &claim, 4, async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(exact.entries.len(), 4);
        exact.release().await.unwrap();
        let too_many = store
            .capture_archive_export_paged_with_limit(&ctx(), &claim, 3, async { Ok(()) })
            .await
            .map(drop);
        assert_validation_err(&too_many, ValidationReason::BudgetExceeded);

        // A rename advances the note revision even when the bytes stay the
        // same. A rename after registration must only affect the next cut.
        let schema_body = "# After the cut\n";
        let installed = notarium_syntax::content_digest(schema_body);
        let schema_id = sample_note_id(0xbd);
        let check_carrier = async |public: Option<(&str, ContentDigest)>,
                                   rename_to: Option<&str>| {
            for paged in [false, true] {
                let snapshot = if paged {
                    store
                        .capture_archive_export_paged(&ctx(), &claim, async {
                            if let Some(slug) = rename_to {
                                store
                                    .rename_note(ctx(), rename(schema_id.clone(), slug))
                                    .await?;
                            }
                            Ok(())
                        })
                        .await
                } else {
                    store.capture_archive_export(&ctx(), &claim).await
                }
                .unwrap();
                let blob = |path: &str| {
                    snapshot.entries.iter().find_map(|entry| match entry.data {
                        ExportData::Blob(hash) if entry.path == path => Some(hash),
                        _ => None,
                    })
                };
                assert_eq!(blob(".notarium/fields/schema.yaml"), Some(installed));
                assert_eq!(snapshot.entries.len(), 4 + usize::from(public.is_some()));
                if let Some((path, digest)) = public {
                    assert_eq!(blob(path), Some(digest));
                }
                snapshot.release().await.unwrap();
            }
        };
        check_carrier(None, Some("renamed-schema")).await;
        check_carrier(Some(("renamed-schema.md", installed)), Some("new-schema")).await;
        // Returning to the installed slug still leaves a distinct revision.
        check_carrier(Some(("new-schema.md", installed)), None).await;

        let edited = "A newer note body.\n";
        let end = schema_body.len();
        let plan = patch::plan(
            schema_body,
            frontmatter::analyze(schema_body, DocClass::UserDoc)
                .unwrap()
                .carrier
                .body,
            vec![(
                CarrierEditOrigin::Body,
                ByteSpan::new(end, end).unwrap(),
                edited.into(),
            )],
        )
        .unwrap();
        store
            .edit_note(
                ctx(),
                next_mutation(
                    &scope,
                    &owner,
                    EditNote {
                        note: schema_id.clone(),
                        plan,
                    },
                ),
            )
            .await
            .unwrap();
        let edited_digest = notarium_syntax::content_digest(&format!("{schema_body}{edited}"));
        check_carrier(Some(("new-schema.md", edited_digest)), None).await;

        let delete_schema = async |disposition| {
            store
                .delete_note(
                    ctx(),
                    next_mutation(
                        &scope,
                        &owner,
                        notarium_core::ports::DeleteNote {
                            note: sample_note_id(0xbd),
                            disposition,
                        },
                    ),
                )
                .await
                .unwrap();
        };
        delete_schema(notarium_core::ports::DeleteDisposition::Trash).await;
        let with_schema = store.capture_archive_export(&ctx(), &claim).await.unwrap();
        assert!(
            with_schema
                .entries
                .iter()
                .any(|entry| entry.path == ".notarium/fields/schema.yaml")
        );
        let generation = with_schema.generation;
        with_schema.release().await.unwrap();
        delete_schema(notarium_core::ports::DeleteDisposition::Purge).await;
        assert!(
            store
                .check_export_generation(&make_budget(), &scope, generation)
                .await
                .is_err()
        );
        let after_purge = store.capture_archive_export(&ctx(), &claim).await.unwrap();
        assert!(
            after_purge
                .entries
                .iter()
                .all(|entry| entry.path != ".notarium/fields/schema.yaml")
        );
        let object = ArchiveObject {
            installation: store.installation_id().clone(),
            namespace: ContentDigest::from_bytes([1; 32]),
            scope: scope.clone(),
            id: notarium_core::ids::ArtifactId::from_bytes([1; 16]),
            kind: ArchiveObjectKind::Export,
            digest: ContentDigest::from_bytes([2; 32]),
            bytes: 1,
            segments: Vec::new(),
        };
        let reader = |encrypted: bool| {
            let mut grant = ctx().auth().spaces()[&scope.space_id].clone();
            if !encrypted {
                grant.read_classes.remove(&DocClass::EncryptedNote);
                grant.write_classes.remove(&DocClass::EncryptedNote);
            }
            let verified = VerifiedHuman::attest(
                owner.clone(),
                GrantId::from_bytes([8; 16]),
                BTreeMap::from([(scope.space_id.clone(), grant)]),
                true,
            )
            .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone);
            SpaceContext::new(
                EngineAuthContext::for_human(verified),
                scope.clone(),
                make_budget(),
            )
            .unwrap()
        };
        let download_ctx = || reader(true);
        assert!(matches!(
            store
                .open_committed_export(download_ctx(), &object.id, async |_| Err(
                    DomainError::AccessDenied.into()
                ))
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        let publish = async |kind, object: ArchiveObject, chat_taint_mask| {
            let publication_job = store
                .create_archive_job(
                    download_ctx(),
                    next_mutation(&scope, &owner, kind),
                    Box::new(Registration {
                        entered: Default::default(),
                        released: Default::default(),
                    }),
                )
                .await
                .unwrap()
                .value;
            let publication_claim = store
                .claim_next_job(
                    &make_budget(),
                    &scope,
                    "publication-test",
                    Duration::from_secs(30),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(publication_claim.job.id, publication_job.id);
            let id = object.id.clone();
            store
                .reserve_archive_upload(
                    &ctx(),
                    &publication_claim,
                    id.clone(),
                    object.kind.clone(),
                    object.bytes,
                    object.namespace,
                )
                .await
                .unwrap();
            store
                .complete_archive_job(
                    &make_budget(),
                    &scope,
                    &publication_claim,
                    JobCompletionOutcome::Exported(
                        notarium_canonical::peers::archive_export::ExportPublication {
                            descriptor: StoredExport {
                                object,
                                chat_taint_mask,
                            },
                            cut: after_purge.seq,
                            privacy_generation: after_purge.generation,
                            files: 1,
                        },
                    ),
                    ArchiveCommitAuthority::new(Box::new(Registration {
                        entered: Default::default(),
                        released: Default::default(),
                    })),
                )
                .await
                .unwrap();
            id
        };
        let selected = publish(
            ContentJobKind::Export {
                notes: vec![sample_note_id(0xbc)],
                encrypted: true,
            },
            ArchiveObject {
                id: ArtifactId::from_bytes([2; 16]),
                ..object.clone()
            },
            0,
        )
        .await;
        assert!(matches!(
            store
                .open_committed_export(reader(false), &selected, async |_| Ok(download_ctx()))
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        store
            .open_committed_export(download_ctx(), &selected, async |_| {
                Err(DomainError::AccessDenied.into())
            })
            .await
            .unwrap();
        let id = publish(
            ContentJobKind::ExportSpace { encrypted: false },
            object,
            chat_taint_mask,
        )
        .await;
        let pointer = store
            .open_committed_export(download_ctx(), &id, async |_| {
                Err(DomainError::AccessDenied.into())
            })
            .await
            .unwrap();
        assert_eq!(pointer.chat_taint_mask(), chat_taint_mask);
        enum StopAction {
            Cancel(notarium_core::ports::Cancellation),
            Delay(Duration),
        }
        struct StopOnCheck {
            calls: std::sync::atomic::AtomicUsize,
            action: StopAction,
        }
        impl RevocationLease for StopOnCheck {
            fn check(&self) -> Result<(), PortError> {
                // Skip the first check inside `authorize_export_chunk` so we exercise
                // cancellation/deadline enforcement at the `handoff_export_chunk` boundary.
                if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    return Ok(());
                }
                match &self.action {
                    StopAction::Cancel(request) => request.cancel(),
                    StopAction::Delay(duration) => std::thread::sleep(*duration),
                }
                Ok(())
            }
        }
        impl notarium_core::ports::ArchiveRevocationLease for StopOnCheck {
            fn revalidate_archive(&self) -> notarium_core::ports::PortFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }
        let cancelled = make_budget();
        let cancel = StopOnCheck {
            calls: std::sync::atomic::AtomicUsize::new(0),
            action: StopAction::Cancel(cancelled.cancellation.clone()),
        };
        let mut expiring = make_budget();
        expiring.remaining = Duration::from_millis(250);
        let delay = StopOnCheck {
            calls: std::sync::atomic::AtomicUsize::new(0),
            action: StopAction::Delay(expiring.remaining + Duration::from_millis(1)),
        };
        for (call, registration) in [(cancelled, cancel), (expiring, delay)] {
            let readers = notarium_core::ports::RegisteredArchiveReaders {
                caller: download_ctx(),
                origin: None,
                lease: Arc::new(registration),
            };
            let permit = store
                .authorize_export_chunk(&pointer, &call, &readers)
                .await
                .unwrap();
            let (send, queue) = tokio::sync::oneshot::channel();
            let result = store
                .handoff_export_chunk(&call, permit, move || {
                    send.send(b'x').unwrap();
                    Ok(())
                })
                .await;
            if call.cancellation.is_cancelled() {
                assert!(matches!(result, Err(PortError::Cancelled(_))));
            } else {
                assert!(matches!(result, Err(PortError::DeadlineExceeded(_))));
            }
            assert!(queue.await.is_err());
        }
        let readers = notarium_core::ports::RegisteredArchiveReaders {
            caller: download_ctx(),
            origin: None,
            lease: Arc::new(Registration {
                entered: Default::default(),
                released: Default::default(),
            }),
        };
        let transfer = make_budget();
        let permit = store
            .authorize_export_chunk(&pointer, &transfer, &readers)
            .await
            .unwrap();
        let (send, mut queue) = tokio::sync::mpsc::channel(1);
        let slot = send.reserve_owned().await.unwrap();
        let cancel = transfer.cancellation.clone();
        store
            .handoff_export_chunk(&transfer, permit, move || {
                slot.send(b'x');
                cancel.cancel();
                Ok(())
            })
            .await
            .expect("an enqueued chunk has a committed receipt");
        assert_eq!(queue.try_recv().unwrap(), b'x');
        after_purge.release().await.unwrap();

        // Each title exceeds a whole page of short titles. An append must
        // preserve the first thread's unescaped title and its original tip.
        let changed = sample_thread_id(0xc0);
        let unchanged = sample_thread_id(0xc1);
        let escaped = "\u{1}".repeat(2 * 1024 * 1024);
        let plain = "x".repeat(escaped.len());
        for (id, title) in [(&changed, &escaped), (&unchanged, &plain)] {
            store
                .create_chat(
                    ctx(),
                    next_mutation(
                        &scope,
                        &owner,
                        CreateChat {
                            thread: id.clone(),
                            kind: ChatThreadKind::Personal,
                            owner: owner.clone(),
                            project_folder: None,
                            title: title.clone(),
                        },
                    ),
                )
                .await
                .unwrap();
        }
        let titles = store
            .capture_archive_export_paged(
                &ctx(),
                &claim,
                Box::pin(async {
                    let mut mutation = append(ThreadEntrySeq::ZERO, "after the title cut");
                    mutation.input.thread = changed.clone();
                    store.append_chat(ctx(), mutation).await?;
                    Ok(())
                }),
            )
            .await
            .unwrap();
        for (id, title) in [(&changed, &escaped), (&unchanged, &plain)] {
            let (header, entries) = titles
                .entries
                .iter()
                .find_map(|file| match &file.data {
                    ExportData::PagedChat(header, entries) if header.thread == *id => {
                        Some((header, entries))
                    }
                    _ => None,
                })
                .unwrap();
            assert!(header.title == *title);
            assert_eq!(header.head, 0);
            assert!(
                entries
                    .page(&store, &make_budget(), 0)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        let raw_title = format!(
            "UPDATE archive_export_shadows SET payload=payload
             WHERE backup_id='{}' AND entity_kind='thread' AND entity_id='{changed}'
               AND octet_length(thread_title)={} AND octet_length(payload)<1024",
            titles.hold_id.as_str(),
            escaped.len()
        );
        assert_eq!(
            store
                .execute_diagnostic_write_sql_for_test(&raw_title)
                .await
                .unwrap(),
            1
        );
        titles.release().await.unwrap();

        use notarium_canonical::peers::archive_import::ArchiveCommitAuthority;
        use notarium_canonical::{ArchiveJobClass, JobCompletionOutcome};
        use notarium_core::{
            error::{CommitEffect, PortError},
            ports::{MaintenanceContext, RevocationLease, ServiceAuthority, ServicePurpose},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        store
            .advance_space_lease(
                &MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                    budget: make_budget(),
                },
                &scope,
                LeaseEpoch::new(2).unwrap(),
            )
            .await
            .unwrap();
        assert!(
            store
                .heartbeat_job_lease(
                    &make_budget(),
                    &scope,
                    &job.id,
                    &claim.lease_owner,
                    claim.job.lease,
                    Duration::from_secs(30),
                    0,
                    None,
                )
                .await
                .is_err()
        );
        assert!(
            store
                .archive_job_scopes(
                    &make_budget(),
                    ArchiveJobClass::Export,
                    None,
                    None,
                    PageLimit::new(64).unwrap()
                )
                .await
                .unwrap()
                .scopes
                .contains(&scope),
            "a live worker lease from the previous Space epoch is immediately reclaimable",
        );
        let new_claim = store
            .claim_next_archive_job(
                &make_budget(),
                &scope,
                "second-export-probe",
                Duration::from_secs(30),
                ArchiveJobClass::Export,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(new_claim.job.id, job.id);
        assert!(new_claim.job.lease > claim.job.lease);

        struct Registration {
            entered: Arc<AtomicBool>,
            released: Arc<AtomicBool>,
        }
        impl RevocationLease for Registration {
            fn check(&self) -> Result<(), PortError> {
                self.entered.store(true, Ordering::Release);
                Ok(())
            }
        }
        impl notarium_core::ports::ArchiveRevocationLease for Registration {
            fn revalidate_archive(&self) -> notarium_core::ports::PortFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }
        }
        impl Drop for Registration {
            fn drop(&mut self) {
                self.released.store(true, Ordering::Release);
            }
        }
        let entered = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let authority = ArchiveCommitAuthority::new(Box::new(Registration {
            entered: entered.clone(),
            released: released.clone(),
        }));
        let fault = store.writer_faults().unwrap();
        fault
            .pre_commit_space_delays
            .lock()
            .await
            .insert(scope.space_id.clone(), Duration::from_millis(350));
        let mut budget = make_budget();
        budget.remaining = Duration::from_secs(5);
        let cancelled = budget.cancellation.clone();
        let writer = store.clone();
        let writing_scope = scope.clone();
        let waiter = tokio::spawn(async move {
            writer
                .complete_archive_job(
                    &budget,
                    &writing_scope,
                    &new_claim,
                    JobCompletionOutcome::Failed {
                        completed_units: 0,
                        total_units: None,
                        error_ref: notarium_core::ids::ContentDigest::from_bytes([0; 32]),
                    },
                    authority,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !entered.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cancelled.cancel();
        assert!(
            matches!(waiter.await.unwrap(), Err(PortError::Internal(failure)) if failure.effect() == CommitEffect::Unknown)
        );
        assert!(!released.load(Ordering::Acquire));
        tokio::time::timeout(Duration::from_secs(2), async {
            while !released.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            store.get_job(ctx(), job.id).await.unwrap().state,
            notarium_core::ports::JobState::Failed
        );
        if postgres {
            let selected = store
                .create_archive_job(
                    with_archive_credential(ctx()),
                    next_mutation(
                        &scope,
                        &owner,
                        ContentJobKind::Export {
                            notes: vec![sample_note_id(0xbc)],
                            encrypted: false,
                        },
                    ),
                    Box::new(OkArchiveLease),
                )
                .await
                .unwrap()
                .value;
            let claim = store
                .claim_next_job(
                    &make_budget(),
                    &scope,
                    "budget-probe",
                    Duration::from_secs(30),
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(claim.job.id, selected.id);
            let mut lock = fixtures.open_raw_pg().await;
            sqlx::query("BEGIN").execute(&mut lock).await.unwrap();
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "LOCK TABLE \"{schema}\".folder_heads IN ACCESS EXCLUSIVE MODE"
            )))
            .execute(&mut lock)
            .await
            .unwrap();
            let result = store.capture_archive_export(&ctx(), &claim).await.map(drop);
            sqlx::query("ROLLBACK").execute(&mut lock).await.unwrap();
            assert_validation_err(&result, ValidationReason::BudgetExceeded);
        }
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}

#[tokio::test]
async fn shared_space_export_filters_peer_personal_chats_and_handoff_avoids_wal_writes() {
    use notarium_canonical::peers::{
        archive_export::{ExportPublication, StoredExport},
        archive_import::{ArchiveCommitAuthority, ArchiveObject, ArchiveObjectKind},
    };
    use notarium_core::ports::RegisteredArchiveReaders;

    let fixtures = StorageTestFixtures::load_required();
    let local = TempDataRoot::new("shared-export-chats");
    let schema = fixtures.fresh_pg_schema();
    let installation = sample_installation_id(0xe7);
    let sqlite = CanonicalConfig::local_default(installation.clone(), local.data_root());
    let pg = fixtures
        .open_pg_s3_config(installation.clone(), &schema)
        .await;

    for (config, postgres) in [(sqlite, false), (pg, true)] {
        let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
        let member_a = sample_principal_id(0xe7);
        let member_b = sample_principal_id(0xe8);
        let scope = store
            .create_space(CreateSpaceSpec {
                space_id: sample_space_id(0xe7),
                incarnation: sample_incarnation(0xe7),
                root_folder_id: sample_folder_id(0xe7),
                slug: "shared-export".into(),
                kind: SpaceKind::Shared,
                owner: member_a.clone(),
                active_epoch: LeaseEpoch::new(1).unwrap(),
                initial_last_seq: SpaceSeq::ZERO,
                created_at: None,
            })
            .await
            .unwrap()
            .scope;
        let ctx_for = |principal: &PrincipalId, role: SpaceRole, grant_seed: u8| {
            let verified = VerifiedHuman::attest(
                principal.clone(),
                GrantId::from_bytes([grant_seed; 16]),
                BTreeMap::from([(
                    scope.space_id.clone(),
                    SpaceGrant {
                        role,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                )]),
                false,
            )
            .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone);
            SpaceContext::new(
                EngineAuthContext::for_human(verified),
                scope.clone(),
                make_budget(),
            )
            .unwrap()
        };
        let ctx_a = || ctx_for(&member_a, SpaceRole::Owner, 0xe7);
        let ctx_b = || ctx_for(&member_b, SpaceRole::Editor, 0xe8);

        let own_thread = sample_thread_id(0xe1);
        let peer_thread = sample_thread_id(0xe2);
        let group_thread = sample_thread_id(0xe3);
        for (ctx, principal, thread, kind, title, body) in [
            (
                ctx_a(),
                &member_a,
                &own_thread,
                ChatThreadKind::Personal,
                "Member A Private",
                "member a private message",
            ),
            (
                ctx_b(),
                &member_b,
                &peer_thread,
                ChatThreadKind::Personal,
                "Member B Private",
                "member b secret message",
            ),
            (
                ctx_a(),
                &member_a,
                &group_thread,
                ChatThreadKind::SpaceGroup,
                "Team Group",
                "shared group message",
            ),
        ] {
            store
                .create_chat(
                    ctx.clone(),
                    next_mutation(
                        &scope,
                        principal,
                        CreateChat {
                            thread: thread.clone(),
                            kind,
                            owner: principal.clone(),
                            project_folder: None,
                            title: title.into(),
                        },
                    ),
                )
                .await
                .unwrap();
            store
                .append_chat(
                    ctx,
                    next_mutation(
                        &scope,
                        principal,
                        AppendChat {
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            thread: thread.clone(),
                            parent: ThreadEntrySeq::ZERO,
                            kind: ChatEntryKind::Human,
                            body: ChatInputBody::Text(body.into()),
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .unwrap();
        }

        let job = store
            .create_archive_job(
                ctx_a(),
                next_mutation(
                    &scope,
                    &member_a,
                    ContentJobKind::ExportSpace { encrypted: false },
                ),
                Box::new(OkArchiveLease),
            )
            .await
            .unwrap()
            .value;
        let claim = store
            .claim_next_job(
                &make_budget(),
                &scope,
                "shared-export-worker",
                Duration::from_secs(30),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.job.id, job.id);

        let expected_paths: BTreeSet<String> = BTreeSet::from([
            format!("chats/{own_thread}.jsonl"),
            format!("chats/{group_thread}.jsonl"),
        ]);
        let peer_path = format!("chats/{peer_thread}.jsonl");

        // Compact cut includes member A's Personal chat and SpaceGroup chat,
        // while excluding member B's Personal chat without failing.
        let compact = store
            .capture_archive_export(&ctx_a(), &claim)
            .await
            .unwrap();
        let compact_paths: BTreeSet<String> =
            compact.entries.iter().map(|e| e.path.clone()).collect();
        assert_eq!(compact_paths, expected_paths);
        assert!(!compact_paths.contains(&peer_path));
        compact.release().await.unwrap();

        // Versioned paged cut applies the exact same visibility filter.
        let paged = store
            .capture_archive_export_paged(&ctx_a(), &claim, async { Ok(()) })
            .await
            .unwrap();
        let paged_paths: BTreeSet<String> = paged.entries.iter().map(|e| e.path.clone()).collect();
        assert_eq!(paged_paths, expected_paths);
        assert!(!paged_paths.contains(&peer_path));
        let cut_seq = paged.seq;
        let cut_gen = paged.generation;
        paged.release().await.unwrap();

        // Publish and hand off a chunk; on SQLite, handoff must emit zero WAL
        // writes and never bump `sqlite_commit_generation`.
        let artifact_id = ArtifactId::from_bytes([0xe7; 16]);
        let namespace = ContentDigest::from_bytes([0xe7; 32]);
        store
            .reserve_archive_upload(
                &ctx_a(),
                &claim,
                artifact_id.clone(),
                ArchiveObjectKind::Export,
                64,
                namespace,
            )
            .await
            .unwrap();
        store
            .complete_archive_job(
                &make_budget(),
                &scope,
                &claim,
                JobCompletionOutcome::Exported(ExportPublication {
                    descriptor: StoredExport {
                        object: ArchiveObject {
                            id: artifact_id.clone(),
                            kind: ArchiveObjectKind::Export,
                            installation: installation.clone(),
                            scope: scope.clone(),
                            namespace,
                            bytes: 64,
                            digest: ContentDigest::from_bytes([0xe9; 32]),
                            segments: Vec::new(),
                        },
                        chat_taint_mask: 0,
                    },
                    cut: cut_seq,
                    privacy_generation: cut_gen,
                    files: 2,
                }),
                ArchiveCommitAuthority::new(Box::new(OkArchiveLease)),
            )
            .await
            .unwrap();

        let pointer = store
            .open_committed_export(ctx_a(), &artifact_id, async |_| {
                Err(DomainError::AccessDenied.into())
            })
            .await
            .unwrap();
        let readers = RegisteredArchiveReaders {
            caller: ctx_a(),
            origin: None,
            lease: Arc::new(OkArchiveLease),
        };
        let gen_before = store.sqlite_commit_generation();
        let auth_gen_before = store.sqlite_auth_commit_generation();
        for _ in 0..4 {
            let chunk_budget = make_budget();
            let permit = store
                .authorize_export_chunk(&pointer, &chunk_budget, &readers)
                .await
                .unwrap();
            let delivered = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&delivered);
            store
                .handoff_export_chunk(&chunk_budget, permit, move || {
                    flag.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .await
                .unwrap();
            assert!(delivered.load(Ordering::SeqCst));
        }
        if !postgres {
            assert_eq!(
                store.sqlite_commit_generation(),
                gen_before,
                "handoff_export_chunk must not write to WAL or bump sqlite_commit_generation"
            );
            assert_eq!(
                store.sqlite_auth_commit_generation(),
                auth_gen_before,
                "handoff_export_chunk must not bump sqlite_auth_commit_generation"
            );
        }
        runtime.shutdown().await.unwrap();
    }
    fixtures.drop_pg_schema(&schema).await;
}
