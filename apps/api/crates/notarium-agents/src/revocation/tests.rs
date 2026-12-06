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
