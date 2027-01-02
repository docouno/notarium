#![forbid(unsafe_code)]

#[path = "../../notarium-collab/tests/support/mod.rs"]
mod collab_support;
#[allow(dead_code)]
#[path = "../../notarium-control/tests/support/mod.rs"]
mod control_support;

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use collab_support::{
    Client, StorageTestFixtures, close_code, create_note, note_head, pause_wal_admission,
};
use control_support::{Fixture, budget, command, empty, evidence};
use notarium_canonical::{
    CanonicalConfig, CanonicalRuntime, CanonicalStore, CollabRoomState, FenceCollabSession,
    S3BucketModePolicy, blobs::s3::admin_ensure_bucket,
};
use notarium_collab::{
    CollabConfig, CollabHub, CollabSessionAuth,
    wire::{LineageHello, PeerRole},
};
use notarium_control::service::{AuthenticationMode, ControlConfig, ControlService};
use notarium_core::{
    DomainError,
    auth::{SecretString, SpaceKind, SpaceLifecycle},
    epoch::DataRoot,
    error::PortError,
    ids::{CommandKey, ControlRevision, InstallationId, SpaceId},
    model::HistoryScope,
    ports::{
        AccountContext, AccountMutation, AuthEvidenceKind, BootstrapAccount, Cancellation,
        CreateSpace, IssuedSession, MaintenanceContext, PasswordLogin, ServiceAuthority,
        ServicePurpose, SessionRevocationPort, SpaceContext, SpaceLifecycleChange,
        control::RunLimits,
    },
};
use tokio::time::{Instant, timeout};

async fn session_auth(
    registry: &Arc<dyn SessionRevocationPort>,
    ctx: &SpaceContext,
) -> CollabSessionAuth {
    session_auth_until(registry, ctx, None).await
}

async fn session_auth_until(
    registry: &Arc<dyn SessionRevocationPort>,
    ctx: &SpaceContext,
    expires_at: Option<Instant>,
) -> CollabSessionAuth {
    let cancellation = Cancellation::default();
    let selectors = ctx
        .auth()
        .selectors_for_revocation([&ctx.scope().space_id])
        .unwrap();
    let lease = registry
        .register(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                budget: budget(),
            },
            selectors,
            cancellation.clone(),
        )
        .await
        .unwrap();
    CollabSessionAuth::new(lease, cancellation, expires_at)
}

async fn archive_space_with_open_room(
    control: &ControlService,
    store: &CanonicalStore,
    hub: &CollabHub,
    registry: &Arc<dyn SessionRevocationPort>,
    session: &IssuedSession,
) -> (HistoryScope, ControlRevision, Duration) {
    let account = || async {
        AccountContext::new(
            control
                .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
                .await
                .unwrap(),
            budget(),
        )
    };
    let principal = &session.account.id;
    let shared = control
        .create_space(
            account().await,
            AccountMutation {
                identity: command(principal, principal, 86, session.account.revision),
                input: CreateSpace {
                    id: SpaceId::from_bytes([86; 16]),
                    kind: SpaceKind::Shared,
                    name: "Collaboration fixture".to_owned(),
                },
            },
        )
        .await
        .unwrap()
        .value
        .history;
    let owner = control
        .admit_space_management(account().await, shared.clone())
        .await
        .unwrap();
    let seed = create_note(store, &owner, 86, "Open space.\n", None).await;
    let auth = session_auth(registry, &owner).await;
    let mut writer = Client::new(
        hub.connect(owner.clone(), seed.note.clone(), auth)
            .await
            .unwrap(),
        307,
    );
    writer.ready(LineageHello::Fresh).await;
    writer.sync().await;
    writer
        .send_update(&writer.append("Confirmed before closing. 🧾\n"))
        .await;
    writer.ack().await;

    // The control plane must also settle WAL whose room lost its owner.
    // Use a different Hub to leave a durable fenced row with no actor
    // registered in the archive operation's collaboration registry.
    let orphan_seed = create_note(store, &owner, 87, "Departed room.\n", None).await;
    let until_archive = Duration::from_secs(120);
    let mut departed_cfg = CollabConfig::default();
    departed_cfg.idle_checkpoint = until_archive;
    departed_cfg.periodic_checkpoint = until_archive;
    departed_cfg.idle_unload = until_archive;
    let departed_hub = CollabHub::new(store.clone(), departed_cfg).unwrap();
    let auth = session_auth(registry, &owner).await;
    let mut departed_writer = Client::new(
        departed_hub
            .connect(owner.clone(), orphan_seed.note.clone(), auth)
            .await
            .unwrap(),
        308,
    );
    departed_writer.ready(LineageHello::Fresh).await;
    departed_writer.sync().await;
    departed_writer
        .send_update(&departed_writer.append("Confirmed before fencing. 🧾\n"))
        .await;
    departed_writer.ack().await;
    let dirty = store
        .read_collab_session(None, &shared, &orphan_seed.note)
        .await
        .unwrap()
        .unwrap();
    assert!(dirty.session.carrier_dirty);
    assert_eq!(dirty.updates.len(), 1);
    let fenced = store
        .fence_collab_session(
            &budget(),
            FenceCollabSession {
                scope: shared.clone(),
                note: orphan_seed.note.clone(),
                owner_id: dirty.session.owner_id.unwrap(),
                expected_lease: dirty.session.lease_epoch,
                expected_lineage: dirty.session.lineage_epoch,
            },
        )
        .await
        .unwrap();
    assert_eq!(fenced.room_state, CollabRoomState::Fenced);
    assert!(fenced.carrier_dirty);
    drop((departed_hub, departed_writer));
    assert_eq!(
        hub.active_room_count(),
        2,
        "the personal room and active shared room remain"
    );

    let archived = control
        .change_space_lifecycle(
            owner,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([87; 16]),
                lifecycle: SpaceLifecycle::Archived,
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();
    assert_eq!(close_code(&mut writer.peer).await, 1008);
    assert_eq!(archived.value.space.lifecycle, SpaceLifecycle::Archived);
    for note in [&seed.note, &orphan_seed.note] {
        let settled = store
            .read_collab_session(None, &shared, note)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(settled.session.room_state, CollabRoomState::Closed);
        assert!(!settled.session.carrier_dirty);
        assert!(settled.updates.is_empty());
    }

    let owner = control
        .admit_space_management(account().await, shared.clone())
        .await
        .unwrap();
    let reactivated = control
        .change_space_lifecycle(
            owner,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([88; 16]),
                lifecycle: SpaceLifecycle::Active,
                expected: archived.revision,
            },
        )
        .await
        .unwrap();
    let owner_ctx =
        SpaceContext::new(account().await.auth().clone(), shared.clone(), budget()).unwrap();
    assert_eq!(
        note_head(store, &owner_ctx, &seed.note).await.1,
        "Open space.\nConfirmed before closing. 🧾\n",
    );
    assert_eq!(
        note_head(store, &owner_ctx, &orphan_seed.note).await.1,
        "Departed room.\nConfirmed before fencing. 🧾\n",
    );

    (shared, reactivated.revision, until_archive)
}

#[inline(never)]
async fn verify_archive_retry_after_delivered_at(
    control: &ControlService,
    store: &CanonicalStore,
    registry: &Arc<dyn SessionRevocationPort>,
    session: &IssuedSession,
    shared: HistoryScope,
    expected_revision: ControlRevision,
    until_archive: Duration,
) {
    let account = || async {
        AccountContext::new(
            control
                .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
                .await
                .unwrap(),
            budget(),
        )
    };
    let owner_ctx =
        SpaceContext::new(account().await.auth().clone(), shared.clone(), budget()).unwrap();

    // Retry of a pending Space archive whose `revocation_events.delivered_at`
    // was already stamped while an unsubscribed pod still held an active room
    // MUST still drive `CollabHub::revoke` on replay so newly fenced rooms are
    // settled before `catalog.change_lifecycle(..., Archived)`.
    let retry_seed = create_note(store, &owner_ctx, 204, "Retry archive.\n", None).await;
    let mut departed_cfg_2 = CollabConfig::default();
    departed_cfg_2.idle_checkpoint = until_archive;
    departed_cfg_2.periodic_checkpoint = until_archive;
    departed_cfg_2.idle_unload = until_archive;
    let departed_hub_2 = CollabHub::new(store.clone(), departed_cfg_2).unwrap();
    let retry_auth = session_auth(registry, &owner_ctx).await;
    let mut departed_writer_2 = Client::new(
        departed_hub_2
            .connect(owner_ctx.clone(), retry_seed.note.clone(), retry_auth)
            .await
            .unwrap(),
        309,
    );
    departed_writer_2.ready(LineageHello::Fresh).await;
    departed_writer_2.sync().await;
    departed_writer_2
        .send_update(&departed_writer_2.append("Recovered on archive retry.\n"))
        .await;
    departed_writer_2.ack().await;

    let archive_owner_1 = control
        .admit_space_management(account().await, shared.clone())
        .await
        .unwrap();
    let first_archive_err = control
        .change_space_lifecycle(
            archive_owner_1,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([89; 16]),
                lifecycle: SpaceLifecycle::Archived,
                expected: expected_revision,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(first_archive_err, PortError::Unavailable(_)),
        "archive attempt while unsubscribed pod still owns an active room must fail Unavailable (leaving Space in closing with delivered_at stamped), got {first_archive_err:?}"
    );
    let dirty_retry = store
        .read_collab_session(None, &shared, &retry_seed.note)
        .await
        .unwrap()
        .unwrap();
    store
        .fence_collab_session(
            &budget(),
            FenceCollabSession {
                scope: shared.clone(),
                note: retry_seed.note.clone(),
                owner_id: dirty_retry.session.owner_id.unwrap(),
                expected_lease: dirty_retry.session.lease_epoch,
                expected_lineage: dirty_retry.session.lineage_epoch,
            },
        )
        .await
        .unwrap();
    drop((departed_hub_2, departed_writer_2));

    let archive_owner_2 = control
        .admit_space_management(account().await, shared.clone())
        .await
        .unwrap();
    let archived_2 = control
        .change_space_lifecycle(
            archive_owner_2,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([89; 16]),
                lifecycle: SpaceLifecycle::Archived,
                expected: expected_revision,
            },
        )
        .await
        .expect("replaying pending archive after fencing remote room must settle it and complete archiving");
    assert_eq!(archived_2.value.space.lifecycle, SpaceLifecycle::Archived);
    let settled_retry = store
        .read_collab_session(None, &shared, &retry_seed.note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled_retry.session.room_state, CollabRoomState::Closed);
    let reactivate_owner = control
        .admit_space_management(account().await, shared.clone())
        .await
        .unwrap();
    control
        .change_space_lifecycle(
            reactivate_owner,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([90; 16]),
                lifecycle: SpaceLifecycle::Active,
                expected: archived_2.revision,
            },
        )
        .await
        .unwrap();
    let final_owner_ctx =
        SpaceContext::new(account().await.auth().clone(), shared, budget()).unwrap();
    assert_eq!(
        note_head(store, &final_owner_ctx, &retry_seed.note).await.1,
        "Retry archive.\nRecovered on archive retry.\n",
    );
}

async fn logout_with_open_collaboration_session(pg: bool) {
    let fixture = Fixture::new_with_kdf(pg, "collab_revocation").await;
    let storage = pg.then(StorageTestFixtures::load_required);
    let schema = storage.as_ref().map(StorageTestFixtures::fresh_pg_schema);
    let installation = InstallationId::from_bytes([1; 16]);
    let config = if let Some((storage, schema)) = storage.as_ref().zip(schema.as_deref()) {
        let s3 = storage.s3_config(
            storage.fresh_s3_bucket("collab-revoke"),
            S3BucketModePolicy::DetectFromBucket,
        );
        admin_ensure_bucket(&s3, Some("Enabled")).await.unwrap();
        storage.pg_s3_config(installation, schema, s3)
    } else {
        CanonicalConfig::local_default(installation, DataRoot::new(fixture.root.as_ref().unwrap()))
    };
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let settle_timer = Duration::from_secs(120);
    let mut hub_cfg = notarium_collab::CollabConfig::default();
    hub_cfg.idle_checkpoint = settle_timer;
    hub_cfg.periodic_checkpoint = settle_timer;
    hub_cfg.idle_unload = settle_timer;
    let hub = CollabHub::new(store.clone(), hub_cfg).unwrap();
    hub.register().unwrap();
    hub.subscribe_revocations(fixture.revoker.as_ref());
    let revocations: Arc<dyn SessionRevocationPort> = fixture.revoker.clone();
    let control = Arc::new(
        ControlService::open(
            fixture.store.clone(),
            Arc::new(store.clone()),
            revocations.clone(),
            fixture.clock.clone(),
            ControlConfig {
                authentication: AuthenticationMode::Password,
                resource_uri: "https://resource.example/".into(),
                max_auth_spaces: 100,
                schedule_limits: RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    );
    let password = || SecretString::new("fixture owner password".to_owned());
    let bootstrapped = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(password()),
            },
        )
        .await
        .unwrap();
    let active = bootstrapped.session.unwrap();
    let other = control
        .login(
            budget(),
            PasswordLogin {
                identifier: "owner".into(),
                password: password(),
            },
        )
        .await
        .unwrap();
    let scope = store
        .read_space(bootstrapped.account.personal_space.as_ref().unwrap())
        .await
        .unwrap()
        .scope;
    let writer = SpaceContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, active.token.expose()))
            .await
            .unwrap(),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let still_allowed = SpaceContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, other.token.expose()))
            .await
            .unwrap(),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let seed = create_note(&store, &writer, 19, "Seed.\n", None).await;
    let mut connected = Client::new(
        hub.connect(
            writer.clone(),
            seed.note.clone(),
            session_auth(&revocations, &writer).await,
        )
        .await
        .unwrap(),
        301,
    );
    let mut awaiting_hello = hub
        .connect(
            writer.clone(),
            seed.note.clone(),
            session_auth(&revocations, &writer).await,
        )
        .await
        .unwrap();
    let mut retained = Client::new(
        hub.connect(
            still_allowed.clone(),
            seed.note.clone(),
            session_auth(&revocations, &still_allowed).await,
        )
        .await
        .unwrap(),
        302,
    );
    assert_eq!(
        connected.ready(LineageHello::Fresh).await.role,
        PeerRole::Editor
    );
    connected.sync().await;
    retained.ready(LineageHello::Fresh).await;
    retained.sync().await;

    let draft = "Confirmed before logout 🧾\n";
    connected.send_update(&connected.append(draft)).await;
    connected.ack().await;
    let dirty = store
        .read_collab_session(None, &scope, &seed.note)
        .await
        .unwrap()
        .unwrap();
    assert!(dirty.session.carrier_dirty);
    assert_eq!(dirty.updates.len(), 1);
    assert_eq!(note_head(&store, &writer, &seed.note).await.1, "Seed.\n");

    let (posted, release_wal) = pause_wal_admission(&store);
    connected
        .send_update(&connected.append("Queued before logout, revoked before admission.\n"))
        .await;
    timeout(Duration::from_secs(5), posted)
        .await
        .unwrap()
        .unwrap();

    // Hold only post-commit notification. Reaching it proves that Control
    // can commit while the authorized writer's WAL still awaits settlement.
    let registry = &fixture.revoker;
    registry.gate.store(true, Ordering::SeqCst);
    let logout = tokio::spawn({
        let control = control.clone();
        let token = active.token.expose().to_owned();
        async move {
            control
                .logout(evidence(AuthEvidenceKind::Session, &token))
                .await
        }
    });
    timeout(Duration::from_secs(5), registry.entered.acquire())
        .await
        .expect("revocation cannot wait for a database operation under the session lease")
        .unwrap()
        .forget();
    assert!(matches!(
        control
            .resolve(evidence(AuthEvidenceKind::Session, active.token.expose()))
            .await,
        Err(PortError::Domain(DomainError::AuthenticationFailed))
    ));
    registry.release.add_permits(1);
    assert_eq!(close_code(&mut connected.peer).await, 1008);
    assert_eq!(close_code(&mut awaiting_hello).await, 1008);
    release_wal.send(()).unwrap();
    timeout(Duration::from_secs(5), logout)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    let expected = format!("Seed.\n{draft}");
    // Post-commit revocation must settle the room before `logout` returns, even
    // though local cancellation already closed the peer registrations.
    let saved = store
        .read_collab_session(None, &scope, &seed.note)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !saved.session.carrier_dirty && saved.updates.is_empty(),
        "room must already be settled when logout returns"
    );
    retained.sync().await;
    assert_eq!(retained.text(), expected);
    assert_eq!(
        note_head(&store, &still_allowed, &seed.note).await.1,
        expected
    );
    assert_eq!(hub.active_room_count(), 1);

    // An absolute deadline is enforced at the same queued writer boundary.
    // An unrelated authorization must continue reaching durable ACKs.
    let expires_at = Instant::now() + Duration::from_secs(2);
    let auth = session_auth_until(&revocations, &still_allowed, Some(expires_at)).await;
    let mut expiring = Client::new(
        hub.connect(still_allowed.clone(), seed.note.clone(), auth)
            .await
            .unwrap(),
        309,
    );
    expiring.ready(LineageHello::Fresh).await;
    expiring.sync().await;
    let (posted, release_wal) = pause_wal_admission(&store);
    expiring
        .send_update(&expiring.append("Queued before expiry, expired before admission.\n"))
        .await;
    timeout(Duration::from_secs(5), posted)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(close_code(&mut expiring.peer).await, 1008);
    release_wal.send(()).unwrap();
    let still_writable = "The remaining editor still writes. ✍\n";
    retained.send_update(&retained.append(still_writable)).await;
    assert_eq!(retained.ack().await.room_update_seq, 2);
    retained.sync().await;
    let expected = format!("{expected}{still_writable}");
    assert_eq!(retained.text(), expected);
    let saved = store
        .read_collab_session(None, &scope, &seed.note)
        .await
        .unwrap()
        .unwrap();
    // The permitted suffix may already be checkpointed while the room handles
    // expiry cleanup. In either case, there is at most one new accepted update.
    assert!(saved.updates.len() <= 1);

    registry.gate.store(false, Ordering::SeqCst);
    let (shared, reactivated_revision, until_archive) = Box::pin(archive_space_with_open_room(
        &control,
        &store,
        &hub,
        &revocations,
        &other,
    ))
    .await;
    Box::pin(verify_archive_retry_after_delivered_at(
        &control,
        &store,
        &revocations,
        &other,
        shared,
        reactivated_revision,
        until_archive,
    ))
    .await;
    retained.sync().await;
    assert_eq!(retained.text(), expected);
    assert_eq!(hub.active_room_count(), 1);

    drop((
        connected,
        awaiting_hello,
        retained,
        control,
        revocations,
        hub,
    ));
    runtime.shutdown().await.unwrap();
    fixture.close().await;
    if let Some((storage, schema)) = storage.as_ref().zip(schema.as_deref()) {
        storage.drop_pg_schema(schema).await;
    }
}

#[tokio::test]
async fn sqlite_logout_drains_admitted_session_leases_and_preserves_durable_edits() {
    logout_with_open_collaboration_session(false).await;
}

#[tokio::test]
async fn postgres_logout_drains_admitted_session_leases_and_preserves_durable_edits() {
    logout_with_open_collaboration_session(true).await;
}

#[tokio::test]
async fn sqlite_aborted_logout_after_commit_still_closes_open_collab_session() {
    let mut fixture = Fixture::new_with_kdf(false, "collab_revocation_aborted_logout").await;
    let installation = InstallationId::from_bytes([2; 16]);
    let config =
        CanonicalConfig::local_default(installation, DataRoot::new(fixture.root.as_ref().unwrap()));
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let settle_timer = Duration::from_secs(120);
    let mut hub_cfg = CollabConfig::default();
    hub_cfg.idle_checkpoint = settle_timer;
    hub_cfg.periodic_checkpoint = settle_timer;
    hub_cfg.idle_unload = settle_timer;
    let hub = CollabHub::new(store.clone(), hub_cfg).unwrap();
    hub.register().unwrap();
    hub.subscribe_revocations(fixture.revoker.as_ref());
    let revocations: Arc<dyn SessionRevocationPort> = fixture.revoker.clone();
    let control = Arc::new(
        ControlService::open(
            fixture.store.clone(),
            Arc::new(store.clone()),
            revocations.clone(),
            fixture.clock.clone(),
            ControlConfig {
                authentication: AuthenticationMode::Password,
                resource_uri: "https://resource.example/".into(),
                max_auth_spaces: 100,
                schedule_limits: RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    );
    let password = || SecretString::new("fixture owner password".to_owned());
    let bootstrapped = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(password()),
            },
        )
        .await
        .unwrap();
    let active = bootstrapped.session.unwrap();
    let other = control
        .login(
            budget(),
            PasswordLogin {
                identifier: "owner".into(),
                password: password(),
            },
        )
        .await
        .unwrap();
    let scope = store
        .read_space(bootstrapped.account.personal_space.as_ref().unwrap())
        .await
        .unwrap()
        .scope;
    let writer = SpaceContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, active.token.expose()))
            .await
            .unwrap(),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let still_allowed = SpaceContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, other.token.expose()))
            .await
            .unwrap(),
        scope.clone(),
        budget(),
    )
    .unwrap();
    let seed = create_note(&store, &writer, 29, "Seed.\n", None).await;
    let mut connected = Client::new(
        hub.connect(
            writer.clone(),
            seed.note.clone(),
            session_auth(&revocations, &writer).await,
        )
        .await
        .unwrap(),
        311,
    );
    let mut retained = Client::new(
        hub.connect(
            still_allowed.clone(),
            seed.note.clone(),
            session_auth(&revocations, &still_allowed).await,
        )
        .await
        .unwrap(),
        312,
    );
    connected.ready(LineageHello::Fresh).await;
    connected.sync().await;
    retained.ready(LineageHello::Fresh).await;
    retained.sync().await;

    // Gate delivery immediately after SQLite COMMIT, then ABORT/DROP the caller's
    // logout task before releasing the revoker. The detached outbox task must
    // still deliver the revocation, close the open collab session, and mark
    // `delivered_at` without a second logout or service restart.
    let registry = &fixture.revoker;
    registry.gate.store(true, Ordering::SeqCst);
    let logout = tokio::spawn({
        let control = control.clone();
        let token = active.token.expose().to_owned();
        async move {
            control
                .logout(evidence(AuthEvidenceKind::Session, &token))
                .await
        }
    });
    timeout(Duration::from_secs(5), registry.entered.acquire())
        .await
        .expect("revocation delivery must enter after SQLite COMMIT")
        .unwrap()
        .forget();
    // Confirm the logout SQL transaction already committed durably.
    assert!(matches!(
        control
            .resolve(evidence(AuthEvidenceKind::Session, active.token.expose()))
            .await,
        Err(PortError::Domain(DomainError::AuthenticationFailed))
    ));
    // Capture the exact pending revocation event ID before aborting the caller task.
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        1,
        "logout must have persisted exactly one undelivered revocation event"
    );
    let pending_event_id = fixture
        .observer
        .text("SELECT event_id FROM revocation_events WHERE delivered_at IS NULL LIMIT 1")
        .await;
    // Drop the caller future completely before revoker finishes and confirm cancellation!
    logout.abort();
    let join_err = logout
        .await
        .expect_err("aborted logout task must finish with JoinError::is_cancelled");
    assert!(
        join_err.is_cancelled(),
        "expected cancelled JoinError, got {join_err:?}"
    );

    // Unblock local revoker: detached delivery must close the open collab client
    // and stamp `delivered_at` on the exact same row (not delete it).
    registry.release.add_permits(1);
    assert_eq!(close_code(&mut connected.peer).await, 1008);

    // Wait for the detached task to stamp `delivered_at IS NOT NULL` on the exact event row.
    let marked = timeout(Duration::from_secs(5), async {
        loop {
            let delivered = match &mut fixture.observer {
                control_support::Observer::Sqlite(c) => sqlx::query_scalar::<_, Option<i64>>(
                    "SELECT delivered_at FROM revocation_events WHERE event_id = ?",
                )
                .bind(&pending_event_id)
                .fetch_optional(c)
                .await
                .unwrap(),
                control_support::Observer::Postgres(c) => sqlx::query_scalar::<_, Option<i64>>(
                    "SELECT delivered_at FROM revocation_events WHERE event_id = $1",
                )
                .bind(&pending_event_id)
                .fetch_optional(c)
                .await
                .unwrap(),
            };
            if matches!(delivered, Some(Some(_))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        marked.is_ok(),
        "detached SQLite revocation delivery must stamp delivered_at on event {pending_event_id} without deleting it"
    );
    // Exact retry of logout with the same session token must succeed cleanly.
    control
        .logout(evidence(AuthEvidenceKind::Session, active.token.expose()))
        .await
        .expect("idempotent retry of logout after detached delivery must succeed");

    // The remaining valid editor still writes and syncs normally.
    retained
        .send_update(&retained.append("After revoked peer closed.\n"))
        .await;
    assert_eq!(retained.ack().await.room_update_seq, 1);

    drop((connected, retained, control, revocations, hub));
    runtime.shutdown().await.unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_pruned_revocation_event_resumes_pending_archive_and_avoids_double_delivery() {
    use std::sync::atomic::AtomicUsize;

    use notarium_core::ports::{PortFuture, RevocationNotice, RevocationSubscriber};

    struct CountingSubscriber(Arc<AtomicUsize>);
    impl RevocationSubscriber for CountingSubscriber {
        fn on_revocation(
            &self,
            _ctx: MaintenanceContext,
            _notice: RevocationNotice,
        ) -> PortFuture<'_, ()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    let mut fixture = Fixture::new_with_kdf(false, "collab_revocation_pruned_archive").await;
    let installation = InstallationId::from_bytes([3; 16]);
    let config =
        CanonicalConfig::local_default(installation, DataRoot::new(fixture.root.as_ref().unwrap()));
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let settle_timer = Duration::from_secs(120);
    let mut hub_cfg = CollabConfig::default();
    hub_cfg.idle_checkpoint = settle_timer;
    hub_cfg.periodic_checkpoint = settle_timer;
    hub_cfg.idle_unload = settle_timer;
    let hub = CollabHub::new(store.clone(), hub_cfg.clone()).unwrap();
    hub.register().unwrap();
    hub.subscribe_revocations(fixture.revoker.as_ref());
    let deliveries = Arc::new(AtomicUsize::new(0));
    fixture
        .revoker
        .subscribe(Arc::new(CountingSubscriber(Arc::clone(&deliveries))));
    let revocations: Arc<dyn SessionRevocationPort> = fixture.revoker.clone();
    let open_control = || {
        let store = store.clone();
        let control_store = fixture.store.clone();
        let revocations = revocations.clone();
        let clock = fixture.clock.clone();
        async move {
            ControlService::open(
                control_store,
                Arc::new(store),
                revocations,
                clock,
                ControlConfig {
                    authentication: AuthenticationMode::Password,
                    resource_uri: "https://resource.example/".into(),
                    max_auth_spaces: 100,
                    schedule_limits: RunLimits::HARD_CEILING,
                },
                budget(),
            )
            .await
        }
    };
    let control = open_control().await.unwrap();
    let password = || SecretString::new("fixture owner password".to_owned());
    let bootstrapped = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(password()),
            },
        )
        .await
        .unwrap();
    let session = bootstrapped.session.unwrap();
    let account = || async {
        AccountContext::new(
            control
                .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
                .await
                .unwrap(),
            budget(),
        )
    };
    let shared = control
        .create_space(
            account().await,
            AccountMutation {
                identity: command(
                    &session.account.id,
                    &session.account.id,
                    91,
                    session.account.revision,
                ),
                input: CreateSpace {
                    id: SpaceId::from_bytes([91; 16]),
                    kind: SpaceKind::Shared,
                    name: "Pruned archive fixture".to_owned(),
                },
            },
        )
        .await
        .unwrap()
        .value
        .history;
    let owner_ctx =
        SpaceContext::new(account().await.auth().clone(), shared.clone(), budget()).unwrap();

    // 1. Create a live room on an unsubscribed pod so the initial archive
    //    commits `control_operations(pending)` and stamps `delivered_at`,
    //    then fails `Unavailable` on `catalog.change_lifecycle`.
    let seed = create_note(&store, &owner_ctx, 210, "Pruned base.\n", None).await;
    let departed_hub = CollabHub::new(store.clone(), hub_cfg.clone()).unwrap();
    let auth = session_auth(&revocations, &owner_ctx).await;
    let mut departed_writer = Client::new(
        departed_hub
            .connect(owner_ctx.clone(), seed.note.clone(), auth)
            .await
            .unwrap(),
        310,
    );
    departed_writer.ready(LineageHello::Fresh).await;
    departed_writer.sync().await;
    departed_writer
        .send_update(&departed_writer.append("Survived 7d cleanup.\n"))
        .await;
    departed_writer.ack().await;

    let manage_1 = control
        .admit_space_management(account().await, shared.clone())
        .await
        .unwrap();
    let err = control
        .change_space_lifecycle(
            manage_1,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([92; 16]),
                lifecycle: SpaceLifecycle::Archived,
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PortError::Unavailable(_)));

    // 2. Advance clock >7 days and run `cleanup_telemetry` so the delivered
    //    `revocation_events` row is pruned while `control_operations(pending)`
    //    and 30-day `control_commands` receipts remain.
    fixture
        .clock
        .0
        .fetch_add(8 * 24 * 60 * 60 * 1000, Ordering::SeqCst);
    let _cleaned = control
        .cleanup_telemetry(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                budget: budget(),
            },
            200,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM revocation_events")
            .await,
        0,
        "7-day telemetry cleanup must prune the delivered revocation_events row"
    );

    // Fence and drop the unsubscribed pod, then reopen ControlService:
    // `resume_pending_lifecycles` MUST succeed even though `revocation_events`
    // was pruned, redriving local `SpaceClosed` to settle the fenced room.
    let dirty = store
        .read_collab_session(None, &shared, &seed.note)
        .await
        .unwrap()
        .unwrap();
    store
        .fence_collab_session(
            &budget(),
            FenceCollabSession {
                scope: shared.clone(),
                note: seed.note.clone(),
                owner_id: dirty.session.owner_id.unwrap(),
                expected_lease: dirty.session.lease_epoch,
                expected_lineage: dirty.session.lineage_epoch,
            },
        )
        .await
        .unwrap();
    drop((departed_hub, departed_writer, control));

    let resumed = open_control().await.expect(
        "ControlService::open must resume pending archive after 7d revocation_events cleanup",
    );
    let settled = store
        .read_collab_session(None, &shared, &seed.note)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(settled.session.room_state, CollabRoomState::Closed);

    // Replaying the committed archive command (within its 30-day receipt window)
    // after 7-day `revocation_events` cleanup MUST also succeed cleanly.
    let replay_acct = AccountContext::new(
        resumed
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let manage_replay = resumed
        .admit_space_management(replay_acct, shared.clone())
        .await
        .unwrap();
    let replayed = resumed
        .change_space_lifecycle(
            manage_replay,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([92; 16]),
                lifecycle: SpaceLifecycle::Archived,
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .expect("idempotent replay of committed archive command after 7d revocation cleanup must succeed");
    assert_eq!(replayed.value.space.lifecycle, SpaceLifecycle::Archived);

    // Reactivate Space and confirm the recovered edit is durable.
    let reactivate_acct = AccountContext::new(
        resumed
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let manage_reactivate = resumed
        .admit_space_management(reactivate_acct, shared.clone())
        .await
        .unwrap();
    let reactivated = resumed
        .change_space_lifecycle(
            manage_reactivate,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([93; 16]),
                lifecycle: SpaceLifecycle::Active,
                expected: ControlRevision::new(1).unwrap(),
            },
        )
        .await
        .unwrap();
    assert_eq!(reactivated.value.space.lifecycle, SpaceLifecycle::Active);
    let owner_ctx_2 = SpaceContext::new(
        resumed
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await
            .unwrap(),
        shared.clone(),
        budget(),
    )
    .unwrap();
    assert_eq!(
        note_head(&store, &owner_ctx_2, &seed.note).await.1,
        "Pruned base.\nSurvived 7d cleanup.\n"
    );

    // 3. When a pending archive replays with `revocation_events.delivered_at IS NULL`,
    //    `finish_lifecycle` must deliver `SpaceClosed` exactly ONCE (no double delivery).
    let seed_2 = create_note(&store, &owner_ctx_2, 211, "Single delivery.\n", None).await;
    let departed_hub_2 = CollabHub::new(store.clone(), hub_cfg).unwrap();
    let auth_2 = session_auth(&revocations, &owner_ctx_2).await;
    let mut departed_writer_2 = Client::new(
        departed_hub_2
            .connect(owner_ctx_2.clone(), seed_2.note.clone(), auth_2)
            .await
            .unwrap(),
        311,
    );
    departed_writer_2.ready(LineageHello::Fresh).await;
    departed_writer_2.sync().await;
    departed_writer_2
        .send_update(&departed_writer_2.append("Once.\n"))
        .await;
    departed_writer_2.ack().await;

    let acct_2 = AccountContext::new(
        resumed
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let manage_2 = resumed
        .admit_space_management(acct_2, shared.clone())
        .await
        .unwrap();
    let err_2 = resumed
        .change_space_lifecycle(
            manage_2,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([94; 16]),
                lifecycle: SpaceLifecycle::Archived,
                expected: reactivated.revision,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err_2, PortError::Unavailable(_)));
    let dirty_2 = store
        .read_collab_session(None, &shared, &seed_2.note)
        .await
        .unwrap()
        .unwrap();
    store
        .fence_collab_session(
            &budget(),
            FenceCollabSession {
                scope: shared.clone(),
                note: seed_2.note.clone(),
                owner_id: dirty_2.session.owner_id.unwrap(),
                expected_lease: dirty_2.session.lease_epoch,
                expected_lineage: dirty_2.session.lineage_epoch,
            },
        )
        .await
        .unwrap();
    drop((departed_hub_2, departed_writer_2));

    // Simulate a crash before `delivered_at` was stamped on the pending archive event.
    fixture
        .observer
        .execute(
            "UPDATE revocation_events SET delivered_at = NULL WHERE authority_version = (SELECT MAX(authority_version) FROM revocation_events)",
        )
        .await;
    deliveries.store(0, Ordering::SeqCst);
    let acct_3 = AccountContext::new(
        resumed
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let manage_3 = resumed
        .admit_space_management(acct_3, shared.clone())
        .await
        .unwrap();
    let archived_2 = resumed
        .change_space_lifecycle(
            manage_3,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([94; 16]),
                lifecycle: SpaceLifecycle::Archived,
                expected: reactivated.revision,
            },
        )
        .await
        .expect("replaying pending archive with delivered_at IS NULL must settle and archive");
    assert_eq!(archived_2.value.space.lifecycle, SpaceLifecycle::Archived);
    assert_eq!(
        deliveries.load(Ordering::SeqCst),
        1,
        "finish_lifecycle must deliver SpaceClosed exactly once when flush_event delivered it"
    );

    // 4. Advance clock >7 days AFTER `create_space` (now Day 16) and `archived_2`
    //    (now Day 8 post-commit), run `cleanup_telemetry`, and verify both
    //    committed `control_operations` rows survive for the full 30-day
    //    `control_commands` replay window so replays of both `create_space`
    //    and `change_space_lifecycle` succeed.
    fixture
        .clock
        .0
        .fetch_add(8 * 24 * 60 * 60 * 1000, Ordering::SeqCst);
    let _ = resumed
        .cleanup_telemetry(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                budget: budget(),
            },
            200,
        )
        .await
        .unwrap();
    let replay_create_acct = AccountContext::new(
        resumed
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let replayed_create = resumed
        .create_space(
            replay_create_acct,
            AccountMutation {
                identity: command(
                    &session.account.id,
                    &session.account.id,
                    91,
                    session.account.revision,
                ),
                input: CreateSpace {
                    id: SpaceId::from_bytes([91; 16]),
                    kind: SpaceKind::Shared,
                    name: "Pruned archive fixture".to_owned(),
                },
            },
        )
        .await
        .expect("replaying create_space after >7d cleanup within 30d window must succeed");
    assert_eq!(replayed_create.value.history, shared);
    let replay_arch_acct = AccountContext::new(
        resumed
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let manage_replay_arch = resumed
        .admit_space_management(replay_arch_acct, shared.clone())
        .await
        .unwrap();
    let replayed_arch_2 = resumed
        .change_space_lifecycle(
            manage_replay_arch,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([94; 16]),
                lifecycle: SpaceLifecycle::Archived,
                expected: reactivated.revision,
            },
        )
        .await
        .expect("replaying committed archive after >7d cleanup within 30d window must succeed");
    assert_eq!(
        replayed_arch_2.value.space.lifecycle,
        SpaceLifecycle::Archived
    );

    // 5. Pending `control_operations` row (`command_key = request_...`) must keep
    //    its referencing `control_commands` receipt (`command_key = cmd_...`) alive
    //    past 30 days, and once committed past 30 days both rows must prune cleanly.
    let pending_op_id = fixture
        .observer
        .text("SELECT operation_id FROM control_operations WHERE kind = 'lifecycle' ORDER BY updated_at DESC LIMIT 1")
        .await;
    let control_support::Observer::Sqlite(obs_conn) = &mut fixture.observer else {
        unreachable!("sqlite test")
    };
    sqlx::query("UPDATE control_operations SET state = 'pending' WHERE operation_id = ?")
        .bind(&pending_op_id)
        .execute(&mut *obs_conn)
        .await
        .unwrap();
    fixture
        .clock
        .0
        .fetch_add(31 * 24 * 60 * 60 * 1000, Ordering::SeqCst);
    let _ = resumed
        .cleanup_telemetry(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                budget: budget(),
            },
            200,
        )
        .await
        .unwrap();
    let live_cmd_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM control_commands WHERE operation_id = ?")
            .bind(&pending_op_id)
            .fetch_one(&mut *obs_conn)
            .await
            .unwrap();
    assert_eq!(
        live_cmd_count, 1,
        "expired control_commands receipt must survive while its referenced control_operations row is pending"
    );
    sqlx::query(
        "UPDATE control_operations SET state = 'committed', updated_at = 1000 WHERE operation_id = ?",
    )
    .bind(&pending_op_id)
    .execute(&mut *obs_conn)
    .await
    .unwrap();
    let _ = resumed
        .cleanup_telemetry(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                budget: budget(),
            },
            200,
        )
        .await
        .unwrap();
    let pruned_cmd_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM control_commands WHERE operation_id = ?")
            .bind(&pending_op_id)
            .fetch_one(&mut *obs_conn)
            .await
            .unwrap();
    assert_eq!(
        pruned_cmd_count, 0,
        "expired control_commands receipt must prune once its operation commits"
    );
    let pruned_op_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM control_operations WHERE operation_id = ?")
            .bind(&pending_op_id)
            .fetch_one(&mut *obs_conn)
            .await
            .unwrap();
    assert_eq!(
        pruned_op_count, 0,
        "committed control_operations row older than 30d must prune once its control_commands receipt is gone"
    );

    drop((resumed, revocations, hub));
    runtime.shutdown().await.unwrap();
    fixture.close().await;
}

#[test]
fn collab_backup_sqlite_verifier_child() {
    if std::env::var_os("NOTARIUM_SQLITE_VERIFIER_CHILD").is_some() {
        notarium_jobs::run_sqlite_verifier().unwrap();
    }
}

#[tokio::test]
async fn restored_room_replays_valid_yrs_wal_after_checkpoint() {
    use notarium_control::{
        backup::{BackupConfig, ControlBackup},
        keyring::FreshLocalInitializer,
        store::ControlStore,
    };
    use notarium_core::epoch::{EpochClassification, EpochReason, StorageEpochState};
    use notarium_core::ports::EmptyRootAuthorization;
    use notarium_jobs::{
        ArchiveInput, BackupOptions, RestoreKeyring, RestoreTarget, run_backup, run_restore,
    };
    use yrs::{Doc, ReadTxn, StateVector, Text, Transact};

    let scratch = collab_support::TempDataRoot::new("collab-backup");
    let root = DataRoot::new(scratch.data_root().root().join("source"));
    std::fs::create_dir_all(root.root().join("v1")).unwrap();
    let install = InstallationId::from_bytes([41; 16]);
    let control = ControlStore::sqlite(&root).await.unwrap();
    let keyring = FreshLocalInitializer::initialize(
        control.clone(),
        root.clone(),
        EmptyRootAuthorization::from_classification(
            install.clone(),
            EpochClassification {
                state: StorageEpochState::EmptyRoot,
                reason: EpochReason::ConfirmedEmpty,
            },
        )
        .unwrap(),
        budget(),
    )
    .await
    .unwrap();
    rusqlite::Connection::open(root.control())
        .unwrap()
        .execute("UPDATE v1_storage_epoch SET state='ready'", [])
        .unwrap();
    let source = ControlBackup::new(
        control.clone(),
        keyring,
        root.clone(),
        BackupConfig::default(),
    )
    .unwrap();
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        install.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let scope = collab_support::test_scope();
    collab_support::create_space(&store, &scope).await;
    let ctx = collab_support::owner_context(&scope);
    let note = create_note(&store, &ctx, 42, "Checkpoint.\n", None).await;

    let doc = Doc::new();
    let body = doc.get_or_insert_text("body");
    body.insert(&mut doc.transact_mut(), 0, "Checkpoint.\n");
    let checkpoint = doc
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    let update = {
        let mut tx = doc.transact_mut();
        let end = body.len(&tx);
        body.insert(&mut tx, end, "Uncovered WAL.\n");
        tx.encode_update_v1()
    };
    let opened = store
        .open_collab_session(
            &budget(),
            notarium_canonical::OpenCollabSession {
                scope: scope.clone(),
                note: note.note.clone(),
                owner_id: "source-room".into(),
                expected_carrier_rev: note.revision.clone(),
                expected_lease: None,
                expected_lineage: None,
                initial_yrs_snapshot: Some(checkpoint),
                allow_fenced_recovery: false,
            },
        )
        .await
        .unwrap();
    store
        .append_collab_update(
            &budget(),
            notarium_canonical::AppendCollabUpdate {
                scope: scope.clone(),
                note: note.note.clone(),
                owner_id: "source-room".into(),
                expected_lease: opened.lease_epoch,
                expected_lineage: opened.lineage_epoch,
                update_seq: 1,
                update_bytes: update,
            },
        )
        .await
        .unwrap();

    let authority = |purpose| MaintenanceContext {
        authority: ServiceAuthority::admit(purpose),
        budget: budget(),
    };
    let archive = scratch.data_root().root().join("room.zip");
    let mut options = BackupOptions::default();
    options.sqlite_verifier = options.sqlite_verifier.with_command(
        std::env::current_exe().unwrap(),
        vec![
            "--exact".into(),
            "collab_backup_sqlite_verifier_child".into(),
            "--nocapture".into(),
        ],
    );
    run_backup(
        authority(ServicePurpose::Backup),
        &store,
        &source,
        &archive,
        options.clone(),
    )
    .await
    .unwrap();
    let target = DataRoot::new(scratch.data_root().root().join("target"));
    let restored = run_restore(
        authority(ServicePurpose::Restore),
        ArchiveInput::new(std::fs::File::open(archive).unwrap()).unwrap(),
        RestoreTarget::Local {
            root: target.clone(),
            keyring: RestoreKeyring::External(root.keyring()),
        },
        options,
    )
    .await;
    if !cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "redox"
    )) {
        assert!(matches!(restored,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::UnsupportedContainer
        ));
        assert!(!target.root().exists());
        runtime.shutdown().await.unwrap();
        control.close().await;
        return;
    }
    let restored = restored.unwrap();
    let (restored_store, restored_runtime) =
        CanonicalRuntime::open(CanonicalConfig::local_default(install, target))
            .await
            .unwrap();
    let restored_scope = &restored.histories[0].scope;
    let hub = CollabHub::new(restored_store.clone(), CollabConfig::default()).unwrap();
    assert_eq!(
        hub.recover_fenced_rooms(&authority(ServicePurpose::CollabRecovery), restored_scope)
            .await
            .unwrap(),
        1
    );
    let now = note_head(
        &restored_store,
        &collab_support::owner_context(restored_scope),
        &note.note,
    )
    .await;
    assert_eq!(now.1, "Checkpoint.\nUncovered WAL.\n");
    hub.shutdown(&budget()).await.unwrap();
    restored_runtime.shutdown().await.unwrap();
    runtime.shutdown().await.unwrap();
    control.close().await;
}
