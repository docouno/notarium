#[allow(dead_code)]
mod support;

use notarium_control::{
    CancellationRegistry, revocation::spawn_pg_revocation_listener_with_fallback,
    service::AuthenticationMode,
};
use notarium_core::{
    auth::SecretString,
    error::PortError,
    ids::RequestId,
    ports::{
        AuthEvidenceKind, BootstrapAccount, Cancellation, MaintenanceContext, RevocationSelector,
        ServiceAuthority, ServicePurpose, SessionRevocationPort, VersionedSelector,
    },
};
use sqlx::{Connection, postgres::PgPoolOptions};
use std::{path::PathBuf, time::Duration};
use support::*;

async fn connect_listener_pool(database: &str) -> sqlx::PgPool {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../.artifacts/control-db-fixture/active.json");
    let descriptor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).expect("run with database fixture")).unwrap();
    let socket = PathBuf::from(descriptor["socket"].as_str().unwrap());
    let options = sqlx::postgres::PgConnectOptions::new()
        .socket(&socket)
        .username("postgres")
        .database(database);
    PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap()
}

fn maintenance_ctx(seed: u8) -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
        budget: notarium_core::ports::CallBudget {
            request: RequestId::from_bytes([seed; 16]),
            remaining: Duration::from_secs(5),
            cancellation: Cancellation::default(),
        },
    }
}

async fn wait_for<F, Fut>(timeout: Duration, mut pred: F, label: &str)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {label}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn postgres_revocation_listener_notifies_fails_closed_and_catches_up() {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let fixture = Fixture::new(true, "pg_revocation_listener").await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let boot = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "listener_owner".into(),
                email: Some("listener@example.test".into()),
                display_name: "Listener Owner".into(),
                password: Some(SecretString::new("listener-fixture-password".into())),
            },
        )
        .await
        .unwrap();
    let owner = boot.account.id.clone();
    let session = boot.session.unwrap();
    let auth = control
        .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
        .await
        .unwrap();
    let session_id = match auth.credential() {
        Some(notarium_core::auth::AuthenticatedCredential::Session(id)) => id.clone(),
        other => panic!("expected session credential, got {other:?}"),
    };

    let listener_pool = connect_listener_pool("auth_pg_revocation_listener").await;
    let secondary = CancellationRegistry::new();
    let shutdown = Cancellation::default();
    // Use a 1-hour fallback interval so step 2 proves live PostgreSQL `LISTEN/NOTIFY`
    // propagation independently of periodic outbox polling (which cannot fire within 5s).
    let handle = spawn_pg_revocation_listener_with_fallback(
        listener_pool.clone(),
        secondary.clone(),
        shutdown.clone(),
        Duration::from_secs(3600),
    );

    // 1. Startup fails closed synchronously before LISTEN attaches and initial
    //    catch-up completes: authority is lost and register_sync rejects admissions.
    let selector = RevocationSelector::Session(session_id.clone());
    assert!(
        secondary.is_authority_lost(),
        "listener must mark registry authority lost synchronously at startup"
    );
    assert!(
        matches!(
            secondary.register_sync(
                &maintenance_ctx(0),
                vec![VersionedSelector::new(selector.clone(), 0)],
                Cancellation::default(),
            ),
            Err(PortError::Unavailable(_))
        ),
        "new admissions must fail closed with Unavailable while startup catch-up is pending"
    );
    wait_for(
        Duration::from_secs(5),
        || async { !secondary.is_authority_lost() },
        "initial listener health",
    )
    .await;

    // 2. Live LISTEN/NOTIFY propagation cancels an active lease on the secondary pod.
    let live_cancel = Cancellation::default();
    let _live_lease = secondary
        .register(
            maintenance_ctx(1),
            vec![VersionedSelector::new(selector.clone(), 0)],
            live_cancel.clone(),
        )
        .await
        .unwrap();
    assert!(!live_cancel.is_cancelled());

    control
        .logout(evidence(AuthEvidenceKind::Session, session.token.expose()))
        .await
        .unwrap();

    wait_for(
        Duration::from_secs(5),
        || async { live_cancel.is_cancelled() },
        "live pg_notify revocation delivery",
    )
    .await;

    // 3. Killing the PostgreSQL LISTEN backend must immediately fail closed,
    //    cancel active leases on UNRELATED never-revoked selectors (proving
    //    disconnect-driven `mark_authority_lost`, not post-reconnect `poll_pg_events`),
    //    and record a listener failure.
    let principal_selector = RevocationSelector::Principal(owner.clone());
    let unrelated_selector =
        RevocationSelector::Principal(notarium_core::ids::PrincipalId::from_bytes([0xee; 16]));
    let drop_cancel = Cancellation::default();
    let _drop_lease = secondary
        .register(
            maintenance_ctx(2),
            vec![VersionedSelector::new(unrelated_selector, 0)],
            drop_cancel.clone(),
        )
        .await
        .unwrap();

    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../.artifacts/control-db-fixture/active.json");
    let descriptor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    let socket = PathBuf::from(descriptor["socket"].as_str().unwrap());
    let mut killer = sqlx::PgConnection::connect_with(
        &sqlx::postgres::PgConnectOptions::new()
            .socket(&socket)
            .username("postgres")
            .database("auth_pg_revocation_listener"),
    )
    .await
    .unwrap();

    let listener_pids: Vec<i32> = sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity
         WHERE datname = current_database()
           AND pid <> pg_backend_pid()
           AND query ILIKE '%LISTEN%'",
    )
    .fetch_all(&mut killer)
    .await
    .unwrap();
    assert!(
        !listener_pids.is_empty(),
        "expected an active LISTEN backend for pg_revocation_listener"
    );

    // Terminate the listener backend AND commit a durable revocation event
    // while disconnected (using a monotonic authority version bump for `owner`),
    // so reconnect catch-up via `poll_pg_events` must deliver it BEFORE
    // re-enabling admissions.
    let missed_event_id = notarium_core::ids::RequestId::from_bytes([0xab; 16]).to_string();
    let selector_json = serde_json::json!({
        "version": 1,
        "selector": principal_selector,
    })
    .to_string();
    let reason_str =
        serde_json::to_value(notarium_core::ports::RevocationReason::PermissionChanged)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    // Phase A: prove terminating the LISTEN backend on an UNLOCKED `revocation_events`
    // table immediately cancels leases and increments `listener_failures()` independently
    // of any fallback-poll lock timeout, then recovers cleanly.
    for pid in &listener_pids {
        sqlx::query("SELECT pg_terminate_backend($1)")
            .bind(pid)
            .execute(&mut killer)
            .await
            .unwrap();
    }
    wait_for(
        Duration::from_secs(5),
        || async { drop_cancel.is_cancelled() && secondary.listener_failures() >= 1 },
        "fail-closed cancellation after pg_terminate_backend on unlocked table",
    )
    .await;
    wait_for(
        Duration::from_secs(10),
        || async { !secondary.is_authority_lost() },
        "listener recovery after unlocked LISTEN backend termination",
    )
    .await;

    // Phase B: now test blocked reconnect catch-up deterministically. Register a new lease,
    // locate the reconnected LISTEN backend, hold ACCESS EXCLUSIVE on `revocation_events`,
    // terminate LISTEN, confirm catch-up is actively blocked on the lock via `pg_locks`,
    // verify admissions stay closed, then insert the missed version-5 event and COMMIT.
    let drop_cancel_2 = Cancellation::default();
    let _drop_lease_2 = secondary
        .register(
            maintenance_ctx(20),
            vec![VersionedSelector::new(
                RevocationSelector::Principal(notarium_core::ids::PrincipalId::from_bytes(
                    [0xed; 16],
                )),
                0,
            )],
            drop_cancel_2.clone(),
        )
        .await
        .unwrap();
    let listener_pids_2: Vec<i32> = sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity
         WHERE datname = current_database()
           AND pid <> pg_backend_pid()
           AND query ILIKE '%LISTEN%'",
    )
    .fetch_all(&mut killer)
    .await
    .unwrap();
    assert!(
        !listener_pids_2.is_empty(),
        "expected a reconnected LISTEN backend for phase B"
    );

    let mut locker = sqlx::PgConnection::connect_with(
        &sqlx::postgres::PgConnectOptions::new()
            .socket(&socket)
            .username("postgres")
            .database("auth_pg_revocation_listener"),
    )
    .await
    .unwrap();
    sqlx::query("BEGIN").execute(&mut locker).await.unwrap();
    sqlx::query("LOCK TABLE v1_control.revocation_events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut locker)
        .await
        .unwrap();

    for pid in &listener_pids_2 {
        sqlx::query("SELECT pg_terminate_backend($1)")
            .bind(pid)
            .execute(&mut killer)
            .await
            .unwrap();
    }

    wait_for(
        Duration::from_secs(5),
        || async { drop_cancel_2.is_cancelled() && secondary.listener_failures() >= 2 },
        "fail-closed cancellation after phase B pg_terminate_backend",
    )
    .await;

    // Confirm reconnect catch-up has actually entered and blocked on our table lock
    // via `pg_locks` before verifying admissions stay closed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l
             JOIN pg_class c ON c.oid = l.relation
             WHERE c.relname = 'revocation_events' AND NOT l.granted",
        )
        .fetch_one(&mut killer)
        .await
        .unwrap();
        if blocked >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for reconnect catch-up to block on locked revocation_events"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        secondary.is_authority_lost(),
        "admissions must stay closed while reconnect catch-up is blocked on revocation_events"
    );
    let gated_cancel = Cancellation::default();
    let gated_reg = secondary
        .register(
            maintenance_ctx(21),
            vec![VersionedSelector::new(principal_selector.clone(), 5)],
            gated_cancel.clone(),
        )
        .await;
    assert!(
        matches!(gated_reg, Err(PortError::Unavailable(_))),
        "register must fail closed with Unavailable while catch-up is blocked: {:?}",
        gated_reg.err()
    );

    // Insert the missed version-5 event under the same lock and release via COMMIT
    // (without NOTIFY) so catch-up MUST observe version 5 BEFORE opening admissions.
    sqlx::query(
        "INSERT INTO v1_control.revocation_events
         (event_id, selector, reason, authority_version, committed_at, delivered_at, attempts)
         VALUES ($1, $2, $3, 5, $4, NULL, 0)",
    )
    .bind(missed_event_id)
    .bind(&selector_json)
    .bind(&reason_str)
    .bind(now_ms)
    .execute(&mut locker)
    .await
    .unwrap();
    sqlx::query("COMMIT").execute(&mut locker).await.unwrap();
    drop(locker);

    // 4. After reconnect + catch-up restores health, registering with an older
    //    authority version (< 5) must be cancelled immediately because catch-up
    //    applied the missed event BEFORE reopening admissions, while version 5 succeeds.
    wait_for(
        Duration::from_secs(10),
        || async { !secondary.is_authority_lost() },
        "listener reconnect and catch-up recovery",
    )
    .await;

    let stale_cancel = Cancellation::default();
    let stale_reg = secondary
        .register(
            maintenance_ctx(3),
            vec![VersionedSelector::new(principal_selector.clone(), 4)],
            stale_cancel.clone(),
        )
        .await;
    assert!(
        matches!(stale_reg, Err(PortError::Cancelled(_))) && stale_cancel.is_cancelled(),
        "stale pre-catchup version must be rejected after reconnect catch-up: {:?}",
        stale_reg.err()
    );

    let fresh_cancel = Cancellation::default();
    let fresh_lease = secondary
        .register(
            maintenance_ctx(4),
            vec![VersionedSelector::new(principal_selector, 5)],
            fresh_cancel.clone(),
        )
        .await
        .expect("current version after catch-up must be admitted");
    assert!(!fresh_cancel.is_cancelled());
    drop(fresh_lease);

    // 5. Clean shutdown fails closed via AuthorityLossGuard on task exit without panicking.
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("listener task must exit promptly on shutdown")
        .expect("listener task must not panic on clean shutdown");
    assert!(
        secondary.is_authority_lost(),
        "exited listener must leave registry fail-closed"
    );

    killer.close().await.unwrap();
    listener_pool.close().await;
    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn postgres_revocation_listener_works_on_single_connection_pool_and_exits_on_close() {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let fixture = Fixture::new(true, "pg_revocation_listener_single").await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let boot = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "listener_1conn_owner".into(),
                email: Some("listener1conn@example.test".into()),
                display_name: "Listener 1-Conn Owner".into(),
                password: Some(SecretString::new("listener-1conn-password".into())),
            },
        )
        .await
        .unwrap();
    let session = boot.session.unwrap();
    let auth = control
        .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
        .await
        .unwrap();
    let session_id = match auth.credential() {
        Some(notarium_core::auth::AuthenticatedCredential::Session(id)) => id.clone(),
        other => panic!("expected session credential, got {other:?}"),
    };

    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../../.artifacts/control-db-fixture/active.json");
    let descriptor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).expect("run with database fixture")).unwrap();
    let socket = PathBuf::from(descriptor["socket"].as_str().unwrap());
    let options = sqlx::postgres::PgConnectOptions::new()
        .socket(&socket)
        .username("postgres")
        .database("auth_pg_revocation_listener_single");
    let single_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();

    let secondary = CancellationRegistry::new();
    let shutdown = Cancellation::default();
    let handle = spawn_pg_revocation_listener_with_fallback(
        single_pool.clone(),
        secondary.clone(),
        shutdown.clone(),
        Duration::MAX,
    );

    wait_for(
        Duration::from_secs(5),
        || async { !secondary.is_authority_lost() },
        "1-conn listener initial health",
    )
    .await;

    // Listener must own its dedicated attempt pool and never starve the caller's 1-conn pool.
    let ping: i32 = tokio::time::timeout(
        Duration::from_secs(2),
        sqlx::query_scalar("SELECT 1").fetch_one(&single_pool),
    )
    .await
    .expect("1-conn pool must not be starved by revocation listener")
    .unwrap();
    assert_eq!(ping, 1);

    // Live LISTEN/NOTIFY fires cancellation even when fallback interval is Duration::MAX.
    let cancel = Cancellation::default();
    let _lease = secondary
        .register(
            maintenance_ctx(11),
            vec![VersionedSelector::new(
                RevocationSelector::Session(session_id.clone()),
                0,
            )],
            cancel.clone(),
        )
        .await
        .expect("register active session on healthy 1-conn listener");
    control
        .logout(evidence(AuthEvidenceKind::Session, session.token.expose()))
        .await
        .unwrap();
    wait_for(
        Duration::from_secs(5),
        || async { cancel.is_cancelled() },
        "1-conn live LISTEN/NOTIFY cancellation",
    )
    .await;

    // Closing the caller's pool must prompt the listener to exit cleanly and mark authority lost
    // even while fallback_interval == Duration::MAX.
    single_pool.close().await;
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("listener must exit promptly when pool closes")
        .expect("listener task must not panic on pool close");
    assert!(
        secondary.is_authority_lost(),
        "listener exit on pool close must leave registry fail-closed"
    );

    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn postgres_revocation_listener_rejects_legacy_event_ids_and_zero_version_even_when_seen() {
    use notarium_control::REVOCATION_PG_CHANNEL;

    let _serial = AUTH_TEST_LOCK.lock().await;
    let fixture = Fixture::new(true, "pg_revocation_listener_reject_legacy").await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let boot = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "legacy_reject_owner".into(),
                email: Some("legacyreject@example.test".into()),
                display_name: "Legacy Reject Owner".into(),
                password: Some(SecretString::new("legacy-reject-password".into())),
            },
        )
        .await
        .unwrap();
    let principal_selector = RevocationSelector::Principal(boot.account.id.clone());
    let pool = connect_listener_pool("auth_pg_revocation_listener_reject_legacy").await;

    // 1. Live NOTIFY with legacy 12-char, legacy 16-hex event_id, authority_version = 0
    //    (with a valid v1 RequestId), missing/wrong schema version, or legacy selector ID
    //    must fail closed and increment listener_failures.
    let valid_v1_event_id = RequestId::from_bytes([0x01; 16]).to_string();
    let legacy_cred_selector = RevocationSelector::Credential(
        notarium_core::ids::CredentialId::parse("abcdefghijkl").unwrap(),
    );
    for (label, payload) in [
        (
            "legacy 12-char NOTIFY",
            serde_json::json!({
                "version": 1,
                "event_id": "abcdefghijkl",
                "selector": &principal_selector,
                "authority_version": 1u64,
                "reason": "permission_changed",
            }),
        ),
        (
            "legacy 16-hex NOTIFY",
            serde_json::json!({
                "version": 1,
                "event_id": "0123456789abcdef",
                "selector": &principal_selector,
                "authority_version": 1u64,
                "reason": "permission_changed",
            }),
        ),
        (
            "authority_version=0 NOTIFY with valid v1 event_id",
            serde_json::json!({
                "version": 1,
                "event_id": &valid_v1_event_id,
                "selector": &principal_selector,
                "authority_version": 0u64,
                "reason": "permission_changed",
            }),
        ),
        (
            "unsupported schema version=2 NOTIFY",
            serde_json::json!({
                "version": 2,
                "event_id": &valid_v1_event_id,
                "selector": &principal_selector,
                "authority_version": 1u64,
                "reason": "permission_changed",
            }),
        ),
        (
            "missing schema version NOTIFY",
            serde_json::json!({
                "event_id": &valid_v1_event_id,
                "selector": &principal_selector,
                "authority_version": 1u64,
                "reason": "permission_changed",
            }),
        ),
        (
            "legacy CredentialId selector NOTIFY",
            serde_json::json!({
                "version": 1,
                "event_id": &valid_v1_event_id,
                "selector": &legacy_cred_selector,
                "authority_version": 1u64,
                "reason": "credential_removed",
            }),
        ),
    ] {
        let secondary = CancellationRegistry::new();
        let shutdown = Cancellation::default();
        let handle = spawn_pg_revocation_listener_with_fallback(
            pool.clone(),
            secondary.clone(),
            shutdown.clone(),
            Duration::from_secs(3600),
        );
        wait_for(
            Duration::from_secs(5),
            || async { !secondary.is_authority_lost() },
            &format!("{label} initial health"),
        )
        .await;
        let payload = payload.to_string();
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(REVOCATION_PG_CHANNEL)
            .bind(&payload)
            .execute(&pool)
            .await
            .unwrap();
        wait_for(
            Duration::from_secs(5),
            || async { secondary.listener_failures() >= 1 },
            &format!("{label} must record listener failure"),
        )
        .await;
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
    }

    // 1b. Positive control: valid v1 CredentialId with `credential_removed`
    //     must be accepted and cancel a registered listener without incrementing
    //     `listener_failures`, while direct `register_sync`/`revoke` on a legacy
    //     CredentialId must fail closed with `InvalidId`.
    {
        let valid_cred_selector = RevocationSelector::Credential(
            notarium_core::ids::CredentialId::from_bytes([0x42; 16]),
        );
        let secondary = CancellationRegistry::new();
        let legacy_reg_err = secondary.register_sync(
            &maintenance_ctx(88),
            vec![VersionedSelector {
                selector: legacy_cred_selector.clone(),
                observed_version: 0,
            }],
            Cancellation::default(),
        );
        assert!(
            matches!(
                legacy_reg_err,
                Err(PortError::Domain(notarium_core::DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == notarium_core::error::ValidationReason::InvalidId
            ),
            "register_sync must reject legacy CredentialId with InvalidId"
        );
        let legacy_rev_err = secondary
            .revoke(
                maintenance_ctx(89),
                legacy_cred_selector.clone(),
                1,
                notarium_core::ports::RevocationReason::CredentialRemoved,
            )
            .await
            .expect_err("revoke must reject legacy CredentialId with InvalidId");
        assert!(
            matches!(
                legacy_rev_err,
                PortError::Domain(notarium_core::DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == notarium_core::error::ValidationReason::InvalidId
            ),
            "expected InvalidId on legacy revoke, got {legacy_rev_err:?}"
        );

        let cred_cancel = Cancellation::default();
        let _cred_lease = secondary
            .register_sync(
                &maintenance_ctx(90),
                vec![VersionedSelector {
                    selector: valid_cred_selector.clone(),
                    observed_version: 0,
                }],
                cred_cancel.clone(),
            )
            .unwrap();
        let shutdown = Cancellation::default();
        let handle = spawn_pg_revocation_listener_with_fallback(
            pool.clone(),
            secondary.clone(),
            shutdown.clone(),
            Duration::from_secs(3600),
        );
        wait_for(
            Duration::from_secs(5),
            || async { !secondary.is_authority_lost() },
            "v1 CredentialId positive control initial health",
        )
        .await;
        let payload = serde_json::json!({
            "version": 1,
            "event_id": RequestId::from_bytes([0x43; 16]).to_string(),
            "selector": &valid_cred_selector,
            "authority_version": 1u64,
            "reason": "credential_removed",
        })
        .to_string();
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(REVOCATION_PG_CHANNEL)
            .bind(&payload)
            .execute(&pool)
            .await
            .unwrap();
        wait_for(
            Duration::from_secs(5),
            || async { cred_cancel.is_cancelled() },
            "valid v1 CredentialId credential_removed NOTIFY must cancel lease",
        )
        .await;
        assert_eq!(
            secondary.listener_failures(),
            0,
            "valid v1 CredentialId credential_removed NOTIFY must not increment listener_failures"
        );
        shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .unwrap()
            .unwrap();
    }

    // 2. poll_pg_events must reject legacy event_id rows and MUST validate BEFORE
    //    checking `seen_events.contains(&event_id)` (mutating an already-seen row's
    //    authority_version to 0 inside the overlap window must still fail closed).
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let selector_json = serde_json::json!({
        "version": 1,
        "selector": principal_selector,
    })
    .to_string();
    let seen_v1_id = RequestId::from_bytes([0x44; 16]).to_string();
    sqlx::query(
        "INSERT INTO v1_control.revocation_events
         (event_id, selector, reason, authority_version, committed_at, delivered_at, attempts)
         VALUES ($1, $2, 'permission_changed', 2, $3, NULL, 0)",
    )
    .bind(&seen_v1_id)
    .bind(&selector_json)
    .bind(now_ms)
    .execute(&pool)
    .await
    .unwrap();

    let secondary = CancellationRegistry::new();
    let shutdown = Cancellation::default();
    // Fast 100ms fallback poll so poll_pg_events re-scans the overlap window promptly.
    let handle = spawn_pg_revocation_listener_with_fallback(
        pool.clone(),
        secondary.clone(),
        shutdown.clone(),
        Duration::from_millis(100),
    );
    wait_for(
        Duration::from_secs(5),
        || async { !secondary.is_authority_lost() },
        "poll_pg_events initial catch-up with valid v1 event",
    )
    .await;
    assert_eq!(secondary.listener_failures(), 0);

    // Corrupt the ALREADY-SEEN event_id row to authority_version = 0 while it stays
    // inside PG_FALLBACK_OVERLAP_MS; poll_pg_events must validate BEFORE seen_events dedup!
    sqlx::query(
        "UPDATE v1_control.revocation_events SET authority_version = 0 WHERE event_id = $1",
    )
    .bind(&seen_v1_id)
    .execute(&pool)
    .await
    .unwrap();
    wait_for(
        Duration::from_secs(5),
        || async { secondary.listener_failures() >= 1 && secondary.is_authority_lost() },
        "mutated already-seen row with authority_version=0 must fail closed in poll_pg_events",
    )
    .await;
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .unwrap()
        .unwrap();

    // Also verify a legacy 12-char event_id row fails closed in poll_pg_events.
    sqlx::query("DELETE FROM v1_control.revocation_events")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO v1_control.revocation_events
         (event_id, selector, reason, authority_version, committed_at, delivered_at, attempts)
         VALUES ('abcdefghijkl', $1, 'permission_changed', 3, $2, NULL, 0)",
    )
    .bind(&selector_json)
    .bind(now_ms)
    .execute(&pool)
    .await
    .unwrap();
    let secondary2 = CancellationRegistry::new();
    let shutdown2 = Cancellation::default();
    let handle2 = spawn_pg_revocation_listener_with_fallback(
        pool.clone(),
        secondary2.clone(),
        shutdown2.clone(),
        Duration::from_millis(100),
    );
    wait_for(
        Duration::from_secs(5),
        || async { secondary2.listener_failures() >= 1 && secondary2.is_authority_lost() },
        "legacy 12-char event_id row must fail closed in poll_pg_events",
    )
    .await;
    shutdown2.cancel();
    tokio::time::timeout(Duration::from_secs(5), handle2)
        .await
        .unwrap()
        .unwrap();

    pool.close().await;
    drop(control);
    fixture.close().await;
}
