use super::*;
use notarium_core::{
    auth::{AuthenticatedCredential, ChatAudience, SpaceGrant, SpaceRole, VerifiedHuman},
    classes::DocClass,
    ports::{AuthorityGuard, CallBudget},
};
use std::time::Duration;

fn context(event: u8) -> MaintenanceContext {
    MaintenanceContext {
        authority: notarium_core::ports::ServiceAuthority::admit(ServicePurpose::Revocation),
        budget: CallBudget {
            request: RequestId::from_bytes([event; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(3),
        },
    }
}

fn caller(
    principal: u8,
    space: &SpaceId,
    credential: AuthenticatedCredential,
) -> EngineAuthContext {
    let spaces = BTreeMap::from([(
        space.clone(),
        SpaceGrant {
            role: SpaceRole::Editor,
            read_classes: DocClass::all(),
            write_classes: DocClass::all(),
            project_root: None,
        },
    )]);
    EngineAuthContext::for_human(
        VerifiedHuman::attest(
            PrincipalId::from_bytes([principal; 16]),
            GrantId::from_bytes([principal; 16]),
            spaces,
            false,
        )
        .with_credential(credential),
    )
}

#[tokio::test]
async fn revoke_cancels_matching_registrations_and_runs_without_blocking() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([1; 16]);
    let auth = caller(2, &space, AuthenticatedCredential::TrustedNone);
    let run = auth
        .for_agent_run(
            AgentRunId::from_bytes([3; 16]),
            space.clone(),
            ChatAudience::Shared,
            auth.spaces().clone(),
        )
        .unwrap();
    let running = hub
        .register_run(context(4), &run, None, Cancellation::default())
        .unwrap();
    let member = RevocationSelector::Membership {
        space: space.clone(),
        principal: auth.principal().clone(),
    };
    let selectors = vec![
        VersionedSelector::new(member.clone(), 0),
        VersionedSelector::new(RevocationSelector::Space(space.clone()), 0),
    ];
    let token = Cancellation::default();
    let socket = hub
        .register(context(5), selectors.clone(), token.clone())
        .await
        .unwrap();
    let unrelated = hub
        .register(
            context(6),
            vec![VersionedSelector::new(
                RevocationSelector::Principal(PrincipalId::from_bytes([9; 16])),
                0,
            )],
            Cancellation::default(),
        )
        .await
        .unwrap();

    // Non-blocking revocation cancels matching socket & run immediately while
    // leaving unrelated leases intact.
    hub.revoke(
        context(7),
        member.clone(),
        1,
        RevocationReason::PermissionChanged,
    )
    .await
    .unwrap();
    assert!(token.is_cancelled());
    assert!(running.cancellation().is_cancelled());
    assert!(running.check().is_err());
    assert!(socket.check().is_err());
    assert!(unrelated.check().is_ok());
    drop(socket);

    // Stale observed_version=0 is rejected; fresh observed_version=1 is admitted.
    assert!(matches!(
        hub.register(context(9), selectors, Cancellation::default())
            .await,
        Err(PortError::Cancelled(_))
    ));
    let fresh = hub
        .register(
            context(10),
            vec![
                VersionedSelector::new(member, 1),
                VersionedSelector::new(RevocationSelector::Space(space), 0),
            ],
            Cancellation::default(),
        )
        .await
        .unwrap();
    assert!(fresh.check().is_ok());
}

#[tokio::test]
async fn authority_guard_enforces_revocation_and_credential_deadline() {
    let hub = RevocationHub::new_local();
    let selector = RevocationSelector::Principal(PrincipalId::from_bytes([1; 16]));
    let cancel = Cancellation::default();
    let lease = hub
        .register(
            context(1),
            vec![VersionedSelector::new(selector.clone(), 0)],
            cancel.clone(),
        )
        .await
        .unwrap();
    let now = std::time::Instant::now();
    let expired_guard = AuthorityGuard::new(cancel, Some(now), Arc::from(lease));
    assert!(matches!(
        expired_guard.check(),
        Err(PortError::DeadlineExceeded(_))
    ));

    let live_cancel = Cancellation::default();
    let live_lease = hub
        .register(
            context(2),
            vec![VersionedSelector::new(selector.clone(), 0)],
            live_cancel.clone(),
        )
        .await
        .unwrap();
    let live_guard = AuthorityGuard::new(
        live_cancel.clone(),
        Some(now + Duration::from_secs(10)),
        Arc::from(live_lease),
    );
    assert!(live_guard.check().is_ok());
    hub.revoke(context(3), selector, 1, RevocationReason::PermissionChanged)
        .await
        .unwrap();
    assert!(live_cancel.is_cancelled());
    assert!(matches!(live_guard.check(), Err(PortError::Cancelled(_))));
}

#[tokio::test]
async fn viewer_revocation_closes_only_that_viewer_without_draining_the_stream() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([1; 16]);
    let sender = caller(2, &space, AuthenticatedCredential::TrustedNone);
    let run = sender
        .for_agent_run(
            AgentRunId::from_bytes([3; 16]),
            space.clone(),
            ChatAudience::Shared,
            sender.spaces().clone(),
        )
        .unwrap();
    let running = hub
        .register_run(context(4), &run, None, Cancellation::default())
        .unwrap();
    let session = AuthSessionId::from_bytes([5; 16]);
    let reader = caller(6, &space, AuthenticatedCredential::Session(session.clone()));
    let token = Cancellation::default();
    let viewer = hub
        .register_viewer(context(7), &reader, &space, token.clone())
        .unwrap();
    let membership = RevocationSelector::Membership {
        space: space.clone(),
        principal: reader.principal().clone(),
    };
    hub.revoke(
        context(8),
        membership.clone(),
        1,
        RevocationReason::PermissionChanged,
    )
    .await
    .unwrap();
    assert!(token.is_cancelled());
    assert!(viewer.check().is_err());
    assert!(running.check().is_ok());
    drop(viewer);
    assert!(!hub.is_active(&membership));

    // A re-granted reader observes the post-revocation admission epoch = 1.
    let regranted = reader.with_space_versions(BTreeMap::from([(space.clone(), (1, 0))]));
    let viewer = hub
        .register_viewer(context(9), &regranted, &space, Cancellation::default())
        .unwrap();
    hub.revoke(
        context(10),
        RevocationSelector::Session(session),
        1,
        RevocationReason::Logout,
    )
    .await
    .unwrap();
    assert!(viewer.check().is_err());
    assert!(running.check().is_ok());
}

#[tokio::test]
async fn is_active_tracks_provider_call_lifetime() {
    let hub = RevocationHub::new_local();
    let call = RequestId::from_bytes([1; 16]);
    let selector = RevocationSelector::ProviderCall(call);
    assert!(!hub.is_active(&selector));
    let lease = hub
        .register(
            context(2),
            vec![VersionedSelector::terminal(selector.clone())],
            Cancellation::default(),
        )
        .await
        .unwrap();
    assert!(hub.is_active(&selector));
    drop(lease);
    assert!(!hub.is_active(&selector));
}

#[tokio::test]
async fn revoke_clears_sender_and_stale_version_replay_does_not_revoke_newer_work() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([1; 16]);
    let family = OAuthFamilyId::from_bytes([2; 16]);
    let authority = caller(
        3,
        &space,
        AuthenticatedCredential::OAuth {
            token: CredentialTokenId::parse("0123456789ab").unwrap(),
            grant: OAuthGrantId::from_bytes([4; 16]),
            family: Some(family.clone()),
        },
    );
    let key = PendingCredentialKey {
        scope: HistoryScope {
            space_id: space.clone(),
            incarnation: HistoryIncarnation::from_bytes([5; 16]),
        },
        thread: ChatThreadId::from_bytes([6; 16]),
        input: PendingInputId::from_bytes([7; 16]),
    };
    let command = CommandIdentity {
        scope: key.scope.clone(),
        actor: authority.principal().clone(),
        key: CommandKey::from_bytes([8; 16]),
        hash: ContentDigest::from_bytes([8; 32]),
    };
    let options = ChatRunOptions {
        role: Some("selected-role".into()),
        ..ChatRunOptions::default()
    };
    hub.register_pending(
        context(9),
        key.clone(),
        authority.clone(),
        &command,
        options.clone(),
    )
    .unwrap();
    let snapshot = hub.pending(&key).unwrap();
    assert_eq!(snapshot.options(), &options);
    let different = caller(3, &space, AuthenticatedCredential::TrustedNone);
    assert!(matches!(
        hub.register_pending(context(11), key.clone(), different, &command, options),
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));

    let selector = RevocationSelector::OAuthFamily(family);
    hub.revoke(context(12), selector.clone(), 1, RevocationReason::Logout)
        .await
        .unwrap();
    assert!(hub.pending(&key).is_none());
    assert!(snapshot.cancellation().is_cancelled());

    // Newer work with observed_version == 1 is NOT cancelled by a replay at version 1.
    let newer = hub
        .register(
            context(13),
            vec![VersionedSelector::new(selector.clone(), 1)],
            Cancellation::default(),
        )
        .await
        .unwrap();
    hub.revoke(context(12), selector, 1, RevocationReason::Logout)
        .await
        .unwrap();
    assert!(newer.check().is_ok());
    hub.close();
    assert!(newer.check().is_err());
}

#[tokio::test]
async fn every_selector_participates_in_exact_matching() {
    let principal = PrincipalId::from_bytes([1; 16]);
    let space = SpaceId::from_bytes([2; 16]);
    let selectors = [
        RevocationSelector::Principal(principal.clone()),
        RevocationSelector::Session(AuthSessionId::from_bytes([1; 16])),
        RevocationSelector::Credential(CredentialId::from_bytes([1; 16])),
        RevocationSelector::ProviderResource(ProviderResourceId::from_bytes([1; 16])),
        RevocationSelector::SearchEmbeddingDefault(space.clone()),
        RevocationSelector::ProviderCall(RequestId::from_bytes([1; 16])),
        RevocationSelector::Schedule(ScheduleId::from_bytes([1; 16])),
        RevocationSelector::ScheduledRun(AgentRunId::from_bytes([1; 16])),
        RevocationSelector::AgentRun {
            space: space.clone(),
            run: AgentRunId::from_bytes([1; 16]),
        },
        RevocationSelector::Grant(GrantId::from_bytes([1; 16])),
        RevocationSelector::OAuthGrant(OAuthGrantId::from_bytes([1; 16])),
        RevocationSelector::OAuthFamily(OAuthFamilyId::from_bytes([1; 16])),
        RevocationSelector::OAuthAccess(CredentialTokenId::parse("0123456789ab").unwrap()),
        RevocationSelector::Membership {
            space: space.clone(),
            principal,
        },
        RevocationSelector::Space(space),
    ];
    for (index, selector) in selectors.iter().enumerate() {
        let hub = RevocationHub::new_local();
        let mut sockets = Vec::new();
        for socket in &selectors {
            let token = Cancellation::default();
            let proof = hub
                .register(
                    context(1),
                    vec![VersionedSelector::new(socket.clone(), 0)],
                    token.clone(),
                )
                .await
                .unwrap();
            sockets.push((proof, token));
        }
        hub.revoke(
            context(2),
            selector.clone(),
            1,
            RevocationReason::PermissionChanged,
        )
        .await
        .unwrap();
        for (socket_index, (_, token)) in sockets.iter().enumerate() {
            assert_eq!(token.is_cancelled(), index == socket_index);
        }
    }
}

#[tokio::test]
async fn stop_and_drain_run_respects_caller_cancellation_and_zero_budget_without_cancelling_run() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x41; 16]);
    let run_id = AgentRunId::from_bytes([0x42; 16]);
    let auth = caller(2, &space, AuthenticatedCredential::TrustedNone);
    let run_auth = auth
        .for_agent_run(
            run_id.clone(),
            space.clone(),
            ChatAudience::Personal,
            auth.spaces().clone(),
        )
        .unwrap();
    let run_cancel = Cancellation::default();
    let running = hub
        .register_run(context(1), &run_auth, None, run_cancel.clone())
        .unwrap();

    // Foreign principal must NOT cancel or fence another user's private (non-Shared) run.
    let foreign = PrincipalId::from_bytes([0x99; 16]);
    let foreign_budget = CallBudget {
        request: RequestId::from_bytes([0x46; 16]),
        cancellation: Cancellation::default(),
        remaining: Duration::from_secs(5),
    };
    let foreign_res = hub
        .stop_and_drain_run(&space, &run_id, &foreign, &foreign_budget)
        .await
        .unwrap();
    assert!(
        foreign_res.is_none(),
        "foreign caller must not fence another user's private run"
    );
    assert!(
        !run_cancel.is_cancelled(),
        "foreign caller must not cancel another user's private run"
    );
    assert!(running.check().is_ok());

    // Unknown / absent run IDs must return Ok(None) WITHOUT poisoning
    // CancellationRegistry high-water marks for fabricated or remote runs.
    let unknown_run = AgentRunId::from_bytes([0xEE; 16]);
    let unknown_res = hub
        .stop_and_drain_run(&space, &unknown_run, &foreign, &foreign_budget)
        .await
        .unwrap();
    assert!(unknown_res.is_none());
    assert!(
        !hub.registry().is_revoked(
            &RevocationSelector::AgentRun {
                space: space.clone(),
                run: unknown_run,
            },
            0,
        ),
        "unknown run must not pollute CancellationRegistry high-water marks"
    );

    // Pre-cancelled caller must fail with Cancelled without touching the active run.
    let cancelled_token = Cancellation::default();
    cancelled_token.cancel();
    let cancelled_budget = CallBudget {
        request: RequestId::from_bytes([0x43; 16]),
        cancellation: cancelled_token,
        remaining: Duration::from_secs(5),
    };
    let err = hub
        .stop_and_drain_run(&space, &run_id, auth.principal(), &cancelled_budget)
        .await;
    assert!(matches!(err, Err(PortError::Cancelled(_))));
    assert!(
        !run_cancel.is_cancelled(),
        "pre-cancelled caller must not cancel active run"
    );
    assert!(running.check().is_ok());

    // Zero-budget caller must fail with DeadlineExceeded without touching the active run.
    let zero_budget = CallBudget {
        request: RequestId::from_bytes([0x44; 16]),
        cancellation: Cancellation::default(),
        remaining: Duration::ZERO,
    };
    let err = hub
        .stop_and_drain_run(&space, &run_id, auth.principal(), &zero_budget)
        .await;
    assert!(matches!(err, Err(PortError::DeadlineExceeded(_))));
    assert!(
        !run_cancel.is_cancelled(),
        "zero-budget caller must not cancel active run"
    );
    assert!(running.check().is_ok());

    // Short positive deadline when run does not drop must return DeadlineExceeded
    // (NOT panic on OperationalFailure::new!).
    let short_budget = CallBudget {
        request: RequestId::from_bytes([0x45; 16]),
        cancellation: Cancellation::default(),
        remaining: Duration::from_millis(15),
    };
    let err = hub
        .stop_and_drain_run(&space, &run_id, auth.principal(), &short_budget)
        .await;
    assert!(matches!(err, Err(PortError::DeadlineExceeded(_))));
    assert!(run_cancel.is_cancelled());
    drop(running);
}

#[tokio::test]
async fn thread_stream_pause_discards_unread_frames_and_pending_submitters_refcount() {
    use crate::chats::stream::{RunStream, StreamRead};
    use notarium_core::auth::BranchTaint;
    use notarium_core::ids::{
        ChatThreadId, HistoryIncarnation, PendingInputId, RevisionId, ThreadEntrySeq,
    };
    use notarium_core::model::HistoryScope;

    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x51; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x52; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x53; 16]);
    let run = AgentRunId::from_bytes([0x54; 16]);

    let buffer = Arc::new(RunStream::new(
        run,
        thread.clone(),
        ThreadEntrySeq::ZERO,
        RevisionId::from_bytes([0x50; 16]),
        notarium_core::ids::SpaceSeq::ZERO,
        BranchTaint::default(),
        hub.thread_redaction_signal(scope.clone(), thread.clone()),
    ));
    let mut sub = buffer.subscribe(None);
    buffer.begin_step(1).unwrap();
    buffer.text_delta(1, "secret before redaction").unwrap();
    // Pause and commit redaction via the shared RevocationHub.
    let guard = hub.begin_thread_redaction(&scope, &thread);
    drop(guard);
    match sub.next().await {
        StreamRead::Snapshot(snapshot) => {
            assert!(snapshot.redacted);
        }
        StreamRead::Delta(_) => {
            panic!("unread pre-redaction delta must be discarded")
        }
        StreamRead::Closed => panic!("expected redacted Snapshot, not Closed"),
    }

    // Ref-counted pending credentials survive rollback of one duplicate submitter.
    let key = PendingCredentialKey {
        scope: scope.clone(),
        thread,
        input: PendingInputId::from_bytes([0x55; 16]),
    };
    let auth = caller(
        0x56,
        &space,
        AuthenticatedCredential::Session(AuthSessionId::from_bytes([0x57; 16])),
    );
    let idemp = CommandIdentity {
        scope,
        actor: auth.principal().clone(),
        key: CommandKey::from_bytes([0x58; 16]),
        hash: ContentDigest::from_bytes([0x58; 32]),
    };
    let reg_a = hub
        .register_pending(
            context(1),
            key.clone(),
            auth.clone(),
            &idemp,
            crate::chats::ChatRunOptions::default(),
        )
        .unwrap();
    let reg_b = hub
        .register_pending(
            context(2),
            key.clone(),
            auth,
            &idemp,
            crate::chats::ChatRunOptions::default(),
        )
        .unwrap();
    hub.rollback_pending(reg_a);
    assert!(
        hub.pending(&key).is_some(),
        "rolling back one duplicate submitter must not erase the surviving submitter's pending credential"
    );
    hub.rollback_pending(reg_b);
    assert!(
        hub.pending(&key).is_none(),
        "rolling back the final submitter must clear the pending credential"
    );
}

#[tokio::test]
async fn concurrent_redactions_refcount_and_pause_streams_registered_mid_redaction() {
    use crate::chats::stream::{RunStream, StreamRead};
    use notarium_core::auth::BranchTaint;
    use notarium_core::ids::{ChatThreadId, HistoryIncarnation, RevisionId, ThreadEntrySeq};
    use notarium_core::model::HistoryScope;

    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x61; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x62; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x63; 16]);

    let buf1 = Arc::new(RunStream::new(
        AgentRunId::from_bytes([0x64; 16]),
        thread.clone(),
        ThreadEntrySeq::ZERO,
        RevisionId::from_bytes([0x60; 16]),
        notarium_core::ids::SpaceSeq::ZERO,
        BranchTaint::default(),
        hub.thread_redaction_signal(scope.clone(), thread.clone()),
    ));
    let mut sub1 = buf1.subscribe(None);
    buf1.begin_step(1).unwrap();
    buf1.text_delta(1, "pre-redaction frame").unwrap();

    // Two concurrent redactions on the same thread.
    let guard1 = hub.begin_thread_redaction(&scope, &thread);
    let mut guard2 = hub.begin_thread_redaction(&scope, &thread);

    // A second supervisor starts a run and subscribes to the thread redaction signal while guard1 is active.
    let buf2 = Arc::new(RunStream::new(
        AgentRunId::from_bytes([0x65; 16]),
        thread.clone(),
        ThreadEntrySeq::ZERO,
        RevisionId::from_bytes([0x60; 16]),
        notarium_core::ids::SpaceSeq::ZERO,
        BranchTaint::default(),
        hub.thread_redaction_signal(scope.clone(), thread.clone()),
    ));
    let mut sub2 = buf2.subscribe(None);
    buf2.begin_step(1).unwrap();
    buf2.text_delta(1, "mid-redaction frame").unwrap();

    // Second redaction hits RevisionConflict and keeps history; streams MUST stay paused
    // while guard1 is still held.
    guard2.keep_history();
    drop(guard2);
    assert!(
        tokio::time::timeout(Duration::from_millis(25), sub1.next())
            .await
            .is_err(),
        "first stream must remain paused while first redaction guard is still active"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(25), sub2.next())
            .await
            .is_err(),
        "mid-redaction stream must be paused while first redaction guard is still active"
    );

    // First redaction commits and drops guard1 with discard = true.
    drop(guard1);
    assert!(matches!(
        sub1.next().await,
        StreamRead::Snapshot(s) if s.redacted
    ));
    assert!(matches!(
        sub2.next().await,
        StreamRead::Snapshot(s) if s.redacted
    ));

    // Dropping a run lease and its stream cleans up the thread_redactions entry.
    let run3 = AgentRunId::from_bytes([0x66; 16]);
    let human = caller(
        0x67,
        &space,
        AuthenticatedCredential::Session(AuthSessionId::from_bytes([0x68; 16])),
    );
    let run_auth = human
        .for_agent_run(
            run3.clone(),
            space.clone(),
            notarium_core::auth::ChatAudience::Personal,
            human.spaces().clone(),
        )
        .unwrap();
    let thread2 = ChatThreadId::from_bytes([0x69; 16]);
    let lease = hub
        .register_run_with_sender(
            context(9),
            &run_auth,
            None,
            Cancellation::default(),
            Some((scope.clone(), thread2.clone())),
            None,
        )
        .unwrap();
    let buf3 = Arc::new(RunStream::new(
        run3,
        thread2.clone(),
        ThreadEntrySeq::ZERO,
        RevisionId::from_bytes([0x6A; 16]),
        notarium_core::ids::SpaceSeq::ZERO,
        BranchTaint::default(),
        hub.thread_redaction_signal(scope.clone(), thread2.clone()),
    ));
    drop(buf3);
    drop(lease);
    assert!(
        !hub.inner
            .lock()
            .thread_redactions
            .contains_key(&(scope, thread2)),
        "RunRevocationLease::drop must prune dead thread_redactions keys"
    );
}

#[tokio::test]
async fn run_lease_fails_closed_on_authority_lost_and_weak_subscribers_prune_on_hub_drop() {
    let registry = notarium_control::CancellationRegistry::new();
    let hub = RevocationHub::from_registry(registry.clone());
    let space = SpaceId::from_bytes([0x71; 16]);
    let human = caller(0x72, &space, AuthenticatedCredential::TrustedNone);
    let run = AgentRunId::from_bytes([0x73; 16]);
    let run_auth = human
        .for_agent_run(
            run,
            space.clone(),
            notarium_core::auth::ChatAudience::Personal,
            human.spaces().clone(),
        )
        .unwrap();
    let run_lease = hub
        .register_run_with_sender(
            context(10),
            &run_auth,
            None,
            Cancellation::default(),
            None,
            None,
        )
        .unwrap();
    assert!(run_lease.check().is_ok());
    registry.mark_authority_lost();
    assert!(
        matches!(run_lease.check(), Err(PortError::Unavailable(_))),
        "RunRevocationLease::check must fail closed when registry authority is lost"
    );
    registry.mark_authority_healthy();
    drop(run_lease);
    drop(hub);

    // Repeated ephemeral hub generations over one shared registry must drop
    // cleanly (no Arc cycle) and prune dead weak subscribers on revocation.
    let mut dropped_hubs = Vec::with_capacity(32);
    for _ in 0..32 {
        let ephemeral = RevocationHub::from_registry(registry.clone());
        let weak = Arc::downgrade(&ephemeral.inner);
        drop(ephemeral);
        assert!(
            weak.upgrade().is_none(),
            "RevocationHub::inner must drop immediately without an Arc cycle"
        );
        dropped_hubs.push(weak);
    }
    registry
        .revoke(
            context(11),
            RevocationSelector::Space(space),
            1,
            RevocationReason::PermissionChanged,
        )
        .await
        .unwrap();
    assert!(dropped_hubs.iter().all(|w| w.upgrade().is_none()));
}

#[tokio::test]
async fn run_lease_check_enforces_backing_leases_and_release_clears_is_run_live() {
    let registry = notarium_control::CancellationRegistry::new();
    let hub = RevocationHub::from_registry(registry.clone());
    let space = SpaceId::from_bytes([0x7A; 16]);
    let human = caller(0x7B, &space, AuthenticatedCredential::TrustedNone);
    let run = AgentRunId::from_bytes([0x7C; 16]);
    let run_auth = human
        .for_agent_run(
            run.clone(),
            space.clone(),
            notarium_core::auth::ChatAudience::Personal,
            human.spaces().clone(),
        )
        .unwrap();
    let run_cancel = Cancellation::default();
    let run_lease = hub
        .register_run(context(20), &run_auth, None, run_cancel.clone())
        .unwrap();
    assert!(hub.is_run_live(&space, &run));
    assert!(run_lease.check().is_ok());

    // Attach a backing lease whose cancellation token is independent from
    // `run_cancel`, proving `RunRevocationLease::check()` directly checks every
    // backing `RevocationLease` even while `run_cancel.is_cancelled() == false`.
    let provider = ProviderResourceId::from_bytes([0x7D; 16]);
    let independent_cancel = Cancellation::default();
    let provider_lease = registry
        .register(
            context(21),
            vec![VersionedSelector::new(
                RevocationSelector::ProviderResource(provider.clone()),
                0,
            )],
            independent_cancel,
        )
        .await
        .unwrap();
    {
        let mut inner = hub.inner.lock();
        inner
            .runs
            .get_mut(&run)
            .expect("registered run entry")
            .leases
            .push(Arc::from(provider_lease));
    }
    assert!(run_lease.check().is_ok());

    registry
        .revoke(
            context(22),
            RevocationSelector::ProviderResource(provider),
            1,
            RevocationReason::PermissionChanged,
        )
        .await
        .unwrap();
    assert!(
        !run_cancel.is_cancelled(),
        "setup: independent backing lease revocation must not cancel run_cancel"
    );
    assert!(
        run_lease.check().is_err(),
        "RunRevocationLease::check() must fail closed when any backing lease is revoked"
    );

    // Explicit `release()` must clear `is_run_live` immediately before drop.
    run_lease.release();
    assert!(
        !hub.is_run_live(&space, &run),
        "RunRevocationLease::release() must clear is_run_live immediately"
    );
    assert!(
        run_lease.check().is_err(),
        "released RunRevocationLease::check() must fail closed"
    );
    drop(run_lease);
}

#[test]
fn pending_stage_reconcile_and_watermark_protects_in_flight_unknown_and_handoff() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x81; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x82; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x83; 16]);
    let auth = caller(0x84, &space, AuthenticatedCredential::TrustedNone);
    let make_id = |b: u8| CommandIdentity {
        scope: scope.clone(),
        actor: auth.principal().clone(),
        key: CommandKey::from_bytes([b; 16]),
        hash: ContentDigest::from_bytes([b; 32]),
    };
    let make_key = |b: u8| PendingCredentialKey {
        scope: scope.clone(),
        thread: thread.clone(),
        input: PendingInputId::from_bytes([b; 16]),
    };

    // 1. Register 4 entries in each of the 4 stages:
    //    - in_flight (InFlight)
    //    - unknown (UnknownCommit)
    //    - queued_old (Queued { settled_seq <= watermark })
    //    - handoff (AppendedHandoff)
    let k_inflight = make_key(1);
    let _r_inflight = hub
        .register_pending(
            context(1),
            k_inflight.clone(),
            auth.clone(),
            &make_id(1),
            ChatRunOptions::default(),
        )
        .unwrap();

    let k_unknown = make_key(2);
    let r_unknown = hub
        .register_pending(
            context(2),
            k_unknown.clone(),
            auth.clone(),
            &make_id(2),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_unknown(r_unknown);

    let k_queued_old = make_key(3);
    let r_queued_old = hub
        .register_pending(
            context(3),
            k_queued_old.clone(),
            auth.clone(),
            &make_id(3),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_queued(r_queued_old);

    let k_handoff = make_key(4);
    let r_handoff = hub
        .register_pending(
            context(4),
            k_handoff.clone(),
            auth.clone(),
            &make_id(4),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_appended(r_handoff);

    // Snapshot watermark BEFORE registering/promoting a newer Queued entry.
    let watermark = hub.pending_watermark();

    let k_queued_new = make_key(5);
    let r_queued_new = hub
        .register_pending(
            context(5),
            k_queued_new.clone(),
            auth.clone(),
            &make_id(5),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_queued(r_queued_new);

    // Reconcile against an EMPTY live pending set at `watermark`:
    // ONLY `k_queued_old` (`Queued` with `settled_seq <= watermark`) may be retired!
    let live = BTreeSet::new();
    hub.reconcile_thread_pending(&scope, &thread, &live, watermark);
    assert!(
        hub.pending(&k_queued_old).is_none(),
        "Queued entry <= watermark absent from live rows must be retired"
    );
    assert!(
        hub.pending(&k_inflight).is_some(),
        "InFlight entry must survive reconcile_thread_pending"
    );
    assert!(
        hub.pending(&k_unknown).is_some(),
        "UnknownCommit entry must survive reconcile_thread_pending when absent"
    );
    assert!(
        hub.pending(&k_handoff).is_some(),
        "AppendedHandoff entry must survive reconcile_thread_pending"
    );
    assert!(
        hub.pending(&k_queued_new).is_some(),
        "Queued entry > watermark must survive reconcile_thread_pending"
    );
}

#[test]
fn pending_stage_settle_reclaimed_cleared_vs_changed() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x85; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x86; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x87; 16]);
    let auth = caller(0x88, &space, AuthenticatedCredential::TrustedNone);
    let make_id = |b: u8| CommandIdentity {
        scope: scope.clone(),
        actor: auth.principal().clone(),
        key: CommandKey::from_bytes([b; 16]),
        hash: ContentDigest::from_bytes([b; 32]),
    };
    let make_key = |b: u8| PendingCredentialKey {
        scope: scope.clone(),
        thread: thread.clone(),
        input: PendingInputId::from_bytes([b; 16]),
    };

    let k_explicit = make_key(10);
    let r_explicit = hub
        .register_pending(
            context(10),
            k_explicit.clone(),
            auth.clone(),
            &make_id(10),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_queued(r_explicit);

    let k_absent_cleared = make_key(11);
    let r_absent_cleared = hub
        .register_pending(
            context(11),
            k_absent_cleared.clone(),
            auth.clone(),
            &make_id(11),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_queued(r_absent_cleared);

    let k_handoff = make_key(12);
    let r_handoff = hub
        .register_pending(
            context(12),
            k_handoff.clone(),
            auth.clone(),
            &make_id(12),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_appended(r_handoff);

    let wm = hub.pending_watermark();

    // `Changed`: retires ONLY explicitly listed `cancelled_inputs`, NOT other Queued entries.
    hub.settle_reclaimed_pending(
        &scope,
        &thread,
        &ReclaimChatRunOutcome {
            outcome: FinishChatRunOutcome::Changed,
            cancelled_inputs: vec![k_explicit.input.clone()],
        },
        wm,
    );
    assert!(hub.pending(&k_explicit).is_none());
    assert!(
        hub.pending(&k_absent_cleared).is_some(),
        "Changed must NOT retire uncancelled Queued entries"
    );
    assert!(hub.pending(&k_handoff).is_some());

    // `Cleared` with empty `cancelled_inputs` (e.g. previously dismissed via lost ack):
    // retires `k_absent_cleared` (`Queued <= wm`), preserves `AppendedHandoff`.
    hub.settle_reclaimed_pending(
        &scope,
        &thread,
        &ReclaimChatRunOutcome {
            outcome: FinishChatRunOutcome::Cleared,
            cancelled_inputs: Vec::new(),
        },
        wm,
    );
    assert!(
        hub.pending(&k_absent_cleared).is_none(),
        "Cleared must retire Queued entries <= watermark even with empty cancelled_inputs"
    );
    assert!(
        hub.pending(&k_handoff).is_some(),
        "Cleared must preserve AppendedHandoff until handoff explicitly finishes"
    );
}

#[test]
fn pending_stage_unknown_commit_auto_promotes_on_observation_then_retires() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x89; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x8A; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x8B; 16]);
    let auth = caller(0x8C, &space, AuthenticatedCredential::TrustedNone);
    let id = CommandIdentity {
        scope: scope.clone(),
        actor: auth.principal().clone(),
        key: CommandKey::from_bytes([20; 16]),
        hash: ContentDigest::from_bytes([20; 32]),
    };
    let key = PendingCredentialKey {
        scope: scope.clone(),
        thread: thread.clone(),
        input: PendingInputId::from_bytes([20; 16]),
    };
    let reg = hub
        .register_pending(
            context(20),
            key.clone(),
            auth,
            &id,
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_unknown(reg);

    // Observing `key.input` in `list_pending_chat_inputs` promotes `UnknownCommit -> Queued`.
    let wm_before = hub.pending_watermark();
    let live_with_key = BTreeSet::from([key.input.clone()]);
    hub.reconcile_thread_pending(&scope, &thread, &live_with_key, wm_before);
    assert!(
        hub.pending(&key).is_some(),
        "live entry observed during promotion must remain present"
    );

    // Next snapshot after promotion sees `key.input` absent -> retires it cleanly!
    let wm_after = hub.pending_watermark();
    assert!(wm_after > wm_before);
    hub.reconcile_thread_pending(&scope, &thread, &BTreeSet::new(), wm_after);
    assert!(
        hub.pending(&key).is_none(),
        "promoted UnknownCommit entry must retire once absent from a later snapshot"
    );
}

#[test]
fn pending_stage_duplicate_submitter_rollback_preserves_live_entry() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x8D; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x8E; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x8F; 16]);
    let auth = caller(0x90, &space, AuthenticatedCredential::TrustedNone);
    let id = CommandIdentity {
        scope: scope.clone(),
        actor: auth.principal().clone(),
        key: CommandKey::from_bytes([30; 16]),
        hash: ContentDigest::from_bytes([30; 32]),
    };
    let key = PendingCredentialKey {
        scope: scope.clone(),
        thread: thread.clone(),
        input: PendingInputId::from_bytes([30; 16]),
    };
    let reg1 = hub
        .register_pending(
            context(30),
            key.clone(),
            auth.clone(),
            &id,
            ChatRunOptions::default(),
        )
        .unwrap();
    let reg2 = hub
        .register_pending(
            context(31),
            key.clone(),
            auth,
            &id,
            ChatRunOptions::default(),
        )
        .unwrap();

    // First submitter succeeds (`Queued`), second submitter fails and rolls back:
    // entry must NOT be deleted because stage is now `Queued` (not `InFlight`).
    hub.mark_pending_queued(reg1);
    hub.rollback_pending(reg2);
    assert!(
        hub.pending(&key).is_some(),
        "rollback of duplicate submitter after first submitter queued must preserve entry"
    );

    // Separate key: two InFlight submitters -> rolling back only the first preserves entry;
    // rolling back the second removes it.
    let key2 = PendingCredentialKey {
        scope,
        thread,
        input: PendingInputId::from_bytes([31; 16]),
    };
    let id2 = CommandIdentity {
        key: CommandKey::from_bytes([31; 16]),
        hash: ContentDigest::from_bytes([31; 32]),
        ..id
    };
    let auth2 = caller(0x90, &space, AuthenticatedCredential::TrustedNone);
    let a1 = hub
        .register_pending(
            context(32),
            key2.clone(),
            auth2.clone(),
            &id2,
            ChatRunOptions::default(),
        )
        .unwrap();
    let a2 = hub
        .register_pending(
            context(33),
            key2.clone(),
            auth2,
            &id2,
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.rollback_pending(a1);
    assert!(
        hub.pending(&key2).is_some(),
        "rollback while another submitter is still InFlight must preserve entry"
    );
    hub.rollback_pending(a2);
    assert!(
        hub.pending(&key2).is_none(),
        "rolling back final InFlight submitter must remove entry"
    );
}

#[test]
fn pending_stage_sweep_skips_in_flight_submitters_and_handoff() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x91; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x92; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x93; 16]);
    let auth = caller(0x94, &space, AuthenticatedCredential::TrustedNone);
    let make_id = |b: u8| CommandIdentity {
        scope: scope.clone(),
        actor: auth.principal().clone(),
        key: CommandKey::from_bytes([b; 16]),
        hash: ContentDigest::from_bytes([b; 32]),
    };
    let k_active = PendingCredentialKey {
        scope: scope.clone(),
        thread: thread.clone(),
        input: PendingInputId::from_bytes([40; 16]),
    };
    let _r_active = hub
        .register_pending(
            context(40),
            k_active.clone(),
            auth.clone(),
            &make_id(40),
            ChatRunOptions::default(),
        )
        .unwrap();
    let k_idle = PendingCredentialKey {
        scope: scope.clone(),
        thread: thread.clone(),
        input: PendingInputId::from_bytes([41; 16]),
    };
    let r_idle = hub
        .register_pending(
            context(41),
            k_idle.clone(),
            auth.clone(),
            &make_id(41),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_queued(r_idle);
    let k_handoff = PendingCredentialKey {
        scope: scope.clone(),
        thread,
        input: PendingInputId::from_bytes([42; 16]),
    };
    let r_handoff = hub
        .register_pending(
            context(42),
            k_handoff.clone(),
            auth.clone(),
            &make_id(42),
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_appended(r_handoff);
    let handoff_lock = hub.pending(&k_handoff).unwrap().handoff.clone();
    let _handoff_guard = handoff_lock.try_lock().unwrap();

    // Advance sweep clock past PENDING_CREDENTIAL_TTL: `k_idle` (`submitters == 0`,
    // `Queued`) expires, while `k_active` (`submitters == 1`) and `k_handoff`
    // (`AppendedHandoff` with live handoff lock) are protected.
    let future = Instant::now() + PENDING_CREDENTIAL_TTL + Duration::from_secs(1);
    {
        let mut state = hub.inner.lock();
        let expired = state.sweep_expired_pending(future);
        assert_eq!(expired.len(), 1);
    }
    assert!(
        hub.pending(&k_active).is_some(),
        "InFlight submitter (submitters > 0) must never be swept by TTL"
    );
    assert!(
        hub.pending(&k_handoff).is_some(),
        "AppendedHandoff with live handoff lock must never be swept by TTL"
    );
    assert!(
        hub.pending(&k_idle).is_none(),
        "settled Queued entry past TTL with no active thread must be swept"
    );
}

#[test]
fn finish_registered_pending_preserves_unknown_commit_stage() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x95; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x96; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x97; 16]);
    let auth = caller(0x98, &space, AuthenticatedCredential::TrustedNone);
    let id = CommandIdentity {
        scope: scope.clone(),
        actor: auth.principal().clone(),
        key: CommandKey::from_bytes([50; 16]),
        hash: ContentDigest::from_bytes([50; 32]),
    };
    let key = PendingCredentialKey {
        scope,
        thread,
        input: PendingInputId::from_bytes([50; 16]),
    };
    let r1 = hub
        .register_pending(
            context(50),
            key.clone(),
            auth.clone(),
            &id,
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_unknown(r1);
    assert!(hub.pending(&key).is_some());

    // A retry re-registers the same key and observes non-committing `Full`/`Changed`,
    // calling `finish_registered_pending`. Because attempt 1 is `UnknownCommit`,
    // the credential must remain retained until canonical reconciliation settles it.
    let r2 = hub
        .register_pending(
            context(51),
            key.clone(),
            auth,
            &id,
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.finish_registered_pending(r2);
    let retained = hub
        .pending(&key)
        .expect("UnknownCommit credential must survive retry finish_registered_pending");
    assert!(!retained.cancellation.is_cancelled());
}

#[test]
fn register_pending_rejects_taint_widening_and_authority_drift() {
    let hub = RevocationHub::new_local();
    let space = SpaceId::from_bytes([0x99; 16]);
    let extra_space = SpaceId::from_bytes([0x9A; 16]);
    let scope = HistoryScope {
        space_id: space.clone(),
        incarnation: HistoryIncarnation::from_bytes([0x9B; 16]),
    };
    let thread = ChatThreadId::from_bytes([0x9C; 16]);
    let owner_grant = || SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: None,
    };
    let clean_auth = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            PrincipalId::from_bytes([0x9D; 16]),
            GrantId::from_bytes([0x9E; 16]),
            BTreeMap::from([
                (space.clone(), owner_grant()),
                (extra_space.clone(), owner_grant()),
            ]),
            true,
        )
        .with_human_management(true)
        .with_credential(AuthenticatedCredential::TrustedNone),
    );
    let id = CommandIdentity {
        scope: scope.clone(),
        actor: clean_auth.principal().clone(),
        key: CommandKey::from_bytes([52; 16]),
        hash: ContentDigest::from_bytes([52; 32]),
    };
    let key = PendingCredentialKey {
        scope,
        thread,
        input: PendingInputId::from_bytes([52; 16]),
    };
    let r1 = hub
        .register_pending(
            context(52),
            key.clone(),
            clean_auth.clone(),
            &id,
            ChatRunOptions::default(),
        )
        .unwrap();
    hub.mark_pending_unknown(r1);

    // Retry with newly tainted auth must fail closed with `CrossSpaceTainted`.
    let tainted_auth = clean_auth.with_staged_taint();
    tainted_auth.taint().mark_external_read();
    let taint_err = hub
        .register_pending(
            context(53),
            key.clone(),
            tainted_auth,
            &id,
            ChatRunOptions::default(),
        )
        .err()
        .expect("tainted retry must not reuse clean pending credential");
    assert!(matches!(
        taint_err,
        PortError::Domain(DomainError::CrossSpaceTainted)
    ));

    // Retry with narrowed Space grants must fail closed with `IdempotencyKeyReused`.
    let narrowed_spaces = clean_auth
        .clone()
        .restrict_to_spaces(&BTreeSet::from([space.clone()]));
    let space_err = hub
        .register_pending(
            context(54),
            key.clone(),
            narrowed_spaces,
            &id,
            ChatRunOptions::default(),
        )
        .err()
        .expect("narrowed-space retry must not widen via prior pending credential");
    assert!(matches!(
        space_err,
        PortError::Domain(DomainError::IdempotencyKeyReused)
    ));

    // Retry with `human_management = false` must fail closed with `IdempotencyKeyReused`.
    let no_mgmt = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            clean_auth.principal().clone(),
            clean_auth.grant().clone(),
            clean_auth.spaces().clone(),
            true,
        )
        .with_human_management(false)
        .with_credential(AuthenticatedCredential::TrustedNone),
    );
    let mgmt_err = hub
        .register_pending(
            context(55),
            key.clone(),
            no_mgmt,
            &id,
            ChatRunOptions::default(),
        )
        .err()
        .expect("human_management mismatch must fail IdempotencyKeyReused");
    assert!(matches!(
        mgmt_err,
        PortError::Domain(DomainError::IdempotencyKeyReused)
    ));

    // Retry with `ability_write = false` must fail closed with `IdempotencyKeyReused`.
    let no_ability_write = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            clean_auth.principal().clone(),
            clean_auth.grant().clone(),
            clean_auth.spaces().clone(),
            false,
        )
        .with_human_management(true)
        .with_credential(AuthenticatedCredential::TrustedNone),
    );
    let ab_err = hub
        .register_pending(
            context(56),
            key,
            no_ability_write,
            &id,
            ChatRunOptions::default(),
        )
        .err()
        .expect("ability_write mismatch must fail IdempotencyKeyReused");
    assert!(matches!(
        ab_err,
        PortError::Domain(DomainError::IdempotencyKeyReused)
    ));
}
