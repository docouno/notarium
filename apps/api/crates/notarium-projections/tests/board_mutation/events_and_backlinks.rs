use notarium_canonical::CreateFolderSpec;
use notarium_core::{
    auth::SpaceLifecycle,
    model::NoteRef,
    ports::{
        AppendChat, BackupParticipantPort, BoardDelta, ChatEntryKind, ChatInputBody, ChatPort,
        ChatThreadKind, ContentJob, ContentJobKind, CreateChat, DeleteDisposition, DeleteNote,
        EntityId, EventBusPort, JobState, PageLimit, PortStream, RedactChatEntry, SpaceEvent,
        SpaceEventKind,
    },
    receipt::{AwaitWatermarks, ChangeCursor},
};

use super::*;

fn subscriber(
    owner: &SpaceContext,
    principal: PrincipalId,
    project: Option<FolderId>,
) -> SpaceContext {
    let mut grants = owner.auth().spaces().clone();
    let entry = grants.get_mut(&owner.scope().space_id).unwrap();
    entry.project_root = project;
    entry.role = SpaceRole::Viewer;
    let auth = EngineAuthContext::for_human(VerifiedHuman::attest(
        principal,
        GrantId::from_bytes(random_bytes()),
        grants,
        false,
    ));
    SpaceContext::new(auth, owner.scope().clone(), budget()).unwrap()
}

async fn next(stream: &mut dyn PortStream<SpaceEvent>) -> SpaceEvent {
    tokio::time::timeout(Duration::from_secs(4), stream.next())
        .await
        .unwrap()
        .unwrap()
        .expect("event stream is open")
}

async fn publish(bus: &dyn EventBusPort, event: SpaceEvent) {
    bus.publish(
        MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::EventPublication),
            budget: budget(),
        },
        event,
    )
    .await
    .unwrap();
}

async fn project_note(
    store: &CanonicalStore,
    owner: &SpaceContext,
    project: &FolderId,
    slug: &str,
    carrier: String,
) -> NoteId {
    store
        .create_note(
            owner.clone(),
            mutation(
                owner,
                CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes(random_bytes()),
                    parent: Some(project.clone()),
                    slug: slug.into(),
                    class: DocClass::UserDoc,
                    carrier,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .note
}

pub(super) async fn exercise(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    let (scope, owner) = open_space(store).await;
    let project = FolderId::from_bytes(random_bytes());
    store
        .create_folder(CreateFolderSpec {
            scope: scope.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: project.clone(),
            parent: None,
            slug: "event-project".into(),
            display_name: "Event project".into(),
            is_project: true,
            project_slug: Some("event-project".into()),
            actor: owner.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let target = project_note(
        store,
        &owner,
        &project,
        "backlink-target",
        "# Target\n".into(),
    )
    .await;
    let key = ViewKey::from_bytes([17; 16]);
    let board = project_note(
        store,
        &owner,
        &project,
        "event-board",
        format!("\x60\x60\x60nota\nid: {key}\ntype: board\ngroup_by: status\n\x60\x60\x60\n"),
    )
    .await;
    let outsider = subscriber(&owner, PrincipalId::from_bytes(random_bytes()), None);
    let scoped_owner = subscriber(
        &owner,
        owner.auth().principal().clone(),
        Some(project.clone()),
    );
    let thread = ChatThreadId::from_bytes(random_bytes());
    store
        .create_chat(
            owner.clone(),
            mutation(
                &owner,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: owner.auth().principal().clone(),
                    project_folder: Some(project),
                    title: "Private backlink source".into(),
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &scope).await;

    let engine = runtime.engine();
    let bus = engine.event_bus();
    let after = ChangeCursor {
        scope: scope.clone(),
        after: store.read_space(&scope.space_id).await.unwrap().last_seq,
    };
    let mut allowed = bus.subscribe(owner.clone(), after.clone()).await.unwrap();
    let mut hidden = bus
        .subscribe(outsider.clone(), after.clone())
        .await
        .unwrap();
    let mut scoped = bus.subscribe(scoped_owner.clone(), after).await.unwrap();
    let reference = NoteRef {
        space_id: scope.space_id.clone(),
        note_id: target.clone(),
    };
    let appended = store
        .append_chat(
            owner.clone(),
            mutation(
                &owner,
                AppendChat {
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    egress_delta: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("See the target".into()),
                    referenced_notes: vec![reference.clone(), reference],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    let seq = appended.receipt.seq();
    sync(store, runtime, &scope).await;

    loop {
        if let SpaceEventKind::Changed(change) = next(&mut *allowed).await.kind {
            assert_eq!(change.entity, EntityId::Thread(thread.clone()));
            break;
        }
    }
    let scope_event = |kind| SpaceEvent {
        scope: scope.clone(),
        seq,
        kind,
    };
    let marker = || scope_event(SpaceEventKind::Lifecycle(SpaceLifecycle::Active));
    let board_delta = scope_event(SpaceEventKind::Board(BoardDelta {
        scope: scope.clone(),
        seq,
        view: ViewRef { note: board, key },
        groups: Vec::new(),
        ranks: vec![(target.clone(), "a".into())],
    }));
    let job = scope_event(SpaceEventKind::Job(ContentJob {
        id: JobId::from_bytes(random_bytes()),
        kind: ContentJobKind::Export {
            notes: vec![target.clone()],
            encrypted: false,
        },
        state: JobState::Queued,
        completed_units: 0,
        total_units: None,
        lease: LeaseEpoch::new(1).unwrap(),
        artifacts: Vec::new(),
    }));
    assert!(bus.publish(projection_context(), marker()).await.is_err());
    publish(&bus, board_delta).await;
    publish(&bus, job).await;
    publish(&bus, marker()).await;

    let count =
        |event: &SpaceEventKind| matches!(event, SpaceEventKind::Board(_) | SpaceEventKind::Job(_));
    let mut author_events = 0;
    loop {
        let event = next(&mut *allowed).await;
        if matches!(event.kind, SpaceEventKind::Lifecycle(_)) {
            break;
        }
        author_events += usize::from(count(&event.kind));
    }
    assert_eq!(author_events, 2);
    loop {
        let event = next(&mut *hidden).await;
        if matches!(event.kind, SpaceEventKind::Lifecycle(_)) {
            break;
        }
        assert!(
            !matches!(event.kind, SpaceEventKind::Changed(change) if change.entity == EntityId::Thread(thread.clone()))
        );
    }
    loop {
        let event = next(&mut *scoped).await;
        if matches!(event.kind, SpaceEventKind::Lifecycle(_)) {
            break;
        }
        assert!(!count(&event.kind));
    }

    let causal = CausalBasis::Exact(ReceiptSet::new([appended.receipt]).unwrap());
    let limit = PageLimit::new(50).unwrap();
    let allowed_links = engine
        .chat_backlinks_page(scoped_owner, &target, causal, None, limit)
        .await
        .unwrap();
    assert_eq!(allowed_links.links.len(), 1);
    assert_eq!(allowed_links.links[0].thread.id, thread);
    assert_eq!(allowed_links.links[0].entry, appended.value.seq);
    assert_eq!(allowed_links.links[0].title, "Private backlink source");
    let latest = || CausalBasis::Await(AwaitWatermarks::default());
    let invisible = engine
        .chat_backlinks_page(
            outsider,
            &target,
            latest(),
            None,
            PageLimit::new(1).unwrap(),
        )
        .await
        .unwrap();
    assert!(invisible.links.is_empty() && invisible.next.is_none());

    let latest_thread = store
        .read_projection_chat_head(&projection_context(), &scope, None, &thread)
        .await
        .unwrap()
        .unwrap()
        .thread;
    store
        .redact_chat_entry(
            owner.clone(),
            mutation(
                &owner,
                RedactChatEntry {
                    thread,
                    entry: appended.value.seq,
                    expected_thread_revision: latest_thread.revision,
                },
            ),
        )
        .await
        .unwrap();
    assert!(
        engine
            .chat_backlinks_page(owner, &target, latest(), None, limit)
            .await
            .unwrap()
            .links
            .is_empty()
    );
}

pub(super) async fn exercise_restored_target(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
    derived: &DerivedStore,
) {
    let (source, source_owner) = open_space(store).await;
    let (target, target_owner) = open_space(store).await;
    let (unrelated, unrelated_owner) = open_space(store).await;
    let restored_note = note(
        store,
        &target_owner,
        "restored-target",
        DocClass::UserDoc,
        "# Restored target\n".into(),
    )
    .await
    .note;
    let purged_note = note(
        store,
        &target_owner,
        "purged-target",
        DocClass::UserDoc,
        "# Purged target\n".into(),
    )
    .await
    .note;
    let unrelated_note = note(
        store,
        &unrelated_owner,
        "unrelated-target",
        DocClass::UserDoc,
        "# Unrelated target\n".into(),
    )
    .await
    .note;

    let mut grants = source_owner.auth().spaces().clone();
    grants.extend(target_owner.auth().spaces().clone());
    grants.extend(unrelated_owner.auth().spaces().clone());
    let viewer = EngineAuthContext::for_human(VerifiedHuman::attest(
        source_owner.auth().principal().clone(),
        GrantId::from_bytes(random_bytes()),
        grants,
        false,
    ));
    let viewer_at =
        |scope: &HistoryScope| SpaceContext::new(viewer.clone(), scope.clone(), budget()).unwrap();
    let source_ctx = viewer_at(&source);
    let thread = ChatThreadId::from_bytes(random_bytes());
    store
        .create_chat(
            source_ctx.clone(),
            mutation(
                &source_ctx,
                CreateChat {
                    thread: thread.clone(),
                    kind: ChatThreadKind::Personal,
                    owner: source_ctx.auth().principal().clone(),
                    project_folder: None,
                    title: "Unchanged source".into(),
                },
            ),
        )
        .await
        .unwrap();
    let appended = store
        .append_chat(
            source_ctx.clone(),
            mutation(
                &source_ctx,
                AppendChat {
                    tool_calls: Vec::new(),
                    interruption: None,
                    compacts_through: None,
                    egress_delta: None,
                    proposed_diff: None,
                    proposed_effect: None,
                    thread: thread.clone(),
                    parent: ThreadEntrySeq::ZERO,
                    kind: ChatEntryKind::Human,
                    body: ChatInputBody::Text("Three links".into()),
                    referenced_notes: vec![
                        NoteRef {
                            space_id: target.space_id.clone(),
                            note_id: restored_note.clone(),
                        },
                        NoteRef {
                            space_id: target.space_id.clone(),
                            note_id: purged_note.clone(),
                        },
                        NoteRef {
                            space_id: unrelated.space_id.clone(),
                            note_id: unrelated_note.clone(),
                        },
                    ],
                    tainted: false,
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &source).await;
    sync(store, runtime, &target).await;
    sync(store, runtime, &unrelated).await;
    let engine = runtime.engine();
    let latest = || CausalBasis::Await(AwaitWatermarks::default());
    let limit = PageLimit::new(50).unwrap();
    let original = engine
        .chat_backlinks_page(viewer_at(&target), &restored_note, latest(), None, limit)
        .await
        .unwrap();
    assert_eq!(original.links.len(), 1);
    assert_eq!(original.links[0].thread.id, thread);

    store
        .delete_note(
            target_owner.clone(),
            mutation(
                &target_owner,
                DeleteNote {
                    note: purged_note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &target).await;
    let cutoff = store.read_space(&target.space_id).await.unwrap().last_seq;
    let replacement = HistoryScope {
        space_id: target.space_id.clone(),
        incarnation: HistoryIncarnation::from_bytes(random_bytes()),
    };
    store
        .restore_cursors(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: budget(),
            },
            vec![ChangeCursor {
                scope: replacement.clone(),
                after: cutoff,
            }],
        )
        .await
        .unwrap();
    assert!(
        engine
            .chat_backlinks_page(viewer_at(&target), &restored_note, latest(), None, limit)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            match engine
                .wait_for_projected(&replacement, cutoff, &budget())
                .await
            {
                Ok(cut) => {
                    assert_eq!(cut.projected_seq, cutoff);
                    break;
                }
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason
                        == notarium_core::error::ValidationReason::HistoryIncarnationMismatch =>
                {
                    tokio::task::yield_now().await;
                }
                Err(error) => panic!("restored target failed to seed: {error:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store.read_space(&source.space_id).await.unwrap().last_seq,
        appended.receipt.seq()
    );

    let reseeded = engine
        .chat_backlinks_page(
            viewer_at(&replacement),
            &restored_note,
            latest(),
            None,
            limit,
        )
        .await
        .unwrap();
    assert_eq!(reseeded.links, original.links);
    let other = engine
        .chat_backlinks_page(
            viewer_at(&unrelated),
            &unrelated_note,
            latest(),
            None,
            limit,
        )
        .await
        .unwrap();
    assert_eq!(other.links, original.links);

    // `chat_backlinks_page` must ignore archived foreign Spaces in caller-supplied
    // `CausalBasis::Await` watermarks (neither disclosing head seq via causal-ahead
    // errors nor tainting the caller), whereas an active foreign Space is checked.
    let archived_source_rec = store
        .create_space(CreateSpaceSpec {
            space_id: SpaceId::from_bytes(random_bytes()),
            incarnation: HistoryIncarnation::from_bytes(random_bytes()),
            root_folder_id: FolderId::from_bytes(random_bytes()),
            slug: format!("backlink-arch-{}", hex::encode(random_bytes())),
            kind: SpaceKind::Shared,
            owner: source_owner.auth().principal().clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let archived_source = archived_source_rec.scope;
    sync(store, runtime, &archived_source).await;
    notarium_core::ports::ControlCatalogPort::change_lifecycle(
        store,
        budget(),
        notarium_core::receipt::AccountCommandIdentity {
            owner: source_owner.auth().principal().clone(),
            actor: source_owner.auth().principal().clone(),
            key: notarium_core::ids::CommandKey::from_bytes(random_bytes()),
            hash: notarium_core::ids::ContentDigest::from_bytes(
                *blake3::hash(&random_bytes()).as_bytes(),
            ),
            expected: notarium_core::ids::ControlRevision::ZERO,
        },
        archived_source.clone(),
        SpaceLifecycle::Archived,
    )
    .await
    .unwrap();
    let viewer_with_arch_grants = BTreeMap::from([
        (
            unrelated.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
        (
            archived_source.space_id.clone(),
            SpaceGrant {
                role: SpaceRole::Owner,
                read_classes: DocClass::all(),
                write_classes: DocClass::all(),
                project_root: None,
            },
        ),
    ]);
    // Use an `AgentRun` pinned to `unrelated` (so `archived_source` is a foreign Space
    // that WOULD trigger cross-space taint when active) rather than a `DirectHuman` without `write_space`.
    let human_with_arch = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            source_owner.auth().principal().clone(),
            GrantId::from_bytes(random_bytes()),
            viewer_with_arch_grants.clone(),
            false,
        )
        .with_human_management(true),
    );
    let viewer_with_arch = human_with_arch
        .for_agent_run(
            notarium_core::ids::AgentRunId::from_bytes(random_bytes()),
            unrelated.space_id.clone(),
            notarium_core::auth::ChatAudience::Personal,
            viewer_with_arch_grants,
        )
        .unwrap();
    let ahead_causal = CausalBasis::Await(AwaitWatermarks::at(
        archived_source.clone(),
        SpaceSeq::new(999_999).unwrap(),
    ));
    let archived_page = engine
        .chat_backlinks_page(
            SpaceContext::new(viewer_with_arch.clone(), unrelated.clone(), budget()).unwrap(),
            &unrelated_note,
            ahead_causal.clone(),
            None,
            limit,
        )
        .await
        .expect("chat_backlinks_page must skip archived foreign Spaces in CausalBasis");
    assert!(archived_page.links.is_empty());
    assert!(
        !viewer_with_arch.taint().is_tainted(),
        "skipping an archived foreign Space in chat_backlinks_page must not taint AgentRun"
    );

    // Unarchiving the foreign Space re-enables causal head verification on the same watermark,
    // AND reading against the now-active foreign Space MUST taint the same AgentRun!
    notarium_core::ports::ControlCatalogPort::change_lifecycle(
        store,
        budget(),
        notarium_core::receipt::AccountCommandIdentity {
            owner: source_owner.auth().principal().clone(),
            actor: source_owner.auth().principal().clone(),
            key: notarium_core::ids::CommandKey::from_bytes(random_bytes()),
            hash: notarium_core::ids::ContentDigest::from_bytes(
                *blake3::hash(&random_bytes()).as_bytes(),
            ),
            expected: notarium_core::ids::ControlRevision::ZERO,
        },
        archived_source.clone(),
        SpaceLifecycle::Active,
    )
    .await
    .unwrap();
    let active_ahead = engine
        .chat_backlinks_page(
            SpaceContext::new(viewer_with_arch.clone(), unrelated.clone(), budget()).unwrap(),
            &unrelated_note,
            ahead_causal,
            None,
            limit,
        )
        .await;
    assert!(
        matches!(
            active_ahead,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidCutoff
        ),
        "once active, ahead watermark on foreign Space must be checked and rejected with InvalidCutoff, got {active_ahead:?}"
    );
    let active_seq = store
        .read_space(&archived_source.space_id)
        .await
        .unwrap()
        .last_seq;
    let active_page = engine
        .chat_backlinks_page(
            SpaceContext::new(viewer_with_arch.clone(), unrelated.clone(), budget()).unwrap(),
            &unrelated_note,
            CausalBasis::Await(AwaitWatermarks::at(archived_source, active_seq)),
            None,
            limit,
        )
        .await
        .expect("active foreign Space watermark at current head must succeed");
    assert!(active_page.links.is_empty());
    assert!(
        viewer_with_arch.taint().is_tainted(),
        "positive control: reading an active foreign Space in chat_backlinks_page MUST taint the AgentRun"
    );

    assert!(
        derived
            .chat_ref_page(
                &replacement,
                &purged_note,
                None,
                PageLimit::new(10).unwrap()
            )
            .await
            .unwrap()
            .is_empty()
    );

    // The unseeded candidate still has the pre-restore purge guard and no
    // watermark. A committed purge finds that guard before writing its marker.
    let new_owner =
        SpaceContext::new(target_owner.auth().clone(), replacement.clone(), budget()).unwrap();
    store
        .delete_note(
            new_owner.clone(),
            mutation(
                &new_owner,
                DeleteNote {
                    note: restored_note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &replacement).await;
    assert!(
        derived
            .chat_ref_page(
                &replacement,
                &restored_note,
                None,
                PageLimit::new(10).unwrap()
            )
            .await
            .unwrap()
            .is_empty()
    );
}
