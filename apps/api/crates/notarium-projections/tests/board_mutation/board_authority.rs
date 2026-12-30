use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use notarium_canonical::{CreateFolderSpec, domain::common::MAX_FOLDER_DEPTH};
use notarium_core::{
    DomainError,
    auth::{ChatAudience, SpaceLifecycle, SpaceRole},
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{AgentRunId, FolderId, LeaseEpoch, NoteId, ViewKey},
    patch::CarrierEditOrigin,
    ports::{
        BoardDelta, ChangeRead, ChangeReadResult, CreateNote, EditNote, EventBusPort, GroupCount,
        GroupKey, MaintenanceContext, MoveBoardCard, MoveNote, NoteRevision, NoteWritePort,
        PageLimit, RankExpectation, ServiceAuthority, ServicePurpose, SpaceContext, SpaceEvent,
        SpaceEventKind, StructuralReadPort, ViewGraphPort, ViewQuery, ViewRef, ViewResult,
    },
    query::{FieldFilterAstV1, Predicate, ReadRequest},
    receipt::{AwaitWatermarks, CausalBasis, ChangeCursor},
    value::{ScalarValue, YamlValue},
};
use notarium_projections::ProjectionEngine;

use super::{CanonicalStore, ProjectorRuntime, budget, mutation, open_space, random_bytes, sync};

mod project_reads;

pub(super) async fn exercise(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    board_move_envelope_validates_before_receipts(store, runtime).await;
    implicit_root_source(store, runtime).await;
    for recursive in [false, true] {
        stale_board_aggregate(store, runtime, recursive).await;
    }
    hidden_stale_board_aggregate(store, runtime).await;
    hidden_board_overflow(store, runtime).await;
    graph_settlement_requires_full_space_access(store, runtime).await;
    for nested in [false, true] {
        scoped_board_refresh(store, runtime, nested).await;
    }
    Box::pin(project_reads::exercise(store, runtime)).await;
    mixed_provider_ceiling_board_hides_unranked_cards(store, runtime).await;
    ack_retry_delivers_the_published_change(store, runtime).await;
    reopened_feed_refreshes_the_published_command(store, runtime).await;
    first_change_racing_projection_subscription_is_delivered(store, runtime).await;
    purge_reseed_refreshes_only_after_readiness(store, runtime).await;
    Box::pin(rollback_preserves_updated_at_sort_and_pre_run_manual_order(
        store, runtime,
    ))
    .await;
    Box::pin(keeper_readonly_abilities_isolation_on_changes_events_and_graph(store, runtime)).await;
    Box::pin(hard_purge_of_current_schema_clears_without_resurrecting_superseded(store, runtime))
        .await;
}

async fn board_move_envelope_validates_before_receipts(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    use notarium_core::{
        ids::{LineageEpoch, PrincipalId},
        ports::{AbilityScope, Preconditions},
    };

    let (scope, owner) = open_space(store).await;
    let project = folder(store, &owner, None, "envelope-project", true)
        .await
        .unwrap();
    let (view, carrier) = create_view(
        store,
        &owner,
        &project,
        "envelope-board",
        "board",
        "{scope: project}",
        "group_by: status\nfilter: {exists: status}\n",
    )
    .await;
    let card = create_note(
        store,
        &owner,
        Some(project),
        "envelope-card",
        "---\nstatus: todo\n---\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;
    let mut request = mutation(
        &owner,
        MoveBoardCard {
            view,
            note: card.note,
            group: group("done"),
            before: None,
            after: None,
            fields: BTreeMap::from([("status".into(), Some(YamlValue::String("done".into())))]),
            expected_note: card.revision.clone(),
            expected_view: carrier.revision.clone(),
            expected_rank: RankExpectation::Absent,
        },
    );
    request.preconditions = Preconditions {
        revision: Some(card.revision),
        lease: Some(LeaseEpoch::ZERO),
        lineage: Some(LineageEpoch::ZERO),
        ..Default::default()
    };
    let unsupported = [
        Preconditions {
            ability_scope: Some(AbilityScope::Space(scope.space_id.clone())),
            ..request.preconditions.clone()
        },
        Preconditions {
            schema_revision: Some(None),
            ..request.preconditions.clone()
        },
        Preconditions {
            schema_revision: Some(Some(carrier.revision)),
            ..request.preconditions.clone()
        },
    ];
    let before = store.read_space(&scope.space_id).await.unwrap().last_seq;
    for preconditions in &unsupported {
        let mut invalid = request.clone();
        invalid.preconditions = preconditions.clone();
        let mut wrong_identity = invalid.clone();
        wrong_identity.identity.actor = PrincipalId::from_bytes(random_bytes());
        assert!(matches!(
            store.move_board_card(owner.clone(), wrong_identity).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidAuthority
        ));
        for resources_exist in [true, false] {
            if !resources_exist {
                invalid.input.note = NoteId::from_bytes(random_bytes());
                invalid.input.view.note = NoteId::from_bytes(random_bytes());
            }
            for _ in 0..2 {
                let error = store
                    .move_board_card(owner.clone(), invalid.clone())
                    .await
                    .unwrap_err();
                assert!(
                    matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                        if diagnostic.reason == ValidationReason::InvalidState),
                    "unsupported board envelope must fail before resource lookup: {error:?}"
                );
            }
        }
    }
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        before
    );

    // The rejected attempts must leave the key available for a valid board move.
    let committed = store
        .move_board_card(owner.clone(), request.clone())
        .await
        .unwrap();
    assert!(!committed.replayed);
    let replayed = store
        .move_board_card(owner.clone(), request.clone())
        .await
        .unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.receipt, committed.receipt);
    assert_eq!(
        replayed.value.revision.revision,
        committed.value.revision.revision
    );
    for preconditions in unsupported {
        let mut invalid = request.clone();
        invalid.preconditions = preconditions;
        let error = store
            .move_board_card(owner.clone(), invalid)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState),
            "unsupported board envelope must fail before receipt lookup: {error:?}"
        );
    }
    assert_eq!(
        store.read_space(&scope.space_id).await.unwrap().last_seq,
        committed.receipt.seq()
    );
}

async fn ack_retry_delivers_the_published_change(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    let (scope, owner) = open_space(store).await;
    sync(store, runtime, &scope).await;
    let engine = runtime.engine();
    let after = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let seq = after.checked_next().unwrap();
    let mut stream = engine
        .event_bus()
        .subscribe(
            owner.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after,
            },
        )
        .await
        .unwrap();
    let failed = engine.fail_projection_ack_for_test(&scope, seq).unwrap();
    let note = create_note(store, &owner, None, "one-change", "One change".into()).await;
    tokio::time::timeout(Duration::from_secs(5), failed)
        .await
        .expect("the published command reaches its injected ACK failure")
        .unwrap();
    engine
        .wait_for_projected(&scope, seq, &budget())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if event.seq == seq
                && matches!(event.kind, SpaceEventKind::Changed(change)
                    if change.entity == notarium_core::ports::EntityId::Note(note.note.clone()))
            {
                break;
            }
        }
    })
    .await
    .expect("retrying ACK delivers the existing change without another write");
}

async fn reopened_feed_refreshes_the_published_command(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    let (scope, owner) = open_space(store).await;
    let visible = folder(store, &owner, None, "visible", true).await.unwrap();
    let hidden = folder(store, &owner, None, "hidden", true).await.unwrap();
    sync(store, runtime, &scope).await;
    let engine = runtime.engine();
    let after = ChangeCursor {
        scope: scope.clone(),
        after: store.read_space(&scope.space_id).await.unwrap().last_seq,
    };
    let bus = engine.event_bus();
    let mut interested = bus
        .subscribe(project_pat(&owner, &visible), after.clone())
        .await
        .unwrap();
    let mut unrelated = bus
        .subscribe(project_pat(&owner, &hidden), after)
        .await
        .unwrap();

    let mut recovered = Vec::new();
    for (after_publish, slug) in [(false, "ack-reset"), (true, "post-publish-reset")] {
        let seq = store
            .read_space(&scope.space_id)
            .await
            .unwrap()
            .last_seq
            .checked_next()
            .unwrap();
        let failed = if after_publish {
            engine.fail_projection_after_publish_for_test(&scope, seq)
        } else {
            engine.fail_projection_ack_with_internal_for_test(&scope, seq)
        }
        .unwrap();
        create_note(
            store,
            &owner,
            Some(visible.clone()),
            slug,
            "# Visible".into(),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(5), failed)
            .await
            .expect("the durable command reaches the injected connection failure")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = interested.next().await.unwrap().unwrap();
                if event.seq == seq {
                    assert!(matches!(event.kind, SpaceEventKind::ResyncRequired));
                    break;
                }
            }
        })
        .await
        .expect("reopening a feed refreshes the affected reader without a later write");
        recovered.push(seq);
    }

    // A later write gives the unrelated stream a deterministic queue boundary.
    let note = create_note(store, &owner, Some(hidden), "next-change", "# Next".into()).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = unrelated.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::Changed(_) | SpaceEventKind::ResyncRequired
                    if recovered.contains(&event.seq) =>
                {
                    panic!("the recovery exposed a different project's command");
                }
                SpaceEventKind::Changed(change)
                    if change.entity == notarium_core::ports::EntityId::Note(note.note.clone()) =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the reopened feed delivers later authorized changes");
}

async fn first_change_racing_projection_subscription_is_delivered(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    use notarium_core::ids::{SpaceId, SpaceSeq};

    let space_id = SpaceId::from_bytes(random_bytes());
    let engine = runtime.engine();
    let mut pause = engine
        .pause_before_zero_feed_subscription_for_test(&space_id)
        .unwrap();
    let (scope, owner) = super::open_space_with_id(store, space_id).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        pause.reached_feed_boundary_for_test(),
    )
    .await
    .expect("the empty cut is published before opening the internal feed")
    .unwrap();
    let mut stream = engine
        .event_bus()
        .subscribe(
            owner.clone(),
            ChangeCursor {
                scope,
                after: SpaceSeq::ZERO,
            },
        )
        .await
        .unwrap();
    let note = create_note(store, &owner, None, "first-change", "# First".into()).await;
    let first = SpaceSeq::ZERO.checked_next().unwrap();
    assert_eq!(
        store
            .read_space(&owner.scope().space_id)
            .await
            .unwrap()
            .last_seq,
        first
    );
    pause.resume_for_test().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if event.seq == first {
                assert!(matches!(event.kind, SpaceEventKind::Changed(change)
                    if change.entity == notarium_core::ports::EntityId::Note(note.note.clone())));
                break;
            }
        }
    })
    .await
    .expect("the first change reaches the existing subscriber without a later write");
}

async fn purge_reseed_refreshes_only_after_readiness(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    use notarium_core::{
        ids::{SpaceId, SpaceSeq},
        ports::{DeleteDisposition, DeleteNote},
    };

    let engine = runtime.engine();
    let space_id = SpaceId::from_bytes(random_bytes());
    let mut first_subscribe = engine
        .pause_before_zero_feed_subscription_for_test(&space_id)
        .unwrap();
    let (scope, owner) = super::open_space_with_id(store, space_id).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        first_subscribe.reached_feed_boundary_for_test(),
    )
    .await
    .unwrap()
    .unwrap();
    let mut stream = engine
        .event_bus()
        .subscribe(
            owner.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after: SpaceSeq::ZERO,
            },
        )
        .await
        .unwrap();
    let erased = create_note(store, &owner, None, "erased-note", "# Erased".into()).await;
    let retained = create_note(store, &owner, None, "retained-note", "# Retained".into()).await;
    let mut trash = mutation(
        &owner,
        DeleteNote {
            note: erased.note.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    trash.preconditions.revision = Some(erased.revision);
    let trashed = store.delete_note(owner.clone(), trash).await.unwrap();
    let mut purge = mutation(
        &owner,
        DeleteNote {
            note: erased.note.clone(),
            disposition: DeleteDisposition::Purge,
        },
    );
    purge.preconditions.revision = Some(trashed.value.revision);
    let purged = store.delete_note(owner.clone(), purge).await.unwrap();
    let mut reseed = engine.pause_before_recovery_for_test(&scope).unwrap();
    first_subscribe.resume_for_test().await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        reseed.reached_feed_boundary_for_test(),
    )
    .await
    .expect("the erased journal requires a reseed")
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), stream.next())
            .await
            .is_err(),
        "the stream waits until the replacement cut can serve reads"
    );
    reseed.resume_for_test().await.unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("the reseed wakes the subscriber without a later command")
        .unwrap()
        .unwrap();
    assert!(matches!(ready.kind, SpaceEventKind::ResyncRequired));
    assert_eq!(ready.seq, SpaceSeq::ZERO);
    let snapshot = engine.acquire_snapshot(owner, causal()).await.unwrap();
    assert_eq!(snapshot.cut().projected_seq, purged.receipt.seq());
    assert!(snapshot.lookup(&retained.note).unwrap().is_some());
    assert!(snapshot.lookup(&erased.note).unwrap().is_none());
}

async fn implicit_root_source(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    let (scope, owner) = open_space(store).await;
    let project = folder(store, &owner, None, "project", true).await.unwrap();
    let implicit = create_view(
        store,
        &owner,
        &project,
        "implicit-root",
        "table",
        "{scope: space, recursive: false}",
        "filter: {exists: probe}\n",
    )
    .await;
    let explicit = create_view(
        store,
        &owner,
        &project,
        "explicit-root",
        "table",
        r#"{scope: folder, folder: "/", recursive: false}"#,
        "filter: {exists: probe}\n",
    )
    .await;
    let root_card = create_note(
        store,
        &owner,
        None,
        "root-card",
        "---\nprobe: root\n---\n".into(),
    )
    .await;
    create_note(
        store,
        &owner,
        Some(project.clone()),
        "project-card",
        "---\nprobe: project\n---\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;

    // Changing entry authorization must keep the actual source root-direct.
    let engine = runtime.engine();
    let broad = query(&engine, owner.clone(), implicit.0.clone())
        .await
        .unwrap();
    assert_eq!(broad.rows.items.len(), 1);
    assert_eq!(
        broad.rows.items[0]
            .card
            .document
            .provenance()
            .reference()
            .note_id,
        root_card.note
    );

    let keeper = owner
        .auth()
        .for_keeper(
            AgentRunId::from_bytes(random_bytes()),
            scope.space_id.clone(),
            Some(project.clone()),
            BTreeSet::new(),
        )
        .unwrap();
    for reader in [
        project_pat(&owner, &project),
        SpaceContext::new(keeper, scope, budget()).unwrap(),
    ] {
        let page = query(&engine, reader.clone(), implicit.0.clone())
            .await
            .expect("an implicit Space source enters through the project grant");
        assert!(
            page.rows.items.is_empty(),
            "the source still selects root children"
        );
        assert!(matches!(
            query(&engine, reader, explicit.0.clone()).await,
            Err(PortError::Domain(DomainError::ResourceNotFound)),
        ));
    }
}

async fn stale_board_aggregate(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
    recursive: bool,
) {
    let (scope, owner) = open_space(store).await;
    let project = folder(store, &owner, None, "project", true).await.unwrap();
    let (view, _) = create_view(
        store,
        &owner,
        &project,
        "event-board",
        "board",
        if recursive {
            "{scope: project}"
        } else {
            "{scope: project, recursive: false}"
        },
        "group_by: status\n",
    )
    .await;
    sync(store, runtime, &scope).await;

    let engine = runtime.engine();
    let bus = engine.event_bus();
    let subscriber = project_pat(&owner, &project);
    let after = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let mut events = bus
        .subscribe(
            subscriber.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after,
            },
        )
        .await
        .unwrap();

    let card = create_note(
        store,
        &owner,
        Some(project.clone()),
        "unranked-contributor",
        "---\nstatus: before-revocation\n---\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;
    // Capture event authority while the old cut is current.
    let old = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert!(old > after);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.next().await.unwrap().unwrap();
            if event.seq == old && matches!(event.kind, SpaceEventKind::Changed(_)) {
                break;
            }
        }
    })
    .await
    .expect("receive the change before queuing the board event");
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope: scope.clone(),
            seq: old,
            kind: SpaceEventKind::Board(BoardDelta {
                scope: scope.clone(),
                seq: old,
                view,
                groups: vec![GroupCount {
                    group: group("before-revocation"),
                    count: 1,
                }],
                ranks: Vec::new(),
            }),
        },
    )
    .await
    .unwrap();

    let mut pause = engine.pause_before_projection_for_test(&scope, 1).unwrap();
    let mut request = mutation(
        &owner,
        MoveNote {
            note: card.note.clone(),
            parent: None,
            slug: "outside-project".into(),
        },
    );
    request.preconditions.revision = Some(card.revision);
    let moved = store.move_note(owner.clone(), request).await.unwrap();
    assert_eq!(
        engine
            .filter_live_visible(
                &subscriber,
                std::slice::from_ref(&card.note),
                Default::default()
            )
            .await
            .unwrap(),
        vec![false]
    );
    {
        let held = tokio::time::timeout(Duration::from_secs(5), pause.reached())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(held.last_seq, moved.receipt.seq());
        let mut pending = Box::pin(async {
            loop {
                let event = events.next().await.unwrap().unwrap();
                if !matches!(event.kind, SpaceEventKind::GraphSettled { .. }) {
                    return event;
                }
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(30), &mut pending)
                .await
                .is_err(),
            "the board delivery waits for a current source"
        );
        // A canonical write can finish while this delivery is waiting.
        create_note(
            store,
            &owner,
            None,
            "outside-project-while-paused",
            "outside the board source\n".into(),
        )
        .await;
        drop(pending);
        drop(pause);
    }
    sync(store, runtime, &scope).await;
    let head = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert!(head >= moved.receipt.seq());
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope,
            seq: head,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Active),
        },
    )
    .await
    .unwrap();

    let resync = tokio::time::timeout(Duration::from_secs(5), async {
        let mut resync = false;
        loop {
            let event = events.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::Board(_) => panic!("a revoked contributor's group escaped"),
                SpaceEventKind::ResyncRequired if event.seq == old => resync = true,
                SpaceEventKind::Lifecycle(SpaceLifecycle::Active) => return resync,
                _ => {}
            }
        }
    })
    .await
    .expect("receive the marker without a stale BoardDelta");
    // A project grant covers the whole direct source, so a cancelled
    // receive must retain its refresh. A recursive source is scoped and
    // the subscriber no longer has access to the affected card.
    assert_eq!(resync, !recursive);
}

async fn hidden_stale_board_aggregate(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    let (scope, owner) = open_space(store).await;
    let project = folder(store, &owner, None, "visible-project", true)
        .await
        .unwrap();
    let hidden = folder(store, &owner, None, "hidden-project", true)
        .await
        .unwrap();
    let local_source = "{scope: project}";
    let hidden_source = "{scope: folder, folder: /hidden-project}";
    let body = "group_by: status\nfilter: {exists: status}\n";
    let (hidden_view, _) = create_view(
        store,
        &owner,
        &hidden,
        "hidden-board",
        "board",
        local_source,
        body,
    )
    .await;
    let (cross_project, _) = create_view(
        store,
        &owner,
        &project,
        "cross-project-board",
        "board",
        hidden_source,
        body,
    )
    .await;
    let (retargeted, carrier) = create_view(
        store,
        &owner,
        &project,
        "retargeted-board",
        "board",
        local_source,
        body,
    )
    .await;
    create_note(
        store,
        &owner,
        Some(project.clone()),
        "project-contributor",
        "---\nstatus: visible\n---\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;

    let engine = runtime.engine();
    let bus = engine.event_bus();
    let subscriber = project_pat(&owner, &project);
    assert_eq!(
        engine
            .filter_live_visible(
                &subscriber,
                &[hidden_view.note.clone(), cross_project.note.clone()],
                Default::default(),
            )
            .await
            .unwrap(),
        vec![false, true]
    );
    assert!(
        query(&engine, subscriber.clone(), retargeted.clone())
            .await
            .is_ok()
    );
    let after = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let mut events = bus
        .subscribe(
            subscriber.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after,
            },
        )
        .await
        .unwrap();

    create_note(
        store,
        &owner,
        Some(hidden.clone()),
        "hidden-contributor",
        "---\nstatus: hidden\n---\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;
    let retained = engine
        .acquire_snapshot(owner.clone(), causal())
        .await
        .unwrap();
    let old = retained.cut().projected_seq;
    assert!(old > after);
    for (view, value) in [
        (hidden_view, "hidden"),
        (cross_project, "hidden"),
        (retargeted.clone(), "visible"),
    ] {
        let groups = query(&engine, owner.clone(), view.clone())
            .await
            .unwrap()
            .groups;
        assert_eq!(
            groups,
            vec![GroupCount {
                group: group(value),
                count: 1,
            }]
        );
        bus.publish(
            event_publication(),
            SpaceEvent {
                scope: scope.clone(),
                seq: old,
                kind: SpaceEventKind::Board(BoardDelta {
                    scope: scope.clone(),
                    seq: old,
                    view,
                    groups,
                    ranks: Vec::new(),
                }),
            },
        )
        .await
        .unwrap();
    }

    // The last board's old source is visible, but its current source is not.
    let old_carrier = view_carrier(&retargeted.key, "board", local_source, body);
    let new_carrier = view_carrier(&retargeted.key, "board", hidden_source, body);
    let span = notarium_syntax::frontmatter::analyze(&old_carrier, DocClass::UserDoc)
        .unwrap()
        .carrier
        .body;
    let plan = notarium_syntax::patch::plan(
        &old_carrier,
        span,
        vec![(CarrierEditOrigin::Body, span, new_carrier)],
    )
    .unwrap();
    let mut edit = mutation(
        &owner,
        EditNote {
            note: carrier.note,
            plan,
        },
    );
    edit.preconditions.revision = Some(carrier.revision);
    store.edit_note(owner.clone(), edit).await.unwrap();
    sync(store, runtime, &scope).await;
    assert!(matches!(
        query(&engine, subscriber, retargeted).await,
        Err(PortError::Domain(DomainError::ResourceNotFound)),
    ));
    let current = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert!(current > old);
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope,
            seq: current,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Active),
        },
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::Board(_) => panic!("a hidden board's payload escaped"),
                SpaceEventKind::Changed(_) | SpaceEventKind::ResyncRequired if event.seq == old => {
                    panic!("a hidden board's sequence escaped");
                }
                SpaceEventKind::Lifecycle(SpaceLifecycle::Active) => break,
                _ => {}
            }
        }
    })
    .await
    .expect("receive the marker without exposing a hidden board's sequence");
    drop(retained);
}

async fn hidden_board_overflow(store: &CanonicalStore, runtime: &ProjectorRuntime) {
    let (scope, owner) = open_space(store).await;
    let visible = folder(store, &owner, None, "visible-project", true)
        .await
        .unwrap();
    let hidden = folder(store, &owner, None, "hidden-project", true)
        .await
        .unwrap();
    let columns = (0..201)
        .map(|i| format!("column-{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    let (view, carrier) = create_view(
        store,
        &owner,
        &hidden,
        "oversized-event-board",
        "board",
        "{scope: project}",
        &format!(
            "group_by: status\nfilter: {{exists: status}}\noptions: {{columns: [{columns}]}}\n"
        ),
    )
    .await;
    let card = create_note(
        store,
        &owner,
        Some(hidden.clone()),
        "hidden-card",
        "---\nstatus: column-0\n---\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;

    let engine = runtime.engine();
    let bus = engine.event_bus();
    let after = ChangeCursor {
        scope: scope.clone(),
        after: store.read_space(&scope.space_id).await.unwrap().last_seq,
    };
    let mut allowed = bus
        .subscribe(project_pat(&owner, &hidden), after.clone())
        .await
        .unwrap();
    let mut excluded = bus
        .subscribe(project_pat(&owner, &visible), after)
        .await
        .unwrap();
    let request = mutation(
        &owner,
        MoveBoardCard {
            view,
            note: card.note,
            group: group("column-1"),
            before: None,
            after: None,
            fields: BTreeMap::from([("status".into(), Some(YamlValue::String("column-1".into())))]),
            expected_note: card.revision,
            expected_view: carrier.revision,
            expected_rank: RankExpectation::Absent,
        },
    );
    let moved = store.move_board_card(owner, request).await.unwrap();
    let seq = moved.receipt.seq();
    sync(store, runtime, &scope).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = allowed.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::Board(_) => panic!("oversized board event escaped"),
                SpaceEventKind::ResyncRequired if event.seq == seq => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the hidden board's own project receives its refresh");

    // Enqueue the sentinel strictly after the worker's own board notification.
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope,
            seq,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Active),
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = excluded.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::Board(_) => panic!("a hidden board's payload escaped"),
                SpaceEventKind::Changed(_) | SpaceEventKind::ResyncRequired if event.seq == seq => {
                    panic!("an oversized hidden board's sequence escaped");
                }
                SpaceEventKind::Lifecycle(SpaceLifecycle::Active) => break,
                _ => {}
            }
        }
    })
    .await
    .expect("another project receives no board refresh");
}

async fn scoped_board_refresh(store: &CanonicalStore, runtime: &ProjectorRuntime, nested: bool) {
    let (scope, owner) = open_space(store).await;
    let project = folder(store, &owner, None, "visible-project", true)
        .await
        .unwrap();
    let outside = folder(
        store,
        &owner,
        nested.then(|| project.clone()),
        "hidden-project",
        true,
    )
    .await
    .unwrap();
    // When the source classes exactly match the grant, only a nested
    // project boundary prevents delivery of an unfiltered aggregate.
    let source = if nested {
        "{scope: project, classes: [user-doc]}"
    } else {
        "{scope: space, classes: [user-doc, profile]}"
    };
    let (view, carrier) = create_view(
        store,
        &owner,
        &project,
        "space-board",
        "board",
        source,
        "group_by: status\nfilter: {exists: status}\n",
    )
    .await;
    let visible = create_note(
        store,
        &owner,
        Some(project.clone()),
        "visible-card",
        "---\nstatus: todo\n---\n".into(),
    )
    .await;
    let hidden = create_note(
        store,
        &owner,
        Some(outside),
        "hidden-card",
        "---\nstatus: todo\n---\n".into(),
    )
    .await;
    let mut scoped_ids = BTreeSet::from([visible.note.clone()]);
    if nested {
        let loose = folder(store, &owner, Some(project.clone()), "loose", false)
            .await
            .unwrap();
        let local = create_note(
            store,
            &owner,
            Some(loose),
            "loose-card",
            "---\nstatus: todo\n---\n".into(),
        )
        .await;
        scoped_ids.insert(local.note);
    }
    sync(store, runtime, &scope).await;

    let engine = runtime.engine();
    let bus = engine.event_bus();
    let ids = |page: ViewResult| {
        page.rows
            .items
            .into_iter()
            .map(|row| row.card.document.provenance().reference().note_id.clone())
            .collect::<BTreeSet<_>>()
    };
    let mut all_ids = scoped_ids.clone();
    all_ids.insert(hidden.note.clone());
    assert_eq!(
        ids(query(&engine, owner.clone(), view.clone()).await.unwrap()),
        all_ids
    );
    let mut grants = owner.auth().spaces().clone();
    let grant = grants.get_mut(&scope.space_id).unwrap();
    grant.project_root = Some(project);
    grant.role = SpaceRole::Viewer;
    grant.read_classes = BTreeSet::from([DocClass::UserDoc]);
    let auth = owner.auth().for_pat(grants).unwrap();
    let subscriber = SpaceContext::new(auth, scope.clone(), budget()).unwrap();
    let page = query(&engine, subscriber.clone(), view.clone())
        .await
        .unwrap();
    assert_eq!(ids(page), scoped_ids);
    let after = ChangeCursor {
        scope: scope.clone(),
        after: store.read_space(&scope.space_id).await.unwrap().last_seq,
    };
    let mut scoped = bus.subscribe(subscriber, after.clone()).await.unwrap();
    let mut unrestricted = bus.subscribe(owner.clone(), after).await.unwrap();

    let move_card = async |card: &NoteRevision, status: &str| {
        let mut input = super::move_card(card, &carrier, view.key.clone());
        input.group = group(status);
        input
            .fields
            .insert("status".into(), Some(YamlValue::String(status.into())));
        store
            .move_board_card(owner.clone(), mutation(&owner, input))
            .await
            .unwrap()
            .receipt
            .seq()
    };
    let mut await_unrestricted = async |seq| {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = unrestricted.next().await.unwrap().unwrap();
                if event.seq == seq
                    && matches!(
                        event.kind,
                        SpaceEventKind::Board(_) | SpaceEventKind::ResyncRequired
                    )
                {
                    break;
                }
            }
        })
        .await
        .expect("the unrestricted subscriber observes the board notification");
    };

    let visible_seq = move_card(&visible, "doing").await;
    await_unrestricted(visible_seq).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = scoped.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::Board(_) => panic!("a scoped subscriber received the full board"),
                SpaceEventKind::ResyncRequired if event.seq == visible_seq => break,
                _ => {}
            }
        }
    })
    .await
    .expect("a visible changed card refreshes the scoped board");

    // The full aggregate still includes the visible rank from the first move.
    // It cannot authorize a signal for the second move's hidden target.
    let seq = move_card(&hidden, "done").await;
    await_unrestricted(seq).await;
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope,
            seq,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Active),
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = scoped.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::Board(_) => panic!("a scoped subscriber received the full board"),
                SpaceEventKind::Changed(_) | SpaceEventKind::ResyncRequired if event.seq == seq => {
                    panic!("a hidden changed card's sequence escaped");
                }
                SpaceEventKind::Lifecycle(SpaceLifecycle::Active) => break,
                _ => {}
            }
        }
    })
    .await
    .expect("another project's card does not refresh the scoped board");
}

async fn mixed_provider_ceiling_board_hides_unranked_cards(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    use notarium_core::{
        auth::{InAppProviderScope, ProviderSpaceGrant},
        ids::{ModelProfileId, ProviderResourceId},
    };

    let (scope, owner) = open_space(store).await;
    let visible_project = folder(store, &owner, None, "prov-visible", true)
        .await
        .unwrap();
    let hidden_project = folder(store, &owner, None, "prov-hidden", true)
        .await
        .unwrap();
    let (view, carrier) = create_view(
        store,
        &owner,
        &visible_project,
        "mixed-provider-board",
        "board",
        "{scope: space, classes: [user-doc, profile]}",
        "group_by: status\nfilter: {exists: status}\n",
    )
    .await;
    let visible_card = create_note(
        store,
        &owner,
        Some(visible_project.clone()),
        "visible-user-doc",
        "---\nstatus: todo\n---\n".into(),
    )
    .await;
    // Unranked Profile card in `hidden_project` under a distinct secret group:
    // never explicitly ranked, so `board_ranks_visible` alone would never inspect it.
    let hidden_profile_id = NoteId::from_bytes(random_bytes());
    store
        .create_note(
            owner.clone(),
            mutation(
                &owner,
                CreateNote {
                    note: hidden_profile_id,
                    parent: Some(hidden_project.clone()),
                    slug: "hidden-unranked-profile".into(),
                    class: DocClass::Profile,
                    carrier: "---\nstatus: secret-hidden-group\n---\n".into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &scope).await;

    // Class-narrowed provider grant: `UserDoc` space-wide only (omits `Profile`).
    // The hidden unranked `Profile` card in `hidden_project` is unauthorized.
    let agent_auth = owner
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes(random_bytes()),
            scope.space_id.clone(),
            ChatAudience::Personal,
            owner.auth().spaces().clone(),
        )
        .unwrap();
    let visible_project_id = visible_project.clone();
    let hidden_project_id = hidden_project.clone();
    let provider_scope = InAppProviderScope {
        provider: ProviderResourceId::from_bytes(random_bytes()),
        model: ModelProfileId::from_bytes(random_bytes()),
        primary_space: scope.space_id.clone(),
        primary_project: None,
        primary_classes: BTreeSet::from([DocClass::UserDoc]),
    };
    let narrow_auth = agent_auth
        .for_in_app_provider(
            provider_scope,
            BTreeMap::from([(
                scope.space_id.clone(),
                ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let narrow_grant = narrow_auth.spaces().get(&scope.space_id).unwrap();
    assert!(
        narrow_grant.project_root.is_none()
            && narrow_grant.read_classes.contains(&DocClass::UserDoc)
            && !narrow_grant.read_classes.contains(&DocClass::Profile),
        "precondition: class-narrowed provider grant must yield project_root=None and UserDoc only"
    );
    let mixed_subscriber = SpaceContext::new(narrow_auth, scope.clone(), budget()).unwrap();

    let engine = runtime.engine();
    let bus = engine.event_bus();
    let after = ChangeCursor {
        scope: scope.clone(),
        after: store.read_space(&scope.space_id).await.unwrap().last_seq,
    };
    let mut mixed_stream = bus
        .subscribe(mixed_subscriber.clone(), after.clone())
        .await
        .unwrap();
    let mut owner_stream = bus.subscribe(owner.clone(), after).await.unwrap();

    let mut input = super::move_card(&visible_card, &carrier, view.key.clone());
    input.group = group("doing");
    input
        .fields
        .insert("status".into(), Some(YamlValue::String("doing".into())));
    let seq = store
        .move_board_card(owner.clone(), mutation(&owner, input))
        .await
        .unwrap()
        .receipt
        .seq();

    // Positive control: full owner receives the complete BoardDelta including the secret group.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = owner_stream.next().await.unwrap().unwrap();
            if event.seq == seq
                && let SpaceEventKind::Board(delta) = event.kind
            {
                assert!(
                    delta
                        .groups
                        .iter()
                        .any(|g| g.group == group("secret-hidden-group")),
                    "full owner BoardDelta must contain the unranked hidden-project group"
                );
                break;
            }
        }
    })
    .await
    .expect("unrestricted owner must receive full BoardDelta");

    // Mixed-ceiling provider subscriber MUST downgrade to `ResyncRequired` and NEVER
    // receive `SpaceEventKind::Board(_)` disclosing `secret-hidden-group` or its count.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = mixed_stream.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::Board(delta) => {
                    panic!(
                        "mixed-ceiling provider subscriber must not receive full BoardDelta disclosing hidden unranked cards: {delta:?}"
                    );
                }
                SpaceEventKind::ResyncRequired if event.seq == seq => break,
                _ => {}
            }
        }
    })
    .await
    .expect("mixed-ceiling provider subscriber must receive ResyncRequired");

    // 2. `has_full_plain_graph_access` must reject `GraphTier::Superclusters` and
    //    `GraphTier::Lens { cluster: Some(..) }` under a class-narrowed `InAppProviderScope`
    //    that omits `Profile`.
    let graph_classes = BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory, DocClass::Skill]);
    let graph_provider_scope = InAppProviderScope {
        provider: ProviderResourceId::from_bytes(random_bytes()),
        model: ModelProfileId::from_bytes(random_bytes()),
        primary_space: scope.space_id.clone(),
        primary_project: None,
        primary_classes: graph_classes.clone(),
    };
    let mixed_graph_auth = owner
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes(random_bytes()),
            scope.space_id.clone(),
            ChatAudience::Personal,
            owner.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            graph_provider_scope,
            BTreeMap::from([(
                scope.space_id.clone(),
                ProviderSpaceGrant {
                    read_classes: graph_classes,
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let mixed_graph_ctx = SpaceContext::new(mixed_graph_auth, scope.clone(), budget()).unwrap();
    let sc_err = engine
        .query_graph(
            mixed_graph_ctx.clone(),
            notarium_core::ports::GraphQuery {
                tier: notarium_core::ports::GraphTier::Superclusters,
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(Vec::new()),
                },
                causal: None,
            },
        )
        .await;
    assert!(
        matches!(sc_err, Err(PortError::Domain(DomainError::AccessDenied))),
        "class-narrowed provider must be denied GraphTier::Superclusters, got {sc_err:?}"
    );
    let lens_err = engine
        .query_graph(
            mixed_graph_ctx,
            notarium_core::ports::GraphQuery {
                tier: notarium_core::ports::GraphTier::Lens {
                    cluster: Some(notarium_core::ids::ClusterId::from_bytes([2; 16])),
                    project: None,
                    tags: Vec::new(),
                },
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(Vec::new()),
                },
                causal: None,
            },
        )
        .await;
    assert!(
        matches!(lens_err, Err(PortError::Domain(DomainError::AccessDenied))),
        "class-narrowed provider must be denied GraphTier::Lens cluster query, got {lens_err:?}"
    );

    // 3b. Project-confined `InAppProviderScope` passes space entry for `Neighborhood`,
    //     `note_links`, `acquire_snapshot`, and `subscribe` on its consented project,
    //     while denying `Superclusters`.
    let proj_scope = InAppProviderScope {
        provider: ProviderResourceId::from_bytes(random_bytes()),
        model: ModelProfileId::from_bytes(random_bytes()),
        primary_space: scope.space_id.clone(),
        primary_project: Some(notarium_core::model::FolderRef {
            space_id: scope.space_id.clone(),
            folder_id: visible_project_id.clone(),
        }),
        primary_classes: BTreeSet::from([DocClass::UserDoc]),
    };
    let proj_auth = owner
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes(random_bytes()),
            scope.space_id.clone(),
            ChatAudience::Personal,
            owner.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            proj_scope,
            BTreeMap::from([(
                scope.space_id.clone(),
                ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: Some(visible_project_id.clone()),
                },
            )]),
        )
        .unwrap();
    assert_eq!(
        proj_auth
            .spaces()
            .get(&scope.space_id)
            .unwrap()
            .project_root
            .as_ref(),
        Some(&visible_project_id),
    );
    let proj_ctx = SpaceContext::new(proj_auth, scope.clone(), budget()).unwrap();
    let neighborhood = engine
        .query_graph(
            proj_ctx.clone(),
            notarium_core::ports::GraphQuery {
                tier: notarium_core::ports::GraphTier::Neighborhood {
                    note: visible_card.note.clone(),
                    hops: 1,
                },
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(Vec::new()),
                },
                causal: None,
            },
        )
        .await
        .expect("project-confined provider must pass entry for Neighborhood graph");
    assert!(
        neighborhood
            .nodes
            .iter()
            .any(|node| node.id
                == notarium_core::ports::GraphNodeId::Note(visible_card.note.clone())),
        "Neighborhood graph must contain consented visible_card"
    );
    let _links = engine
        .note_links(
            proj_ctx.clone(),
            &visible_card.note,
            notarium_core::ports::NoteLinkDirection::Outgoing,
            None,
            notarium_core::ports::PageLimit::new(10).unwrap(),
        )
        .await
        .expect("project-confined provider must pass entry for note_links");
    let _snap = engine
        .acquire_snapshot(proj_ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .expect("project-confined provider must pass entry for acquire_snapshot");
    let _proj_stream = bus
        .subscribe(
            proj_ctx.clone(),
            ChangeCursor {
                scope: scope.clone(),
                after: store.read_space(&scope.space_id).await.unwrap().last_seq,
            },
        )
        .await
        .expect("project-confined provider must pass entry for EventBusPort::subscribe");
    let proj_sc_err = engine
        .query_graph(
            proj_ctx,
            notarium_core::ports::GraphQuery {
                tier: notarium_core::ports::GraphTier::Superclusters,
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(Vec::new()),
                },
                causal: None,
            },
        )
        .await;
    assert!(
        matches!(
            proj_sc_err,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "project-confined provider must remain denied GraphTier::Superclusters, got {proj_sc_err:?}"
    );

    // 4. `space_delivery` must mask `seq` to `delivered` on `Lifecycle` events for
    //    project-scoped subscribers and must not deliver `Job` events to `SearchIndexing`.
    let delivered_before_hidden = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let project_scoped = SpaceContext::new(
        owner
            .auth()
            .restrict_to_project(&notarium_core::model::FolderRef {
                space_id: scope.space_id.clone(),
                folder_id: visible_project_id,
            })
            .unwrap(),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let mut scoped_stream = bus
        .subscribe(
            project_scoped,
            ChangeCursor {
                scope: scope.clone(),
                after: delivered_before_hidden,
            },
        )
        .await
        .unwrap();
    let indexing_auth = notarium_core::auth::EngineAuthContext::for_search_indexing(
        notarium_core::ids::PrincipalId::from_bytes(random_bytes()),
        notarium_core::ids::GrantId::from_bytes(random_bytes()),
        scope.space_id.clone(),
        ProviderResourceId::from_bytes(random_bytes()),
    );
    let indexing_ctx = SpaceContext::new(indexing_auth, scope.clone(), budget()).unwrap();
    let mut indexing_stream = bus
        .subscribe(
            indexing_ctx,
            ChangeCursor {
                scope: scope.clone(),
                after: delivered_before_hidden,
            },
        )
        .await
        .unwrap();
    // Advance global seq in hidden_project so head > delivered_before_hidden.
    let _hidden_note = create_note(
        store,
        &owner,
        Some(hidden_project_id),
        "hidden-write-advances-seq",
        "# Hidden\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;
    let head_after_hidden = store.read_space(&scope.space_id).await.unwrap().last_seq;
    assert!(head_after_hidden > delivered_before_hidden);
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope: scope.clone(),
            seq: head_after_hidden,
            kind: SpaceEventKind::Job(notarium_core::ports::ContentJob {
                id: notarium_core::ids::JobId::from_bytes(random_bytes()),
                kind: notarium_core::ports::ContentJobKind::Reindex,
                state: notarium_core::ports::JobState::Running,
                completed_units: 0,
                total_units: None,
                lease: notarium_core::ids::LeaseEpoch::new(1).unwrap(),
                import_diagnostic: None,
                artifacts: Vec::new(),
            }),
        },
    )
    .await
    .unwrap();
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope: scope.clone(),
            seq: head_after_hidden,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Closing),
        },
    )
    .await
    .unwrap();
    // Project-scoped subscriber receives Lifecycle(Closing) with seq masked to delivered_before_hidden.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = scoped_stream.next().await.unwrap().unwrap();
            if matches!(ev.kind, SpaceEventKind::Lifecycle(SpaceLifecycle::Closing)) {
                assert_eq!(
                    ev.seq, delivered_before_hidden,
                    "project-scoped subscriber must observe masked seq on Lifecycle(Closing)"
                );
                break;
            }
        }
    })
    .await
    .expect("project-scoped subscriber must receive masked Lifecycle(Closing)");
    // SearchIndexing subscriber receives Lifecycle(Closing) without ever receiving SpaceEventKind::Job(_).
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = indexing_stream.next().await.unwrap().unwrap();
            match ev.kind {
                SpaceEventKind::Job(job) => {
                    panic!(
                        "SearchIndexing subscriber must not receive SpaceEventKind::Job: {job:?}"
                    );
                }
                SpaceEventKind::Lifecycle(SpaceLifecycle::Closing) => break,
                _ => {}
            }
        }
    })
    .await
    .expect("SearchIndexing subscriber must receive Lifecycle(Closing) without Job event");

    // 5. Space-level `.abilities` Skill fallback must close as soon as the only
    //    Skill-consenting project is trashed (even while another UserDoc project
    //    stays active), and `query_graph` / `can_view_lifecycle_entry` must fail closed.
    let ab_owner_id = notarium_core::ids::PrincipalId::from_bytes(random_bytes());
    let ab_record = store
        .create_space(notarium_canonical::CreateSpaceSpec {
            space_id: notarium_core::ids::SpaceId::from_bytes(random_bytes()),
            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes(random_bytes()),
            root_folder_id: FolderId::from_bytes(random_bytes()),
            slug: format!("board-ab-{}", hex::encode(random_bytes())),
            kind: notarium_core::auth::SpaceKind::Shared,
            owner: ab_owner_id.clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            initial_last_seq: notarium_core::ids::SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let ab_scope = ab_record.scope.clone();
    let ab_owner = SpaceContext::new(
        notarium_core::auth::EngineAuthContext::for_human(
            notarium_core::auth::VerifiedHuman::attest(
                ab_owner_id,
                notarium_core::ids::GrantId::from_bytes(random_bytes()),
                BTreeMap::from([(
                    ab_scope.space_id.clone(),
                    notarium_core::auth::SpaceGrant {
                        role: notarium_core::auth::SpaceRole::Owner,
                        read_classes: DocClass::all(),
                        write_classes: DocClass::all(),
                        project_root: None,
                    },
                )]),
                false,
            )
            .with_human_management(true),
        ),
        ab_scope.clone(),
        budget(),
    )
    .unwrap();
    let skill_proj = FolderId::from_bytes(random_bytes());
    let ab_epoch = store
        .read_space(&ab_scope.space_id)
        .await
        .unwrap()
        .active_epoch;
    let (_, skill_proj_rev, _) = store
        .create_folder(CreateFolderSpec {
            scope: ab_scope.clone(),
            active_epoch: ab_epoch,
            folder_id: skill_proj.clone(),
            parent: None,
            slug: "skill-proj".into(),
            display_name: "Skill Project".into(),
            is_project: true,
            project_slug: Some("skill-proj".into()),
            actor: ab_owner.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let doc_proj = folder(store, &ab_owner, None, "doc-proj", true)
        .await
        .unwrap();
    let abilities_dir = folder(store, &ab_owner, None, ".abilities", false)
        .await
        .unwrap();
    let space_skill_id = NoteId::from_bytes(random_bytes());
    let ab_skill_writer = SpaceContext::new(
        notarium_core::auth::EngineAuthContext::for_human(
            notarium_core::auth::VerifiedHuman::attest(
                ab_owner.auth().principal().clone(),
                notarium_core::ids::GrantId::from_bytes(random_bytes()),
                ab_owner.auth().spaces().clone(),
                true,
            )
            .with_human_management(true),
        ),
        ab_scope.clone(),
        budget(),
    )
    .unwrap();
    store
        .create_note(
            ab_skill_writer.clone(),
            mutation(
                &ab_skill_writer,
                CreateNote {
                    note: space_skill_id.clone(),
                    parent: Some(abilities_dir),
                    slug: "space-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: space-skill\n---\nSpace skill body.\n".into(),
                    folder_page: false,
                },
            ),
        )
        .await
        .unwrap();
    let active_doc = create_note(
        store,
        &ab_owner,
        Some(doc_proj.clone()),
        "active-doc",
        "# Active\n".into(),
    )
    .await;
    sync(store, runtime, &ab_scope).await;

    let candidates = [space_skill_id.clone(), active_doc.note.clone()];
    for (folder, exclude_space_service, expected) in [
        (None, false, [true, true]),
        (None, true, [false, true]),
        (Some(&doc_proj), false, [false, true]),
    ] {
        let placement = notarium_core::ports::NotePlacementFilter {
            folder,
            exclude_space_service,
        };
        assert_eq!(
            engine
                .filter_live_visible(&ab_owner, &candidates, placement)
                .await
                .unwrap(),
            expected
        );
    }
    let docs = folder(store, &ab_owner, Some(doc_proj.clone()), "inner-docs", true)
        .await
        .unwrap();
    let nested = create_note(
        store,
        &ab_owner,
        Some(docs.clone()),
        "inside-docs",
        "# Inside\n".into(),
    )
    .await;
    sync(store, runtime, &ab_scope).await;
    let exact = ab_owner
        .clone()
        .restrict_to_project(&notarium_core::model::FolderRef {
            space_id: ab_scope.space_id.clone(),
            folder_id: docs.clone(),
        })
        .unwrap();
    for (filter, expected) in [(&doc_proj, false), (&docs, true)] {
        assert_eq!(
            engine
                .filter_live_visible(
                    &exact,
                    std::slice::from_ref(&nested.note),
                    notarium_core::ports::NotePlacementFilter {
                        folder: Some(filter),
                        exclude_space_service: false
                    }
                )
                .await
                .unwrap(),
            [expected]
        );
    }
    let ab_provider_scope = InAppProviderScope {
        provider: ProviderResourceId::from_bytes(random_bytes()),
        model: ModelProfileId::from_bytes(random_bytes()),
        primary_space: ab_scope.space_id.clone(),
        primary_project: Some(notarium_core::model::FolderRef {
            space_id: ab_scope.space_id.clone(),
            folder_id: skill_proj.clone(),
        }),
        primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    };
    let ab_agent_auth = ab_owner
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes(random_bytes()),
            ab_scope.space_id.clone(),
            ChatAudience::Personal,
            ab_owner.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            ab_provider_scope,
            BTreeMap::from([(
                ab_scope.space_id.clone(),
                ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    project_root: Some(skill_proj.clone()),
                },
            )]),
        )
        .unwrap();
    let ab_ctx = SpaceContext::new(ab_agent_auth.clone(), ab_scope.clone(), budget()).unwrap();
    // Strict project confinement: even while skill_proj is active, space-level
    // `.abilities/space-skill.md` MUST be hidden from projections AND canonical.
    assert_eq!(
        engine
            .filter_live_visible(
                &ab_ctx,
                std::slice::from_ref(&space_skill_id),
                Default::default()
            )
            .await
            .unwrap(),
        vec![false],
        "space-level .abilities Skill must stay hidden from project-confined provider"
    );
    assert!(
        !store
            .is_live_visible(&ab_ctx, &space_skill_id)
            .await
            .unwrap(),
        "canonical is_live_visible must hide space-level Skill from project-confined provider"
    );
    let snap_before = engine
        .acquire_snapshot(ab_ctx.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(
        snap_before.lookup(&space_skill_id).unwrap().is_none(),
        "snapshot must exclude space-level Skill for project-confined provider"
    );
    let hydrated_canonical = store
        .hydrate_cards(
            ab_ctx.clone(),
            snap_before.cut().clone(),
            vec![space_skill_id.clone()],
        )
        .await
        .unwrap();
    assert_eq!(hydrated_canonical.len(), 1);
    assert!(
        hydrated_canonical[0].is_none(),
        "canonical hydrate_cards must exclude space-level Skill for project-confined provider"
    );
    let get_err = store
        .get_note(
            ab_ctx.clone(),
            notarium_core::ports::GetNote {
                note: space_skill_id.clone(),
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await;
    assert!(
        matches!(
            get_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "canonical get_note must hide space-level Skill from project-confined provider, got {get_err:?}"
    );
    let live_ab_list_before =
        notarium_core::ports::ControlCatalogPort::list_space_abilities(store, ab_ctx.clone(), None)
            .await
            .unwrap();
    assert!(
        live_ab_list_before.is_empty(),
        "list_space_abilities must hide space-skill from project-confined provider"
    );

    // Subscribe to lifecycle events with a context narrowed to `{Skill}` on `skill_proj`,
    // then trash `skill_proj` and verify fail-closed event and graph behavior.
    // Space-level content jobs (`Export`/`Import`/`Backup`/`Restore`) are human-only
    // (`DirectHuman`), and `Export { encrypted: true }` additionally requires
    // `DocClass::EncryptedNote` read authority:
    // 1. `DirectHuman` with `EncryptedNote` receives both encrypted and plain Export jobs,
    // 2. `DirectHuman` without `EncryptedNote` skips `Export { encrypted: true }` and receives plain Export,
    // 3. `InAppProvider` and `AgentRun` subscribers skip ALL Space-level content jobs
    //    and receive the positive-control `Lifecycle(Active)` sentinel at `job_seq` directly.
    let provider_wide_scope = InAppProviderScope {
        provider: ProviderResourceId::from_bytes(random_bytes()),
        model: ModelProfileId::from_bytes(random_bytes()),
        primary_space: ab_scope.space_id.clone(),
        primary_project: None,
        primary_classes: BTreeSet::from([DocClass::UserDoc]),
    };
    let wide_provider_auth = ab_owner
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes(random_bytes()),
            ab_scope.space_id.clone(),
            ChatAudience::Personal,
            ab_owner.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            provider_wide_scope,
            BTreeMap::from([(
                ab_scope.space_id.clone(),
                ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let wide_provider_ctx =
        SpaceContext::new(wide_provider_auth, ab_scope.clone(), budget()).unwrap();
    let mut non_provider_spaces = ab_owner.auth().spaces().clone();
    non_provider_spaces
        .get_mut(&ab_scope.space_id)
        .unwrap()
        .read_classes = BTreeSet::from([DocClass::UserDoc]);
    let non_provider_no_enc_auth = ab_owner
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes(random_bytes()),
            ab_scope.space_id.clone(),
            ChatAudience::Personal,
            non_provider_spaces,
        )
        .unwrap();
    let non_provider_no_enc_ctx =
        SpaceContext::new(non_provider_no_enc_auth, ab_scope.clone(), budget()).unwrap();
    let human_no_enc_ctx = SpaceContext::new(
        ab_owner
            .auth()
            .restrict_read_classes(&ab_scope.space_id, &BTreeSet::from([DocClass::UserDoc]))
            .unwrap(),
        ab_scope.clone(),
        budget(),
    )
    .unwrap();
    let skill_note = NoteId::from_bytes(random_bytes());
    let skill_writer = SpaceContext::new(
        notarium_core::auth::EngineAuthContext::for_human(
            notarium_core::auth::VerifiedHuman::attest(
                ab_owner.auth().principal().clone(),
                ab_owner.auth().grant().clone(),
                ab_owner.auth().spaces().clone(),
                true,
            )
            .with_human_management(true),
        ),
        ab_scope.clone(),
        budget(),
    )
    .unwrap();
    store
        .create_note(
            skill_writer,
            mutation(
                &ab_owner,
                CreateNote {
                    folder_page: false,
                    note: skill_note.clone(),
                    parent: None,
                    slug: "job-mask-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: job-mask-skill\ndescription: Mask probe\n---\nBody\n"
                        .into(),
                },
            ),
        )
        .await
        .unwrap();
    struct TestArchiveLease;
    impl notarium_core::ports::RevocationLease for TestArchiveLease {
        fn check(&self) -> Result<(), PortError> {
            Ok(())
        }
    }
    impl notarium_core::ports::ArchiveRevocationLease for TestArchiveLease {
        fn revalidate_archive(&self) -> notarium_core::ports::PortFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }
    }
    let archive_owner = SpaceContext::new(
        notarium_core::auth::EngineAuthContext::for_human(
            notarium_core::auth::VerifiedHuman::attest(
                ab_owner.auth().principal().clone(),
                ab_owner.auth().grant().clone(),
                ab_owner.auth().spaces().clone(),
                false,
            )
            .with_human_management(true)
            .with_credential(notarium_core::auth::AuthenticatedCredential::TrustedNone),
        ),
        ab_scope.clone(),
        budget(),
    )
    .unwrap();
    let skill_export_job = store
        .create_archive_job(
            archive_owner.clone(),
            mutation(
                &archive_owner,
                notarium_core::ports::ContentJobKind::Export {
                    notes: vec![skill_note],
                    encrypted: false,
                },
            ),
            Box::new(TestArchiveLease),
        )
        .await
        .unwrap()
        .value;
    let encrypted_job = store
        .create_archive_job(
            archive_owner.clone(),
            mutation(
                &archive_owner,
                notarium_core::ports::ContentJobKind::Export {
                    notes: Vec::new(),
                    encrypted: true,
                },
            ),
            Box::new(TestArchiveLease),
        )
        .await
        .unwrap()
        .value;
    let plain_job = store
        .create_archive_job(
            archive_owner.clone(),
            mutation(
                &archive_owner,
                notarium_core::ports::ContentJobKind::Export {
                    notes: Vec::new(),
                    encrypted: false,
                },
            ),
            Box::new(TestArchiveLease),
        )
        .await
        .unwrap()
        .value;
    let skill_export_job_id = skill_export_job.id.clone();
    let encrypted_job_id = encrypted_job.id.clone();
    let plain_job_id = plain_job.id.clone();
    let job_seq = store.read_space(&ab_scope.space_id).await.unwrap().last_seq;
    let human_no_skill_ctx = SpaceContext::new(
        ab_owner
            .auth()
            .restrict_read_classes(
                &ab_scope.space_id,
                &BTreeSet::from([DocClass::UserDoc, DocClass::EncryptedNote]),
            )
            .unwrap(),
        ab_scope.clone(),
        budget(),
    )
    .unwrap();
    let mut human_no_skill_job_stream = bus
        .subscribe(
            human_no_skill_ctx,
            ChangeCursor {
                scope: ab_scope.clone(),
                after: job_seq,
            },
        )
        .await
        .unwrap();
    let mut human_owner_job_stream = bus
        .subscribe(
            ab_owner.clone(),
            ChangeCursor {
                scope: ab_scope.clone(),
                after: job_seq,
            },
        )
        .await
        .unwrap();
    let mut human_no_enc_job_stream = bus
        .subscribe(
            human_no_enc_ctx,
            ChangeCursor {
                scope: ab_scope.clone(),
                after: job_seq,
            },
        )
        .await
        .unwrap();
    let mut wide_job_stream = bus
        .subscribe(
            wide_provider_ctx,
            ChangeCursor {
                scope: ab_scope.clone(),
                after: job_seq,
            },
        )
        .await
        .unwrap();
    let mut non_provider_job_stream = bus
        .subscribe(
            non_provider_no_enc_ctx,
            ChangeCursor {
                scope: ab_scope.clone(),
                after: job_seq,
            },
        )
        .await
        .unwrap();
    // Publish a purge-erased-shaped `Export { notes: [], encrypted: true }` carrying
    // `skill_export_job_id` whose canonical row has `required_classes_mask` containing
    // `DocClass::Skill`: a subscriber with `UserDoc | EncryptedNote` (no `Skill`)
    // must NOT receive it because `space_delivery` checks canonical `get_job`.
    let mut erased_skill_export = skill_export_job;
    erased_skill_export.kind = notarium_core::ports::ContentJobKind::Export {
        notes: Vec::new(),
        encrypted: true,
    };
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope: ab_scope.clone(),
            seq: job_seq,
            kind: SpaceEventKind::Job(erased_skill_export),
        },
    )
    .await
    .unwrap();
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope: ab_scope.clone(),
            seq: job_seq,
            kind: SpaceEventKind::Job(encrypted_job),
        },
    )
    .await
    .unwrap();
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope: ab_scope.clone(),
            seq: job_seq,
            kind: SpaceEventKind::Job(plain_job),
        },
    )
    .await
    .unwrap();
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope: ab_scope.clone(),
            seq: job_seq,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Active),
        },
    )
    .await
    .unwrap();

    // DirectHuman owner with full class access receives skill-masked, encrypted, and plain jobs.
    let zero_owner = tokio::time::timeout(Duration::from_secs(2), human_owner_job_stream.next())
        .await
        .expect("DirectHuman owner must receive erased skill-export job promptly")
        .expect("stream must not error")
        .expect("stream must stay open");
    assert!(
        matches!(zero_owner.kind, SpaceEventKind::Job(ref job) if job.id == skill_export_job_id),
        "DirectHuman owner must receive skill-export job first, got {zero_owner:?}"
    );
    // DirectHuman with `UserDoc | EncryptedNote` (no `Skill`) MUST skip the
    // purge-erased `skill_export_job_id` and receive `encrypted_job_id` first!
    let first_no_skill =
        tokio::time::timeout(Duration::from_secs(2), human_no_skill_job_stream.next())
            .await
            .expect("DirectHuman without Skill must receive encrypted export job promptly")
            .expect("stream must not error")
            .expect("stream must stay open");
    assert!(
        matches!(first_no_skill.kind, SpaceEventKind::Job(ref job) if job.id == encrypted_job_id),
        "DirectHuman lacking Skill must skip purge-erased Skill export job via canonical required_classes_mask, got {first_no_skill:?}"
    );
    drop(human_no_skill_job_stream);
    let first_owner = tokio::time::timeout(Duration::from_secs(2), human_owner_job_stream.next())
        .await
        .expect("DirectHuman owner must receive encrypted export job promptly")
        .expect("stream must not error")
        .expect("stream must stay open");
    assert!(
        matches!(
            first_owner.kind,
            SpaceEventKind::Job(ref job)
                if job.id == encrypted_job_id
                    && matches!(
                        job.kind,
                        notarium_core::ports::ContentJobKind::Export { encrypted: true, .. }
                    )
        ),
        "DirectHuman owner must receive encrypted export job first, got {first_owner:?}"
    );
    let second_owner = tokio::time::timeout(Duration::from_secs(2), human_owner_job_stream.next())
        .await
        .expect("DirectHuman owner must receive plain export job promptly")
        .expect("stream must not error")
        .expect("stream must stay open");
    assert!(
        matches!(
            second_owner.kind,
            SpaceEventKind::Job(ref job)
                if job.id == plain_job_id
                    && matches!(
                        job.kind,
                        notarium_core::ports::ContentJobKind::Export { encrypted: false, .. }
                    )
        ),
        "DirectHuman owner must receive plain export job second, got {second_owner:?}"
    );

    // DirectHuman without EncryptedNote skips encrypted Export and receives plain Export directly.
    let first_human_no_enc =
        tokio::time::timeout(Duration::from_secs(2), human_no_enc_job_stream.next())
            .await
            .expect("DirectHuman without EncryptedNote must receive plain export job promptly")
            .expect("stream must not error")
            .expect("stream must stay open");
    assert!(
        matches!(
            first_human_no_enc.kind,
            SpaceEventKind::Job(ref job)
                if job.id == plain_job_id
                    && matches!(
                        job.kind,
                        notarium_core::ports::ContentJobKind::Export { encrypted: false, .. }
                    )
        ),
        "DirectHuman without EncryptedNote must skip Export {{ encrypted: true }} and receive plain job directly, got {first_human_no_enc:?}"
    );

    // Non-human subscribers (InAppProvider and AgentRun) skip ALL Space-level content jobs.
    for (label, stream) in [
        ("InAppProvider", &mut wide_job_stream),
        (
            "AgentRun without EncryptedNote",
            &mut non_provider_job_stream,
        ),
    ] {
        let delivered = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("positive-control Lifecycle(Active) sentinel must arrive promptly")
            .expect("stream must not error")
            .expect("stream must stay open");
        assert!(
            matches!(
                delivered.kind,
                SpaceEventKind::Lifecycle(SpaceLifecycle::Active)
            ),
            "{label} subscriber must skip all human-only Space-level content jobs and receive Lifecycle(Active) directly, got {delivered:?}"
        );
    }
    drop(human_owner_job_stream);
    drop(human_no_enc_job_stream);
    drop(wide_job_stream);
    drop(non_provider_job_stream);

    // Subscribe `skill_only_stream` AFTER the `Job(Export)` check so no unrelated `Job`
    // events ever enter its queue before the `Lifecycle(Archived)` verification below.
    let skill_only_ctx = SpaceContext::new(
        ab_agent_auth
            .restrict_read_classes(&ab_scope.space_id, &BTreeSet::from([DocClass::Skill]))
            .unwrap(),
        ab_scope.clone(),
        budget(),
    )
    .unwrap();
    let mut skill_only_stream = bus
        .subscribe(
            skill_only_ctx.clone(),
            ChangeCursor {
                scope: ab_scope.clone(),
                after: store.read_space(&ab_scope.space_id).await.unwrap().last_seq,
            },
        )
        .await
        .unwrap();

    // Trash `skill_proj` while `doc_proj` stays active.
    let space_meta = store.read_space(&ab_scope.space_id).await.unwrap();
    let (_trashed_proj_rev, _) = store
        .set_folder_lifecycle(
            &ab_scope,
            space_meta.active_epoch,
            &skill_proj,
            &skill_proj_rev,
            notarium_core::model::Lifecycle::Trashed,
            ab_owner.auth().principal(),
            None,
        )
        .await
        .unwrap();
    sync(store, runtime, &ab_scope).await;

    // Drain the `Changed` event emitted by trashing `skill_proj` and confirm the stream
    // is completely quiescent so the subsequent `Lifecycle(Archived)` event is the ONLY
    // event evaluated by `can_view_lifecycle_entry`.
    let drained_changed =
        tokio::time::timeout(Duration::from_millis(500), skill_only_stream.next()).await;
    assert!(
        matches!(
            drained_changed,
            Ok(Err(PortError::Domain(DomainError::ResourceNotFound)))
        ),
        "trashed-project Changed event must fail closed with ResourceNotFound, got {drained_changed:?}"
    );
    while let Ok(Ok(Some(_)) | Err(_)) =
        tokio::time::timeout(Duration::from_millis(80), skill_only_stream.next()).await
    {}

    // `query_graph` with future `CausalBasis::Exact` on `skill_only_ctx` (whose only
    // overlapping project is now trashed) must fail fast with ResourceNotFound instead
    // of blocking in `wait_for_cut` until deadline.
    let future_seq = notarium_core::ids::SpaceSeq::new(
        store
            .read_space(&ab_scope.space_id)
            .await
            .unwrap()
            .last_seq
            .get()
            + 500,
    )
    .unwrap();
    let future_receipt =
        notarium_core::receipt::MutationReceiptToken::new(ab_scope.clone(), future_seq).unwrap();
    let mut short_budget = budget();
    short_budget.remaining = Duration::from_millis(80);
    let fast_ctx = SpaceContext::new(
        skill_only_ctx.auth().clone(),
        ab_scope.clone(),
        short_budget,
    )
    .unwrap();
    let graph_err = engine
        .query_graph(
            fast_ctx,
            notarium_core::ports::GraphQuery {
                tier: notarium_core::ports::GraphTier::Neighborhood {
                    note: space_skill_id,
                    hops: 1,
                },
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(Vec::new()),
                },
                causal: Some(CausalBasis::Exact(
                    notarium_core::receipt::ReceiptSet::new([future_receipt]).unwrap(),
                )),
            },
        )
        .await;
    assert!(
        matches!(
            graph_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "query_graph must fail closed before wait_for_cut on trashed-project caller, got {graph_err:?}"
    );

    // Transition `ab_scope` to `SpaceLifecycle::Archived` BEFORE publishing `Archived`,
    // subscribe a fresh positive-control owner stream right before publish, and confirm
    // `fresh_owner_stream` receives the exact `Lifecycle(Archived)` event while the
    // already-drained `skill_only_stream` is rejected via `can_view_lifecycle_entry`
    // with `ResourceNotFound`.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), skill_only_stream.next())
            .await
            .is_err(),
        "skill_only_stream queue must be empty immediately before publishing Lifecycle(Archived)"
    );
    let pre_archive_seq = store.read_space(&ab_scope.space_id).await.unwrap().last_seq;
    let mut fresh_owner_stream = bus
        .subscribe(
            ab_owner.clone(),
            notarium_core::receipt::ChangeCursor {
                scope: ab_scope.clone(),
                after: pre_archive_seq,
            },
        )
        .await
        .unwrap();
    notarium_core::ports::ControlCatalogPort::change_lifecycle(
        store,
        budget(),
        notarium_core::receipt::AccountCommandIdentity {
            owner: ab_owner.auth().principal().clone(),
            actor: ab_owner.auth().principal().clone(),
            key: notarium_core::ids::CommandKey::from_bytes(random_bytes()),
            hash: notarium_core::ids::ContentDigest::from_bytes(
                *blake3::hash(&random_bytes()).as_bytes(),
            ),
            expected: notarium_core::ids::ControlRevision::ZERO,
        },
        ab_scope.clone(),
        SpaceLifecycle::Archived,
    )
    .await
    .unwrap();
    let archived_seq = store.read_space(&ab_scope.space_id).await.unwrap().last_seq;
    bus.publish(
        event_publication(),
        SpaceEvent {
            scope: ab_scope,
            seq: archived_seq,
            kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Archived),
        },
    )
    .await
    .unwrap();
    let owner_event = tokio::time::timeout(Duration::from_secs(2), fresh_owner_stream.next())
        .await
        .expect("authorized owner must receive Lifecycle(Archived)")
        .expect("owner stream must not error")
        .expect("owner stream must stay open");
    assert!(
        matches!(
            owner_event.kind,
            SpaceEventKind::Lifecycle(SpaceLifecycle::Archived)
        ),
        "positive control: owner stream must observe Lifecycle(Archived) directly, got {owner_event:?}"
    );
    let lifecycle_res =
        tokio::time::timeout(Duration::from_millis(500), skill_only_stream.next()).await;
    assert!(
        matches!(
            lifecycle_res,
            Ok(Err(PortError::Domain(DomainError::ResourceNotFound)))
        ),
        "can_view_lifecycle_entry must explicitly reject Archived with ResourceNotFound, got {lifecycle_res:?}"
    );
}

pub(super) struct OverflowFixture {
    owner: SpaceContext,
    project: FolderId,
    excluded: FolderId,
    run: AgentRunId,
    expected: Vec<NoteRevision>,
}

pub(super) async fn prepare_overflow(store: &CanonicalStore) -> OverflowFixture {
    let (_, owner) = open_space(store).await;
    let project = folder(store, &owner, None, "visible", true).await.unwrap();
    let outside = folder(store, &owner, None, "outside", true).await.unwrap();
    let excluded = folder(store, &owner, None, "excluded", true).await.unwrap();
    let run = AgentRunId::from_bytes(random_bytes());
    let runner = super::agent(&owner, run.clone(), ChatAudience::Personal);
    let ids: BTreeSet<_> = (0..258)
        .map(|index: u128| NoteId::from_bytes(index.to_be_bytes()))
        .collect();
    let last = ids.last().unwrap();
    let mut writes = tokio::task::JoinSet::new();
    let mut expected = Vec::with_capacity(ids.len());
    for (index, id) in ids.iter().enumerate() {
        let store = store.clone();
        let runner = runner.clone();
        let request = mutation(
            &runner,
            CreateNote {
                folder_page: false,
                note: id.clone(),
                parent: Some(if id == last {
                    project.clone()
                } else {
                    outside.clone()
                }),
                slug: format!("overflow-card-{index}"),
                class: DocClass::UserDoc,
                carrier: "---\nstatus: todo\n---\n".into(),
            },
        );
        writes.spawn(async move { store.create_note(runner, request).await.unwrap().value });
        if writes.len() == 32 {
            expected.push(writes.join_next().await.unwrap().unwrap());
        }
    }
    while let Some(note) = writes.join_next().await {
        expected.push(note.unwrap());
    }
    OverflowFixture {
        owner,
        project,
        excluded,
        run,
        expected,
    }
}

impl OverflowFixture {
    pub(super) async fn exercise(self, store: &CanonicalStore, runtime: &ProjectorRuntime) {
        let scope = self.owner.scope().clone();
        sync(store, runtime, &scope).await;
        let bus = runtime.engine().event_bus();
        let after = ChangeCursor {
            scope: scope.clone(),
            after: store.read_space(&scope.space_id).await.unwrap().last_seq,
        };
        let reader = project_pat(&self.owner, &self.project);
        let mut visible = bus.subscribe(reader.clone(), after.clone()).await.unwrap();
        let mut hidden = bus
            .subscribe(project_pat(&self.owner, &self.excluded), after.clone())
            .await
            .unwrap();

        let expected = self.expected.len() as u64;
        let rolled = store
            .rollback_agent_run_by_id(self.owner.clone(), mutation(&self.owner, self.run))
            .await
            .unwrap();
        let end = rolled.receipt.seq();
        assert_eq!(rolled.value.trashed.len() as u64, expected);
        assert_eq!(end.get() - after.after.get(), expected);

        // Rollback writes note changes in NoteId order. The only visible card
        // follows both the producer cap and multiple authorization-filtered pages.
        let ChangeReadResult::Log(first) = store
            .read_changes(
                reader,
                ChangeRead::Log {
                    after,
                    through: end,
                    limit: PageLimit::new(64).unwrap(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected an authorized change page");
        };
        assert!(!first.complete && first.changes.is_empty());
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = visible.next().await.unwrap().unwrap();
                if event.seq == end && matches!(event.kind, SpaceEventKind::ResyncRequired) {
                    break;
                }
            }
        })
        .await
        .expect("the affected project receives its proven command refresh");

        // The already-observed refresh establishes that this sentinel follows it.
        bus.publish(
            event_publication(),
            SpaceEvent {
                scope,
                seq: end,
                kind: SpaceEventKind::Lifecycle(SpaceLifecycle::Active),
            },
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = hidden.next().await.unwrap().unwrap();
                match event.kind {
                    SpaceEventKind::Changed(_) | SpaceEventKind::ResyncRequired
                        if event.seq == end =>
                    {
                        panic!("an entirely hidden command's sequence escaped");
                    }
                    SpaceEventKind::Lifecycle(SpaceLifecycle::Active) => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("the excluded project receives no command refresh");
    }
}

pub(super) struct DepthFixture {
    owner: SpaceContext,
    view: ViewRef,
    view_revision: NoteRevision,
    card: NoteRevision,
}

/// Create canonical history before starting the projector to exercise the cold
/// seed path without projecting each intermediate folder command.
pub(super) async fn prepare_depth(store: &CanonicalStore) -> DepthFixture {
    let (_, owner) = open_space(store).await;
    let mut deepest = None;
    for depth in 0..MAX_FOLDER_DEPTH {
        deepest = Some(
            folder(store, &owner, deepest, "d", depth == 0)
                .await
                .unwrap(),
        );
    }
    let deepest = deepest.expect("a positive depth limit");
    assert!(matches!(
        folder(store, &owner, Some(deepest.clone()), "d", false).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidState,
    ));

    let (view, view_revision) = create_view(
        store,
        &owner,
        &deepest,
        "boundary-board",
        "board",
        "{scope: project}",
        "group_by: status\nfilter: {exists: status}\n",
    )
    .await;
    let card = create_note(
        store,
        &owner,
        Some(deepest),
        "boundary-card",
        "---\nstatus: todo\n---\n".into(),
    )
    .await;
    DepthFixture {
        owner,
        view,
        view_revision,
        card,
    }
}

impl DepthFixture {
    pub(super) async fn exercise(self, store: &CanonicalStore, runtime: &ProjectorRuntime) {
        sync(store, runtime, self.owner.scope()).await;
        let engine = runtime.engine();
        let result = query(&engine, self.owner.clone(), self.view.clone())
            .await
            .expect("read a view 256 edges beneath the root");
        assert_eq!(result.rows.items.len(), 1);
        let card = &result.rows.items[0].card;
        assert_eq!(
            card.document.provenance().reference().note_id,
            self.card.note
        );
        assert!(card.path.contains("boundary-card"));

        let target = group("doing");
        let request = mutation(
            &self.owner,
            MoveBoardCard {
                view: self.view,
                note: self.card.note,
                group: target.clone(),
                before: None,
                after: None,
                fields: BTreeMap::from([(
                    "status".into(),
                    Some(YamlValue::String("doing".into())),
                )]),
                expected_note: self.card.revision,
                expected_view: self.view_revision.revision,
                expected_rank: RankExpectation::Absent,
            },
        );
        let moved = store
            .move_board_card(self.owner, request)
            .await
            .expect("plan a board move at the canonical depth limit");
        assert_eq!(moved.value.group, target);
    }
}

fn causal() -> CausalBasis {
    CausalBasis::Await(AwaitWatermarks::default())
}

fn event_publication() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::EventPublication),
        budget: budget(),
    }
}

fn group(value: &str) -> GroupKey {
    GroupKey::Value(ScalarValue::String(value.into()))
}

async fn graph_settlement_requires_full_space_access(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    let (scope, owner) = open_space(store).await;
    let project = folder(store, &owner, None, "graph-project", true)
        .await
        .unwrap();
    sync(store, runtime, &scope).await;
    let after = ChangeCursor {
        scope: scope.clone(),
        after: store.read_space(&scope.space_id).await.unwrap().last_seq,
    };
    let bus = runtime.engine().event_bus();
    let mut full = bus.subscribe(owner.clone(), after.clone()).await.unwrap();
    let project_stream = bus
        .subscribe(project_pat(&owner, &project), after.clone())
        .await
        .unwrap();
    let mut grants = owner.auth().spaces().clone();
    let limited = grants.get_mut(&scope.space_id).unwrap();
    limited.role = SpaceRole::Viewer;
    limited.read_classes = BTreeSet::from([DocClass::AgentMemory]);
    let principal = owner.auth().for_pat(grants).unwrap();
    let ctx = SpaceContext::new(principal, scope.clone(), budget()).unwrap();
    let class_stream = bus.subscribe(ctx, after).await.unwrap();

    create_note(store, &owner, None, "hidden-graph-note", "# Hidden".into()).await;
    let hidden = store.read_space(&scope.space_id).await.unwrap().last_seq;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = full.next().await.unwrap().unwrap();
            if event.seq == hidden && matches!(event.kind, SpaceEventKind::GraphSettled { .. }) {
                break;
            }
        }
    })
    .await
    .expect("the whole-Space subscriber receives the actual settlement");

    let visible = NoteId::from_bytes(random_bytes());
    store
        .create_note(
            owner.clone(),
            mutation(
                &owner,
                CreateNote {
                    folder_page: false,
                    note: visible.clone(),
                    parent: Some(project),
                    slug: "visible-graph-note".into(),
                    class: DocClass::AgentMemory,
                    carrier: "---\nclass: agent-memory\n---\n# Visible".into(),
                },
            ),
        )
        .await
        .unwrap();
    for mut stream in [project_stream, class_stream] {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let event = stream.next().await.unwrap().unwrap();
                match event.kind {
                    SpaceEventKind::GraphSettled { .. } => {
                        panic!("a restricted subscriber observed whole-Space graph settlement");
                    }
                    SpaceEventKind::Changed(change)
                        if change.entity
                            == notarium_core::ports::EntityId::Note(visible.clone()) =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("restricted subscriptions still receive visible entity changes");
    }
}

fn project_pat(owner: &SpaceContext, project: &FolderId) -> SpaceContext {
    let mut grants = owner.auth().spaces().clone();
    let grant = grants.get_mut(&owner.scope().space_id).unwrap();
    grant.project_root = Some(project.clone());
    grant.role = SpaceRole::Viewer;
    let auth = owner.auth().for_pat(grants).unwrap();
    SpaceContext::new(auth, owner.scope().clone(), budget()).unwrap()
}

async fn query(
    engine: &ProjectionEngine,
    reader: SpaceContext,
    view: ViewRef,
) -> Result<ViewResult, PortError> {
    engine
        .query_view(
            reader,
            ReadRequest::Open {
                query: ViewQuery {
                    view,
                    filter: FieldFilterAstV1 {
                        version: 1,
                        predicate: Predicate::All(Vec::new()),
                    },
                    sort: None,
                    group_by: None,
                    limit: PageLimit::new(5).unwrap(),
                },
                causal: causal(),
            },
        )
        .await
}

async fn folder(
    store: &CanonicalStore,
    owner: &SpaceContext,
    parent: Option<FolderId>,
    slug: &str,
    is_project: bool,
) -> Result<FolderId, PortError> {
    let folder_id = FolderId::from_bytes(random_bytes());
    store
        .create_folder(CreateFolderSpec {
            scope: owner.scope().clone(),
            active_epoch: LeaseEpoch::new(1).unwrap(),
            folder_id: folder_id.clone(),
            parent,
            slug: slug.into(),
            display_name: slug.into(),
            is_project,
            project_slug: is_project.then(|| slug.to_owned()),
            actor: owner.auth().principal().clone(),
            timestamp: None,
        })
        .await?;
    Ok(folder_id)
}

async fn create_note(
    store: &CanonicalStore,
    owner: &SpaceContext,
    parent: Option<FolderId>,
    slug: &str,
    carrier: String,
) -> NoteRevision {
    store
        .create_note(
            owner.clone(),
            mutation(
                owner,
                CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes(random_bytes()),
                    parent,
                    slug: slug.into(),
                    class: DocClass::UserDoc,
                    carrier,
                },
            ),
        )
        .await
        .unwrap()
        .value
}

async fn create_view(
    store: &CanonicalStore,
    owner: &SpaceContext,
    parent: &FolderId,
    slug: &str,
    kind: &str,
    source: &str,
    body: &str,
) -> (ViewRef, NoteRevision) {
    let key = ViewKey::from_bytes(random_bytes());
    let note = create_note(
        store,
        owner,
        Some(parent.clone()),
        slug,
        view_carrier(&key, kind, source, body),
    )
    .await;
    (
        ViewRef {
            note: note.note.clone(),
            key,
        },
        note,
    )
}

fn view_carrier(key: &ViewKey, kind: &str, source: &str, body: &str) -> String {
    format!("```nota\nid: {key}\ntype: {kind}\nsource: {source}\n{body}```\n")
}

#[tokio::test]
async fn keeper_pin_tracks_project_moves_at_current_and_lagging_cuts() {
    use notarium_canonical::{CanonicalConfig, CanonicalRuntime};
    use notarium_core::{
        auth::{EngineAuthContext, VerifiedHuman},
        ids::{GrantId, InstallationId, ProjectionGeneration},
        model::NoteRef,
        ports::{MarkProject, NoteReadPort},
    };
    use notarium_projections::{NoteLinkDirection, ProjectionConfig};

    let scratch = super::Scratch::new();
    let root = scratch.root();
    let (store, canonical) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes(random_bytes()),
        root.clone(),
    ))
    .await
    .unwrap();
    let (scope, owner) = open_space(&store).await;
    let author = SpaceContext::new(
        EngineAuthContext::for_human(
            VerifiedHuman::attest(
                owner.auth().principal().clone(),
                GrantId::from_bytes(random_bytes()),
                owner.auth().spaces().clone(),
                true,
            )
            .with_human_management(true),
        ),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let project = folder(&store, &author, None, "keeper-project", true)
        .await
        .unwrap();
    let sibling = folder(&store, &author, None, "sibling", true)
        .await
        .unwrap();
    let shared = folder(&store, &author, None, ".abilities", false)
        .await
        .unwrap();
    let private = folder(&store, &author, Some(sibling.clone()), ".abilities", false)
        .await
        .unwrap();
    let skill = NoteId::from_bytes(random_bytes());
    let created = store
        .create_note(
            author.clone(),
            mutation(
                &author,
                CreateNote {
                    folder_page: false,
                    note: skill.clone(),
                    parent: Some(private.clone()),
                    slug: "shared-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: shared-skill\n---\nShared skill.\n".into(),
                },
            ),
        )
        .await
        .unwrap();
    let keeper_for = |project| {
        SpaceContext::new(
            owner
                .auth()
                .for_keeper(
                    AgentRunId::from_bytes(random_bytes()),
                    scope.space_id.clone(),
                    Some(project),
                    BTreeSet::from([NoteRef {
                        space_id: scope.space_id.clone(),
                        note_id: skill.clone(),
                    }]),
                )
                .unwrap(),
            scope.clone(),
            budget(),
        )
        .unwrap()
    };
    let keeper = keeper_for(sibling.clone());
    let request = |revision| notarium_core::ports::GetNote {
        note: skill.clone(),
        revision,
        causal: causal(),
    };
    // No root project yet. Moving the whole directory leaves the original
    // Skill revision intact, but does not make it a Space ability.
    assert!(store.get_note(keeper.clone(), request(None)).await.is_ok());
    let ordinary = folder(&store, &author, None, "ordinary", false)
        .await
        .unwrap();
    let mut revision = store
        .resolve_folder_path(author.clone(), Some(sibling.clone()), ".abilities".into())
        .await
        .unwrap()
        .unwrap()
        .revision;
    let runtime = ProjectorRuntime::start_sqlite(
        store.clone(),
        super::projection_context(),
        root,
        ProjectionGeneration::new(1).unwrap(),
        ProjectionConfig::default(),
    )
    .await
    .unwrap();
    sync(&store, &runtime, &scope).await;
    let engine = runtime.engine();
    for (parent, visible) in [(ordinary, false), (sibling, true)] {
        sync(&store, &runtime, &scope).await;
        let _hold = engine.pause_before_projection_for_test(&scope, 1).unwrap();
        let mut change = mutation(
            &author,
            notarium_core::ports::MoveFolder {
                folder: private.clone(),
                new_parent: Some(parent),
            },
        );
        change.preconditions.revision = Some(revision);
        revision = store
            .move_folder(author.clone(), change)
            .await
            .unwrap()
            .into_value()
            .revision;
        let meta = store.get_note_metadata(keeper.clone(), request(None)).await;
        let body = store
            .get_note(
                keeper.clone(),
                request(Some(created.value.revision.clone())),
            )
            .await;
        let snapshot = engine
            .acquire_snapshot(keeper.clone(), causal())
            .await
            .unwrap();
        assert!(snapshot.lookup(&skill).unwrap().is_none());
        assert!(matches!(
            engine
                .note_links(
                    keeper.clone(),
                    &skill,
                    NoteLinkDirection::Outgoing,
                    None,
                    PageLimit::new(1).unwrap()
                )
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
        if visible {
            meta.unwrap();
            body.unwrap();
        } else {
            assert!(matches!(
                meta,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ));
            assert!(matches!(
                body,
                Err(PortError::Domain(DomainError::ResourceNotFound))
            ));
        }
    }
    let mut transfer = mutation(
        &author,
        MoveNote {
            note: skill.clone(),
            parent: Some(shared.clone()),
            slug: "shared-skill".into(),
        },
    );
    transfer.preconditions.revision = Some(created.value.revision);
    let created = store.move_note(author.clone(), transfer).await.unwrap();
    let keeper = keeper_for(project);
    let home = store
        .resolve_folder_path(author.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    let mut mark = mutation(
        &author,
        MarkProject {
            folder: home.reference.folder_id.clone(),
            project_slug: "keeper-home".into(),
            display_name: None,
        },
    );
    mark.preconditions.revision = Some(home.revision);
    store.mark_project(author.clone(), mark).await.unwrap();
    let home_keeper = keeper_for(home.reference.folder_id.clone());
    for reader in [&keeper, &home_keeper] {
        let read = store.get_note(reader.clone(), request(None)).await.unwrap();
        assert_eq!(read.parent, None);
        assert_eq!(read.provenance.unwrap().path, ".abilities/shared-skill.md");
        let meta = store
            .get_note_metadata(
                reader.clone(),
                request(Some(created.value.revision.clone())),
            )
            .await
            .unwrap();
        assert_eq!(meta.parent, None);
        let seed = store
            .read_changes(
                reader.clone(),
                ChangeRead::Seed {
                    scope: scope.clone(),
                    cutoff: None,
                    limit: PageLimit::new(200).unwrap(),
                },
            )
            .await
            .unwrap();
        let ChangeReadResult::Seed(seed) = seed else {
            panic!("expected seed")
        };
        let row = seed
            .notes
            .iter()
            .find(|row| row.document.reference().note_id == skill)
            .unwrap();
        assert_eq!(row.parent, None);
    }
    assert_eq!(
        store
            .get_note(author.clone(), request(None))
            .await
            .unwrap()
            .parent,
        Some(shared.clone())
    );
    sync(&store, &runtime, &scope).await;
    let snapshot = || engine.acquire_snapshot(keeper.clone(), causal());
    let initial = snapshot().await.unwrap();
    assert!(initial.lookup(&skill).unwrap().is_some());
    // The individual Skill grant does not expand the root project's folder
    // search mask or the project vocabulary.
    let root_snapshot = engine
        .acquire_snapshot(home_keeper.clone(), causal())
        .await
        .unwrap();
    assert!(root_snapshot.lookup(&skill).unwrap().is_some());
    for (folder, expected) in [(None, true), (Some(&home.reference.folder_id), false)] {
        assert_eq!(
            engine
                .filter_live_visible(
                    &home_keeper,
                    std::slice::from_ref(&skill),
                    notarium_core::ports::NotePlacementFilter {
                        folder,
                        exclude_space_service: false
                    }
                )
                .await
                .unwrap(),
            [expected]
        );
    }
    assert_eq!(
        root_snapshot
            .folder_subtree(&home.reference.folder_id)
            .await
            .unwrap()
            .count(),
        0
    );
    let counts = engine
        .note_reads()
        .project_note_counts(home_keeper.clone(), home.reference.clone(), causal(), None)
        .await
        .unwrap();
    assert!(counts.counts.is_empty());
    assert!(counts.known_tags.is_empty());

    let (skills, _) = create_view(
        &store,
        &author,
        &home.reference.folder_id,
        "home-skills",
        "table",
        "{scope: folder, folder: '/', classes: [skill]}",
        "",
    )
    .await;
    sync(&store, &runtime, &scope).await;
    assert_eq!(
        query(&engine, author.clone(), skills.clone())
            .await
            .unwrap()
            .rows
            .items
            .len(),
        1
    );
    assert!(
        query(&engine, home_keeper.clone(), skills)
            .await
            .unwrap()
            .rows
            .items
            .is_empty()
    );
    let relocate = |parent, revision| {
        let mut request = mutation(
            &author,
            MoveNote {
                note: skill.clone(),
                parent: Some(parent),
                slug: "shared-skill".into(),
            },
        );
        request.preconditions.revision = Some(revision);
        store.move_note(author.clone(), request)
    };
    let moved = relocate(private, created.value.revision).await.unwrap();
    sync(&store, &runtime, &scope).await;
    assert_eq!(
        engine
            .filter_live_visible(&keeper, std::slice::from_ref(&skill), Default::default())
            .await
            .unwrap(),
        vec![false]
    );
    assert!(initial.lookup(&skill).unwrap().is_none());
    let current = snapshot().await.unwrap();
    assert_eq!(current.cut().projected_seq, moved.receipt.seq());
    assert_eq!(current.cut().canonical_seq, current.cut().projected_seq);
    assert!(current.lookup(&skill).unwrap().is_none());

    let returned_revision;
    {
        let _hold = engine.pause_before_projection_for_test(&scope, 1).unwrap();
        let returned = relocate(shared, moved.value.revision).await.unwrap();
        returned_revision = returned.value.revision;
        assert_eq!(
            engine
                .filter_live_visible(&keeper, std::slice::from_ref(&skill), Default::default())
                .await
                .unwrap(),
            vec![true]
        );
        let lagging = snapshot().await.unwrap();
        assert_eq!(lagging.cut().canonical_seq, returned.receipt.seq());
        assert_eq!(lagging.cut().projected_seq, moved.receipt.seq());
        assert!(lagging.lookup(&skill).unwrap().is_none());
        assert!(matches!(
            engine
                .note_links(
                    keeper.clone(),
                    &skill,
                    NoteLinkDirection::Outgoing,
                    None,
                    PageLimit::new(1).unwrap(),
                )
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ));
    }
    sync(&store, &runtime, &scope).await;
    assert!(snapshot().await.unwrap().lookup(&skill).unwrap().is_some());

    // A folder board excludes individually visible Space skills, including
    // when deciding whether to deliver a resync notice to this subscriber.
    let (board, view) = create_view(
        &store,
        &author,
        &home.reference.folder_id,
        "home-board",
        "board",
        "{scope: folder, folder: '/', classes: [skill]}",
        "group_by: status\n",
    )
    .await;
    sync(&store, &runtime, &scope).await;
    let after = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let mut stream = engine
        .event_bus()
        .subscribe(
            home_keeper,
            ChangeCursor {
                scope: scope.clone(),
                after,
            },
        )
        .await
        .unwrap();
    let moved = store
        .move_board_card(
            author.clone(),
            mutation(
                &author,
                MoveBoardCard {
                    view: board,
                    note: skill.clone(),
                    group: group("doing"),
                    before: None,
                    after: None,
                    fields: BTreeMap::from([(
                        "status".into(),
                        Some(YamlValue::String("doing".into())),
                    )]),
                    expected_note: returned_revision,
                    expected_view: view.revision,
                    expected_rank: RankExpectation::Absent,
                },
            ),
        )
        .await
        .unwrap();
    sync(&store, &runtime, &scope).await;
    create_note(&store, &author, None, "sentinel", "# Sentinel".into()).await;
    sync(&store, &runtime, &scope).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = stream.next().await.unwrap().unwrap();
            if event.seq > moved.receipt.seq() {
                break;
            }
            assert!(!matches!(
                event.kind,
                SpaceEventKind::Board(_) | SpaceEventKind::ResyncRequired
            ));
        }
    })
    .await
    .unwrap();
    drop(stream);
    runtime.shutdown().await.unwrap();
    canonical.shutdown().await.unwrap();
}

async fn keeper_readonly_abilities_isolation_on_changes_events_and_graph(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    use notarium_core::ports::{DeleteDisposition, DeleteNote, EntityId, GraphQuery, GraphTier};

    let (scope, owner) = open_space(store).await;
    let proj = folder(store, &owner, None, "keeper-iso-proj", true)
        .await
        .unwrap();
    let (skill_board, skill_board_rev) = create_view(
        store,
        &owner,
        &proj,
        "keeper-skill-board",
        "board",
        "{scope: space, classes: [user-doc, agent-memory, skill]}",
        "group_by: status\nfilter: {exists: status}\n",
    )
    .await;
    let mem_card = store
        .create_note(
            owner.clone(),
            mutation(
                &owner,
                CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes(random_bytes()),
                    parent: Some(proj.clone()),
                    slug: "keeper-mem-card".into(),
                    class: DocClass::AgentMemory,
                    carrier: "---\nstatus: todo\n---\nMemory card.\n".into(),
                },
            ),
        )
        .await
        .unwrap()
        .value;
    sync(store, runtime, &scope).await;

    let skill_author_auth = notarium_core::auth::EngineAuthContext::for_human(
        notarium_core::auth::VerifiedHuman::attest(
            owner.auth().principal().clone(),
            notarium_core::ids::GrantId::from_bytes(random_bytes()),
            owner.auth().spaces().clone(),
            true,
        )
        .with_human_management(true),
    );
    let skill_author = SpaceContext::new(skill_author_auth, scope.clone(), budget()).unwrap();
    // Create one unapproved Skill note before `after` so its subsequent Purge row
    // falls inside `after..=end` without an erased Create payload inside that window.
    let unapproved_skill_purged = store
        .create_note(
            skill_author.clone(),
            mutation(
                &skill_author,
                CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes(random_bytes()),
                    parent: Some(proj.clone()),
                    slug: "unapproved-purged-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nstatus: todo\n---\nPurged secret skill.\n".into(),
                },
            ),
        )
        .await
        .unwrap()
        .value;
    sync(store, runtime, &scope).await;

    let keeper_auth = owner
        .auth()
        .for_keeper(
            AgentRunId::from_bytes(random_bytes()),
            scope.space_id.clone(),
            None,
            BTreeSet::new(),
        )
        .unwrap();
    let keeper = SpaceContext::new(keeper_auth, scope.clone(), budget()).unwrap();
    let after_seq = store.read_space(&scope.space_id).await.unwrap().last_seq;
    let after = ChangeCursor {
        scope: scope.clone(),
        after: after_seq,
    };
    let engine = runtime.engine();
    let bus = engine.event_bus();
    let mut keeper_stream = bus.subscribe(keeper.clone(), after.clone()).await.unwrap();

    // Create a live unapproved Skill note, move BOTH the unapproved Skill note and a
    // visible AgentMemory card on `skill_board` while `keeper_stream` is open (exercising
    // `keeper_skill_scoped` in `board_events`), purge the pre-existing unapproved Skill note,
    // then create a visible UserDoc note.
    let unapproved_skill_live = store
        .create_note(
            skill_author.clone(),
            mutation(
                &skill_author,
                CreateNote {
                    folder_page: false,
                    note: NoteId::from_bytes(random_bytes()),
                    parent: Some(proj.clone()),
                    slug: "unapproved-secret-skill".into(),
                    class: DocClass::Skill,
                    carrier: "---\nstatus: todo\n---\nSecret skill body.\n".into(),
                },
            ),
        )
        .await
        .unwrap()
        .value;
    sync(store, runtime, &scope).await;
    let _skill_moved = store
        .move_board_card(
            skill_author.clone(),
            mutation(
                &skill_author,
                MoveBoardCard {
                    view: skill_board.clone(),
                    note: unapproved_skill_live.note.clone(),
                    group: group("doing"),
                    before: None,
                    after: None,
                    fields: BTreeMap::from([(
                        "status".into(),
                        Some(YamlValue::String("doing".into())),
                    )]),
                    expected_note: unapproved_skill_live.revision.clone(),
                    expected_view: skill_board_rev.revision.clone(),
                    expected_rank: RankExpectation::Absent,
                },
            ),
        )
        .await
        .unwrap();
    let mem_card_moved_committed = store
        .move_board_card(
            owner.clone(),
            mutation(
                &owner,
                MoveBoardCard {
                    view: skill_board.clone(),
                    note: mem_card.note.clone(),
                    group: group("doing"),
                    before: None,
                    after: None,
                    fields: BTreeMap::from([(
                        "status".into(),
                        Some(YamlValue::String("doing".into())),
                    )]),
                    expected_note: mem_card.revision.clone(),
                    expected_view: skill_board_rev.revision.clone(),
                    expected_rank: RankExpectation::Absent,
                },
            ),
        )
        .await
        .unwrap();
    let move_seq = mem_card_moved_committed.receipt.seq();
    let mem_card = mem_card_moved_committed.value.revision;

    // Read the board-move event BEFORE any unrelated purge occurs so `ResyncRequired`
    // is proven to come specifically from Board filtering at `move_seq` (not purge scrubbing).
    sync(store, runtime, &scope).await;
    let mut saw_move_resync = false;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = keeper_stream.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::GraphSettled { .. } => {
                    panic!("whole-space Keeper must not receive Space-wide GraphSettled");
                }
                SpaceEventKind::Board(_) => {
                    panic!("whole-space Keeper must not receive full Board delta for Skill-sourced board");
                }
                SpaceEventKind::Changed(change)
                    if change.entity == EntityId::Note(unapproved_skill_live.note.clone())
                        || change.entity == EntityId::Note(unapproved_skill_purged.note.clone()) =>
                {
                    panic!("whole-space Keeper must not observe unapproved Skill change event");
                }
                SpaceEventKind::ResyncRequired if event.seq == move_seq => {
                    saw_move_resync = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("whole-space Keeper must receive ResyncRequired at exact board move receipt seq before purge");
    assert!(saw_move_resync);

    store
        .delete_note(
            skill_author.clone(),
            mutation(
                &skill_author,
                DeleteNote {
                    note: unapproved_skill_purged.note.clone(),
                    disposition: DeleteDisposition::Purge,
                },
            ),
        )
        .await
        .unwrap();
    let visible_doc = create_note(
        store,
        &owner,
        Some(proj),
        "visible-keeper-doc",
        "---\nstatus: todo\n---\nVisible.\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;
    let end = store.read_space(&scope.space_id).await.unwrap().last_seq;

    // 1. Canonical change log must hide both Create and Purge of unapproved Skill notes.
    let ChangeReadResult::Log(page) = store
        .read_changes(
            keeper.clone(),
            ChangeRead::Log {
                after,
                through: end,
                limit: PageLimit::new(64).unwrap(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected authorized change log for whole-space Keeper");
    };
    assert!(
        page.changes
            .iter()
            .any(|c| c.entity == EntityId::Note(visible_doc.note.clone())),
        "Keeper must still observe visible UserDoc change"
    );
    assert!(
        !page.changes.iter().any(|c| {
            c.entity == EntityId::Note(unapproved_skill_live.note.clone())
                || c.entity == EntityId::Note(unapproved_skill_purged.note.clone())
        }),
        "whole-space Keeper must not observe unapproved Skill create or purge in read_changes"
    );

    // 2. Subsequent stream events after the unapproved Skill purge must still hide
    //    GraphSettled, Board deltas, and unapproved Skill changes, while delivering visible_doc.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = keeper_stream.next().await.unwrap().unwrap();
            match event.kind {
                SpaceEventKind::GraphSettled { .. } => {
                    panic!("whole-space Keeper must not receive Space-wide GraphSettled");
                }
                SpaceEventKind::Board(_) => {
                    panic!("whole-space Keeper must not receive full Board delta for Skill-sourced board");
                }
                SpaceEventKind::Changed(change)
                    if change.entity == EntityId::Note(unapproved_skill_live.note.clone())
                        || change.entity == EntityId::Note(unapproved_skill_purged.note.clone()) =>
                {
                    panic!("whole-space Keeper must not observe unapproved Skill change event");
                }
                SpaceEventKind::Changed(change)
                    if change.entity == EntityId::Note(visible_doc.note.clone()) =>
                {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("whole-space Keeper still receives visible UserDoc event");

    // 3. Superclusters graph tier must not bypass Keeper Skill isolation.
    let graph_err = engine
        .query_graph(
            keeper.clone(),
            GraphQuery {
                tier: GraphTier::Superclusters,
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(Vec::new()),
                },
                causal: None,
            },
        )
        .await;
    assert!(
        matches!(
            graph_err,
            Err(PortError::Domain(
                DomainError::ResourceNotFound | DomainError::AccessDenied
            ))
        ),
        "whole-space Keeper must not bypass Skill isolation on Superclusters graph, got {graph_err:?}"
    );
    let lens_cluster_err = engine
        .query_graph(
            keeper.clone(),
            GraphQuery {
                tier: GraphTier::Lens {
                    cluster: Some(notarium_core::ids::ClusterId::from_bytes([1; 16])),
                    project: None,
                    tags: Vec::new(),
                },
                filter: FieldFilterAstV1 {
                    version: 1,
                    predicate: Predicate::All(Vec::new()),
                },
                causal: None,
            },
        )
        .await;
    assert!(
        matches!(
            lens_cluster_err,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "scoped Keeper must not bypass cluster isolation on GraphTier::Lens {{ cluster: Some(..) }}, got {lens_cluster_err:?}"
    );

    // 4. Keepers are rejected at the move_board_card entry point (human-only shared board order).
    let move_err = store
        .move_board_card(
            keeper.clone(),
            mutation(
                &keeper,
                MoveBoardCard {
                    view: skill_board,
                    note: mem_card.note,
                    group: group("doing"),
                    before: None,
                    after: None,
                    fields: BTreeMap::from([(
                        "status".into(),
                        Some(YamlValue::String("doing".into())),
                    )]),
                    expected_note: mem_card.revision,
                    expected_view: skill_board_rev.revision,
                    expected_rank: RankExpectation::Absent,
                },
            ),
        )
        .await;
    assert!(
        matches!(move_err, Err(PortError::Domain(DomainError::AccessDenied))),
        "Keeper must be rejected from move_board_card with AccessDenied, got {move_err:?}"
    );
}

async fn rollback_preserves_updated_at_sort_and_pre_run_manual_order(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    use notarium_core::ports::{DeleteDisposition, DeleteNote, RankNeighbor};

    let (scope, owner) = open_space(store).await;
    let engine = runtime.engine();

    // Case C: Human manually ranks `[Second, First]` before agent run; agent edits `First`'s
    // status frontmatter to `doing`; human trashes board `V`, rolls back agent run by id, and
    // restores `V` from trash. Rollback MUST preserve human's pre-run manual rank `[Second, First]`.
    let proj_c = folder(store, &owner, None, "rb-trashed-preserve-manual", true)
        .await
        .unwrap();
    let (vc, vc_rev) = create_view(
        store,
        &owner,
        &proj_c,
        "rb-manual-trash-board",
        "board",
        "{scope: project}",
        "group_by: status\nfilter: {exists: status}\nsort: [{field: title, type: string, direction: asc}]\n",
    )
    .await;
    let mc_first = create_note(
        store,
        &owner,
        Some(proj_c.clone()),
        "mc-first",
        "---\nstatus: todo\ntitle: First\n---\n".into(),
    )
    .await;
    let mc_second = create_note(
        store,
        &owner,
        Some(proj_c),
        "mc-second",
        "---\nstatus: todo\ntitle: Second\n---\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;
    store
        .move_board_card(
            owner.clone(),
            mutation(
                &owner,
                MoveBoardCard {
                    view: vc.clone(),
                    note: mc_second.note.clone(),
                    group: group("todo"),
                    before: Some(RankNeighbor {
                        note: mc_first.note.clone(),
                        expected_rank: RankExpectation::Absent,
                    }),
                    after: None,
                    fields: BTreeMap::new(),
                    expected_note: mc_second.revision.clone(),
                    expected_view: vc_rev.revision.clone(),
                    expected_rank: RankExpectation::Absent,
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &scope).await;

    let run_c = AgentRunId::from_bytes(random_bytes());
    let agent_c = super::agent(&owner, run_c.clone(), ChatAudience::Personal);
    let old_first = "---\nstatus: todo\ntitle: First\n---\n";
    let analyzed_first =
        notarium_syntax::frontmatter::analyze(old_first, DocClass::UserDoc).unwrap();
    let plan_first = notarium_syntax::patch::plan(
        old_first,
        analyzed_first.carrier.body,
        vec![(
            CarrierEditOrigin::Header,
            analyzed_first.carrier.header.unwrap(),
            "---\nstatus: doing\ntitle: First\n---\n".to_owned(),
        )],
    )
    .unwrap();
    let mut edit_first = mutation(
        &agent_c,
        EditNote {
            note: mc_first.note.clone(),
            plan: plan_first,
        },
    );
    edit_first.preconditions.revision = Some(mc_first.revision.clone());
    store.edit_note(agent_c.clone(), edit_first).await.unwrap();
    store
        .delete_note(
            owner.clone(),
            mutation(
                &owner,
                DeleteNote {
                    note: vc_rev.note.clone(),
                    disposition: DeleteDisposition::Trash,
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &scope).await;

    store
        .rollback_agent_run_by_id(owner.clone(), mutation(&owner, run_c))
        .await
        .unwrap();
    store
        .delete_note(
            owner.clone(),
            mutation(
                &owner,
                DeleteNote {
                    note: vc_rev.note.clone(),
                    disposition: DeleteDisposition::Restore,
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &scope).await;
    let vc_ids: Vec<NoteId> = query(&engine, owner.clone(), vc)
        .await
        .unwrap()
        .rows
        .items
        .into_iter()
        .map(|row| row.card.document.provenance().reference().note_id.clone())
        .collect();
    assert_eq!(
        vc_ids,
        vec![mc_second.note, mc_first.note],
        "restoring human-trashed board after rollback must preserve human pre-run manual rank [Second, First]"
    );

    // Case D: Unranked board sorted by `updated_at DESC` (`[Newer, Older]`).
    // Agent edits `Older`'s status to `doing` (bumping its `updated_at`). Rollback must restore
    // `Older`'s pre-run `note_heads.updated_at` so `[Newer, Older]` order is preserved.
    let proj_d = folder(store, &owner, None, "rb-updated-at-desc", true)
        .await
        .unwrap();
    let (vd, _vd_rev) = create_view(
        store,
        &owner,
        &proj_d,
        "rb-updated-board",
        "board",
        "{scope: project}",
        "group_by: status\nfilter: {exists: status}\nsort: [{field: updated_at, type: timestamp, direction: desc}]\n",
    )
    .await;
    let older = create_note(
        store,
        &owner,
        Some(proj_d.clone()),
        "u-older",
        "---\nstatus: todo\ntitle: Older\n---\n".into(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(15)).await;
    let newer = create_note(
        store,
        &owner,
        Some(proj_d),
        "u-newer",
        "---\nstatus: todo\ntitle: Newer\n---\n".into(),
    )
    .await;
    sync(store, runtime, &scope).await;
    let vd_before_ids: Vec<NoteId> = query(&engine, owner.clone(), vd.clone())
        .await
        .unwrap()
        .rows
        .items
        .into_iter()
        .map(|row| row.card.document.provenance().reference().note_id.clone())
        .collect();
    assert_eq!(vd_before_ids, vec![newer.note.clone(), older.note.clone()]);
    let older_ts_before = store
        .read_note_head_updated_at_for_test(&scope.space_id, &older.note)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(15)).await;
    let run_d = AgentRunId::from_bytes(random_bytes());
    let agent_d = super::agent(&owner, run_d.clone(), ChatAudience::Personal);
    let old_older = "---\nstatus: todo\ntitle: Older\n---\n";
    let analyzed_older =
        notarium_syntax::frontmatter::analyze(old_older, DocClass::UserDoc).unwrap();
    let plan_older = notarium_syntax::patch::plan(
        old_older,
        analyzed_older.carrier.body,
        vec![(
            CarrierEditOrigin::Header,
            analyzed_older.carrier.header.unwrap(),
            "---\nstatus: doing\ntitle: Older\n---\n".to_owned(),
        )],
    )
    .unwrap();
    let mut edit_older = mutation(
        &agent_d,
        EditNote {
            note: older.note.clone(),
            plan: plan_older,
        },
    );
    edit_older.preconditions.revision = Some(older.revision.clone());
    store.edit_note(agent_d.clone(), edit_older).await.unwrap();
    let older_ts_after_edit = store
        .read_note_head_updated_at_for_test(&scope.space_id, &older.note)
        .await
        .unwrap();
    assert!(
        older_ts_after_edit > older_ts_before,
        "agent edit must visibly advance note_heads.updated_at_sec/nsec ({older_ts_before:?} -> {older_ts_after_edit:?})"
    );
    sync(store, runtime, &scope).await;

    store
        .rollback_agent_run_by_id(owner.clone(), mutation(&owner, run_d))
        .await
        .unwrap();
    let older_ts_after_rollback = store
        .read_note_head_updated_at_for_test(&scope.space_id, &older.note)
        .await
        .unwrap();
    assert_eq!(
        older_ts_after_rollback, older_ts_before,
        "rollback must restore exact note_heads.updated_at_sec/nsec"
    );
    sync(store, runtime, &scope).await;
    let vd_after_ids: Vec<NoteId> = query(&engine, owner.clone(), vd)
        .await
        .unwrap()
        .rows
        .items
        .into_iter()
        .map(|row| row.card.document.provenance().reference().note_id.clone())
        .collect();
    assert_eq!(
        vd_after_ids,
        vec![newer.note, older.note],
        "rollback must restore pre-run note_heads.updated_at so updated_at DESC stays [Newer, Older]"
    );

    // Case F: Unified rollback must clear `folder_heads.cover_note_id`
    // when rolling back a run-created root folder cover page (`slug == "index"`).
    let run_f = AgentRunId::from_bytes(random_bytes());
    let agent_f = super::agent(&owner, run_f.clone(), ChatAudience::Personal);
    let root_cover_id = NoteId::from_bytes(random_bytes());
    store
        .create_note(
            agent_f.clone(),
            mutation(
                &agent_f,
                CreateNote {
                    note: root_cover_id.clone(),
                    parent: None,
                    slug: "index".into(),
                    class: DocClass::UserDoc,
                    carrier: "---\ntitle: Root Cover\n---\nCover body\n".into(),
                    folder_page: true,
                },
            ),
        )
        .await
        .unwrap();
    let root_before = store
        .resolve_folder_path(owner.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(root_before.cover_note.as_ref(), Some(&root_cover_id));
    store
        .rollback_agent_run_by_id(owner.clone(), mutation(&owner, run_f))
        .await
        .unwrap();
    let root_after = store
        .resolve_folder_path(owner.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        root_after.cover_note, None,
        "rolling back a run-created root cover page must clear folder_heads.cover_note_id"
    );
}

async fn hard_purge_of_current_schema_clears_without_resurrecting_superseded(
    store: &CanonicalStore,
    runtime: &ProjectorRuntime,
) {
    use notarium_canonical::UpdateSpaceSchema;
    use notarium_core::{
        ports::{DeleteDisposition, DeleteNote, Preconditions},
        query::{FieldSchema, FieldType, ScalarType},
    };

    let (scope, owner) = open_space(store).await;
    sync(store, runtime, &scope).await;
    let engine = runtime.engine();

    // Publish schema v1 (`status: string`), then supersede it with schema v2 (`priority: number`).
    let schema_v1_note = NoteId::from_bytes(random_bytes());
    let mut fields_v1 = BTreeMap::new();
    fields_v1.insert(
        "status".to_owned(),
        FieldSchema {
            kind: FieldType::Scalar(ScalarType::String),
            nullable: false,
        },
    );
    let v1_committed = store
        .update_space_schema(
            owner.clone(),
            mutation(
                &owner,
                UpdateSpaceSchema {
                    schema_note: schema_v1_note,
                    parent: None,
                    slug: "schema-v1".into(),
                    carrier: "---\ntitle: Schema V1\n---\n".into(),
                    schema: fields_v1,
                    expected_schema_revision: None,
                },
            ),
        )
        .await
        .unwrap();

    let schema_v2_note = NoteId::from_bytes(random_bytes());
    let mut fields_v2 = BTreeMap::new();
    fields_v2.insert(
        "priority".to_owned(),
        FieldSchema {
            kind: FieldType::Scalar(ScalarType::Number),
            nullable: false,
        },
    );
    let v2_committed = store
        .update_space_schema(
            owner.clone(),
            mutation(
                &owner,
                UpdateSpaceSchema {
                    schema_note: schema_v2_note.clone(),
                    parent: None,
                    slug: "schema-v2".into(),
                    carrier: "---\ntitle: Schema V2\n---\n".into(),
                    schema: fields_v2,
                    expected_schema_revision: Some(v1_committed.value.schema_revision),
                },
            ),
        )
        .await
        .unwrap();
    sync(store, runtime, &scope).await;
    let canonical_before = store
        .space_schema_snapshot(owner.clone(), None)
        .await
        .unwrap()
        .fields;
    assert!(
        canonical_before.contains_key("priority") && !canonical_before.contains_key("status"),
        "active schema before purge must be v2 (priority only), got {canonical_before:?}"
    );
    let snap_before = engine
        .acquire_snapshot(owner.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    let bad_before_filter = FieldFilterAstV1 {
        version: 1,
        predicate: Predicate::Eq {
            key: "priority".into(),
            value: ScalarValue::String("not-a-number".into()),
        },
    };
    let bad_before = snap_before.filter_notes(&bad_before_filter).await;
    let bad_before_err = bad_before.err();
    assert!(
        matches!(
            bad_before_err,
            Some(PortError::Domain(DomainError::ValidationFailed {
                ref diagnostic
            })) if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "projected schema before purge must reject non-numeric priority with InvalidQuery, got {bad_before_err:?}"
    );

    // Trash and hard-purge the active schema v2 note.
    let mut trash_mut = mutation(
        &owner,
        DeleteNote {
            note: schema_v2_note.clone(),
            disposition: DeleteDisposition::Trash,
        },
    );
    trash_mut.preconditions = Preconditions {
        revision: Some(v2_committed.value.note_revision),
        ..Preconditions::default()
    };
    let trashed = store.delete_note(owner.clone(), trash_mut).await.unwrap();
    let mut purge_mut = mutation(
        &owner,
        DeleteNote {
            note: schema_v2_note,
            disposition: DeleteDisposition::Purge,
        },
    );
    purge_mut.preconditions = Preconditions {
        revision: Some(trashed.value.revision),
        ..Preconditions::default()
    };
    store.delete_note(owner.clone(), purge_mut).await.unwrap();
    sync(store, runtime, &scope).await;

    let canonical_after = store
        .space_schema_snapshot(owner.clone(), None)
        .await
        .unwrap()
        .fields;
    assert!(
        canonical_after.is_empty(),
        "hard-purging active schema note must leave canonical schema empty (never resurrecting v1): {canonical_after:?}"
    );
    let snap_after = engine
        .acquire_snapshot(owner.clone(), CausalBasis::Await(Default::default()))
        .await
        .unwrap();
    assert!(
        snap_after
            .filter_notes(&FieldFilterAstV1 {
                version: 1,
                predicate: Predicate::Eq {
                    key: "priority".into(),
                    value: ScalarValue::String("now-untyped".into()),
                },
            })
            .await
            .is_ok(),
        "projected watermark.schema must clear v2 priority after hard purge"
    );
    assert!(
        snap_after
            .filter_notes(&FieldFilterAstV1 {
                version: 1,
                predicate: Predicate::Eq {
                    key: "status".into(),
                    value: ScalarValue::Number(notarium_core::value::ExactNumber::from(1i64)),
                },
            })
            .await
            .is_ok(),
        "projected watermark.schema must NOT resurrect superseded v1 status:String after hard purge"
    );
}
