mod support;
use notarium_control::service::AuthenticationMode;
use notarium_core::{
    DomainError,
    auth::*,
    classes::{AbilityKind, DocClass},
    error::{CommitEffect, Diagnostic, PortError, ValidationReason},
    ids::*,
    model::*,
    ports::{control::*, *},
};
use std::sync::atomic::Ordering;
use support::*;

fn secret(value: &str) -> SecretString {
    SecretString::new(value.into())
}
fn denied<T: std::fmt::Debug>(result: Result<T, PortError>) {
    assert!(
        matches!(
            result,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "{result:?}"
    );
}
fn unknown<T: std::fmt::Debug>(result: Result<T, PortError>) {
    match result {
        Err(PortError::Unavailable(failure)) => assert_eq!(failure.effect(), CommitEffect::Unknown),
        other => panic!("expected unknown commit, got {other:?}"),
    }
}
async fn account_context(
    service: &notarium_control::service::ControlService,
    token: &str,
) -> AccountContext {
    AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, token))
            .await
            .unwrap(),
        budget(),
    )
}

#[tokio::test]
async fn postgres_archive_effect_rechecks_both_sessions_before_notify_arrives() {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(true, "archive_revocation").await;
    let worker = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = worker
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "operator".into(),
                email: None,
                display_name: "Operator".into(),
                password: Some(secret("initial password")),
            },
        )
        .await
        .unwrap();
    let owner = bootstrap.session.unwrap();
    let reader = worker
        .login(
            budget(),
            PasswordLogin {
                identifier: "operator".into(),
                password: secret("initial password"),
            },
        )
        .await
        .unwrap();
    let personal = bootstrap.account.personal_space.unwrap();
    let history = fixture.catalog.entries.lock().unwrap()[&personal]
        .2
        .history
        .clone();
    let origin = account_context(&worker, owner.token.expose()).await;
    let caller = account_context(&worker, reader.token.expose()).await;
    let origin = JobDelegation::capture(origin.auth(), &history).unwrap();
    let caller = JobDelegation::capture(caller.auth(), &history).unwrap();
    let RegisteredArchiveReaders {
        lease: read_lease, ..
    } = worker
        .register_archive_readers(budget(), &caller, &origin)
        .await
        .unwrap();
    let (_, job_lease) = worker
        .register_archive_job(budget(), &origin)
        .await
        .unwrap();
    let (_, unaffected) = worker
        .register_archive_job(budget(), &caller)
        .await
        .unwrap();
    read_lease.revalidate_archive().await.unwrap();
    job_lease.revalidate_archive().await.unwrap();

    // Another pod commits logout. The worker's registry has no PG listener.
    fixture.revoker = Default::default();
    let other = fixture.service(AuthenticationMode::Password).await.unwrap();
    other
        .logout(evidence(AuthEvidenceKind::Session, owner.token.expose()))
        .await
        .unwrap();
    for lease in [read_lease, job_lease.into()] {
        lease.check().expect("local revocation has not arrived");
        denied(lease.revalidate_archive().await);
    }
    unaffected.revalidate_archive().await.unwrap();
    fixture
        .observer
        .execute("UPDATE space_admission SET admission_epoch=admission_epoch+1")
        .await;
    denied(unaffected.revalidate_archive().await);
    fixture.close().await;
}

#[tokio::test]
async fn postgres_archive_registration_reads_committed_under_repeatable_read_default() {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(true, "archive_read_committed").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "rr-operator".into(),
                email: None,
                display_name: "RR Operator".into(),
                password: Some(secret("initial password")),
            },
        )
        .await
        .unwrap();
    let session = bootstrap.session.unwrap();
    let personal = bootstrap.account.personal_space.unwrap();
    let history = fixture.catalog.entries.lock().unwrap()[&personal]
        .2
        .history
        .clone();
    let account = account_context(&service, session.token.expose()).await;
    let delegation = JobDelegation::capture(account.auth(), &history).unwrap();
    drop(service);

    // Force new connections to default to REPEATABLE READ and reopen ControlStore.
    fixture.set_postgres_default_repeatable_read().await;
    let rr_service = fixture.service(AuthenticationMode::Password).await.unwrap();

    // Block register_archive_readers on its first statement (pg_advisory_xact_lock_shared).
    // Under bare BEGIN + REPEATABLE READ, that statement would freeze the snapshot
    // before the concurrent session revocation commits.
    let Observer::Postgres(observer) = &mut fixture.observer else {
        unreachable!()
    };
    let blocker_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *observer)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(0x4e54_4354_524c_i64)
        .execute(&mut *observer)
        .await
        .unwrap();
    let reg = tokio::spawn({
        let delegation = delegation.clone();
        async move {
            rr_service
                .register_archive_readers(budget(), &delegation, &delegation)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)))",
            )
            .bind(blocker_pid)
            .fetch_one(&mut *observer)
            .await
            .unwrap();
            if blocked {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("register_archive_readers must block on the advisory fence before revoking");
    sqlx::query("UPDATE v1_control.sessions SET revoked_at = 1")
        .execute(&mut *observer)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(0x4e54_4354_524c_i64)
        .execute(&mut *observer)
        .await
        .unwrap();

    denied(reg.await.unwrap());
    fixture.close().await;
}

async fn verify_archive_lease_caller_cancellation_classification(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let fixture = Fixture::new(
        pg,
        if pg {
            "archive_caller_cancel_pg"
        } else {
            "archive_caller_cancel_sqlite"
        },
    )
    .await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "cancel-operator".into(),
                email: None,
                display_name: "Cancel Operator".into(),
                password: Some(secret("initial password")),
            },
        )
        .await
        .unwrap();
    let session = bootstrap.session.unwrap();
    let personal = bootstrap.account.personal_space.unwrap();
    let history = fixture.catalog.entries.lock().unwrap()[&personal]
        .2
        .history
        .clone();
    let account = account_context(&service, session.token.expose()).await;
    let delegation = JobDelegation::capture(account.auth(), &history).unwrap();

    // 1. Caller cancellation on a live, non-revoked session must report
    // `PortError::Cancelled` (never `DomainError::AuthenticationFailed`).
    let caller_cancel = Cancellation::default();
    let mut caller_budget = budget();
    caller_budget.cancellation = caller_cancel.clone();
    let (_, caller_lease) = service
        .register_archive_job(caller_budget, &delegation)
        .await
        .unwrap();
    caller_lease.check().unwrap();
    caller_lease.revalidate_archive().await.unwrap();
    caller_cancel.cancel();
    assert!(matches!(caller_lease.check(), Err(PortError::Cancelled(_))));
    assert!(matches!(
        caller_lease.revalidate_archive().await,
        Err(PortError::Cancelled(_))
    ));

    // 2. Transient authority loss must preserve `PortError::Unavailable` both
    // during outage and after `mark_authority_healthy()`.
    let (_, outage_lease) = service
        .register_archive_job(budget(), &delegation)
        .await
        .unwrap();
    fixture.revoker.registry.mark_authority_lost();
    assert!(matches!(
        outage_lease.revalidate_archive().await,
        Err(PortError::Unavailable(_))
    ));
    fixture.revoker.registry.mark_authority_healthy();
    assert!(matches!(
        outage_lease.revalidate_archive().await,
        Err(PortError::Unavailable(_))
    ));

    // 3. Genuine revocation still surfaces `DomainError::AuthenticationFailed`
    // consistently across both `check()` and `revalidate_archive()`.
    let (_, revoked_lease) = service
        .register_archive_job(budget(), &delegation)
        .await
        .unwrap();
    service
        .logout(evidence(AuthEvidenceKind::Session, session.token.expose()))
        .await
        .unwrap();
    denied(revoked_lease.check());
    denied(revoked_lease.revalidate_archive().await);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_archive_lease_caller_cancellation_is_not_authentication_failed() {
    verify_archive_lease_caller_cancellation_classification(false).await;
}

#[tokio::test]
async fn postgres_archive_lease_caller_cancellation_is_not_authentication_failed() {
    verify_archive_lease_caller_cancellation_classification(true).await;
}

async fn lifecycle(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "lifecycle").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "admin".into(),
                email: Some(" Admin@Example.test ".into()),
                display_name: "Administrator".into(),
                password: Some(secret("initial password")),
            },
        )
        .await
        .unwrap();
    let admin = bootstrap.account;
    let initial = bootstrap.session.unwrap();
    assert_eq!(admin.email.as_deref(), Some("admin@example.test"));
    assert_eq!(fixture.catalog.entries.lock().unwrap().len(), 2);
    let actor = account_context(&service, initial.token.expose()).await;
    assert_eq!(actor.auth().spaces().len(), 2);
    assert!(actor.auth().instance_space().is_some());
    assert!(actor.auth().human_management());
    assert!(!actor.auth().has_cap(Cap::AbilityWrite));
    let ambient = service
        .resolve(unconfirmed_evidence(
            AuthEvidenceKind::Session,
            initial.token.expose(),
        ))
        .await
        .unwrap();
    assert!(!ambient.human_management());
    assert!(!ambient.has_cap(Cap::AbilityWrite));
    let mut interactive = evidence(AuthEvidenceKind::Session, initial.token.expose());
    interactive.evidence = interactive
        .evidence
        .with_human_management()
        .with_ability_write();
    let interactive_auth = service.resolve(interactive).await.unwrap();
    assert!(interactive_auth.human_management());
    assert!(interactive_auth.has_cap(Cap::AbilityWrite));
    denied(
        service
            .login(
                budget(),
                PasswordLogin {
                    identifier: "absent".into(),
                    password: secret("wrong"),
                },
            )
            .await,
    );
    denied(
        service
            .login(
                budget(),
                PasswordLogin {
                    identifier: "admin".into(),
                    password: secret("wrong"),
                },
            )
            .await,
    );
    let email_login = service
        .login(
            budget(),
            PasswordLogin {
                identifier: " ADMIN@EXAMPLE.TEST ".into(),
                password: secret("initial password"),
            },
        )
        .await
        .unwrap();
    assert_eq!(email_login.account.id, admin.id);
    let bob_command = AccountMutation {
        identity: command(&admin.id, &admin.id, 2, admin.revision),
        input: NewAccount {
            username: "bob".into(),
            email: None,
            display_name: "Bob".into(),
        },
    };
    let created = service
        .create_account(actor.clone(), bob_command.clone())
        .await
        .unwrap();
    let bob = created.value;
    assert_ne!(bob.personal_space, admin.personal_space);
    let replay = service
        .create_account(actor.clone(), bob_command)
        .await
        .unwrap();
    assert_eq!(replay.value.id, bob.id);
    assert_eq!(fixture.catalog.entries.lock().unwrap().len(), 3);
    let invitation = service
        .issue_one_time(
            actor.clone(),
            IssueOneTime {
                account: bob.id.clone(),
                purpose: OneTimePurpose::Invite,
                expected: bob.revision,
            },
        )
        .await
        .unwrap();
    denied(
        service
            .consume_one_time(
                budget(),
                ConsumeOneTime {
                    token: secret(invitation.value.token.expose()),
                    purpose: OneTimePurpose::Reset,
                    password: secret("bob password"),
                },
            )
            .await,
    );
    let bob_session = service
        .consume_one_time(
            budget(),
            ConsumeOneTime {
                token: secret(invitation.value.token.expose()),
                purpose: OneTimePurpose::Invite,
                password: secret("bob password"),
            },
        )
        .await
        .unwrap();
    denied(
        service
            .consume_one_time(
                budget(),
                ConsumeOneTime {
                    token: secret(invitation.value.token.expose()),
                    purpose: OneTimePurpose::Invite,
                    password: secret("bob password"),
                },
            )
            .await,
    );
    let bob_actor = account_context(&service, bob_session.token.expose()).await;
    assert_eq!(bob_actor.auth().spaces().len(), 2);
    assert!(bob_actor.auth().instance_space().is_some());
    assert!(
        !actor
            .auth()
            .spaces()
            .contains_key(bob.personal_space.as_ref().unwrap())
    );
    let pat = service
        .create_pat(
            bob_actor.clone(),
            CreatePat {
                ability_write: false,
                name: "read client".into(),
                scope: BearerScope::Read,
                selected_spaces: None,
                expires_at_ms: None,
                expected: bob_session.account.revision,
            },
        )
        .await
        .unwrap();
    let mut pat_evidence = evidence(AuthEvidenceKind::Pat, pat.value.token.expose());
    pat_evidence.evidence = pat_evidence
        .evidence
        .with_human_management()
        .with_ability_write();
    let pat_auth = service.resolve(pat_evidence).await.unwrap();
    assert_eq!(pat_auth.kind(), &PrincipalKind::Pat);
    assert!(!pat_auth.human_management());
    assert!(!pat_auth.has_cap(Cap::AbilityWrite));
    assert!(
        pat_auth
            .spaces()
            .values()
            .all(|space| space.write_classes.is_empty())
    );
    assert!(
        service
            .account(AccountContext::new(pat_auth, budget()), bob.id.clone())
            .await
            .is_err()
    );
    let listed = service
        .list_pats(
            bob_actor.clone(),
            bob.id.clone(),
            ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(listed.items.len(), 1);
    assert_eq!(listed.items[0].id, pat.value.metadata.id);
    fixture
        .revoker
        .entered
        .forget_permits(fixture.revoker.entered.available_permits());
    fixture.revoker.gate.store(true, Ordering::SeqCst);
    let request = AccountMutation {
        identity: command(&bob.id, &bob.id, 3, pat.revision),
        input: RevokePat {
            account: bob.id.clone(),
            token: pat.value.metadata.id.clone(),
        },
    };
    let worker = {
        let service = service.clone();
        let actor = bob_actor.clone();
        let request = request.clone();
        tokio::spawn(async move { service.revoke_pat(actor, request).await })
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fixture.revoker.entered.acquire(),
    )
    .await
    .unwrap()
    .unwrap()
    .forget();
    assert!(!worker.is_finished());
    denied(
        service
            .resolve(evidence(AuthEvidenceKind::Pat, pat.value.token.expose()))
            .await,
    );
    fixture.revoker.release.add_permits(1);
    let revoked = worker.await.unwrap().unwrap();
    fixture.revoker.gate.store(false, Ordering::SeqCst);
    let calls = fixture.revoker.calls.lock().unwrap().len();
    assert_eq!(
        service
            .revoke_pat(bob_actor.clone(), request.clone())
            .await
            .unwrap()
            .revision,
        revoked.revision
    );
    assert_eq!(fixture.revoker.calls.lock().unwrap().len(), calls);
    let mut altered = request;
    altered.input.token = notarium_core::ids::CredentialTokenId::parse("000000000001").unwrap();
    assert!(matches!(
        service.revoke_pat(bob_actor.clone(), altered).await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
    fixture.revoker.fail.store(true, Ordering::SeqCst);
    unknown(
        service
            .change_password(
                bob_actor.clone(),
                ChangePassword {
                    account: bob.id.clone(),
                    current: Some(secret("bob password")),
                    replacement: secret("replacement password"),
                    expected: revoked.revision,
                },
            )
            .await,
    );
    denied(
        service
            .resolve(evidence(
                AuthEvidenceKind::Session,
                bob_session.token.expose(),
            ))
            .await,
    );
    assert!(service.account(bob_actor, bob.id.clone()).await.is_err());
    assert!(fixture.service(AuthenticationMode::Password).await.is_err());
    assert!(
        fixture
            .observer
            .count("SELECT count(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await
            > 0
    );
    fixture.revoker.fail.store(false, Ordering::SeqCst);
    let restarted = fixture.service(AuthenticationMode::Password).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        0
    );
    let replacement = restarted
        .login(
            budget(),
            PasswordLogin {
                identifier: "bob".into(),
                password: secret("replacement password"),
            },
        )
        .await
        .unwrap();
    let disabled = restarted
        .set_disabled(
            actor.clone(),
            AccountMutation {
                identity: command(&admin.id, &bob.id, 4, replacement.account.revision),
                input: SetAccountDisabled {
                    account: bob.id.clone(),
                    disabled: true,
                },
            },
        )
        .await
        .unwrap();
    denied(
        restarted
            .resolve(evidence(
                AuthEvidenceKind::Session,
                replacement.token.expose(),
            ))
            .await,
    );
    denied(
        restarted
            .login(
                budget(),
                PasswordLogin {
                    identifier: "bob".into(),
                    password: secret("replacement password"),
                },
            )
            .await,
    );
    restarted
        .set_disabled(
            actor.clone(),
            AccountMutation {
                identity: command(&admin.id, &bob.id, 5, disabled.revision),
                input: SetAccountDisabled {
                    account: bob.id.clone(),
                    disabled: false,
                },
            },
        )
        .await
        .unwrap();
    denied(
        restarted
            .resolve(evidence(
                AuthEvidenceKind::Session,
                replacement.token.expose(),
            ))
            .await,
    );
    let fresh = restarted
        .login(
            budget(),
            PasswordLogin {
                identifier: "bob".into(),
                password: secret("replacement password"),
            },
        )
        .await
        .unwrap();
    fixture.revoker.fail.store(true, Ordering::SeqCst);
    unknown(
        restarted
            .logout(evidence(AuthEvidenceKind::Session, fresh.token.expose()))
            .await,
    );
    denied(
        restarted
            .resolve(evidence(AuthEvidenceKind::Session, fresh.token.expose()))
            .await,
    );
    let event = fixture
        .revoker
        .calls
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    fixture.revoker.fail.store(false, Ordering::SeqCst);
    restarted
        .logout(evidence(AuthEvidenceKind::Session, fresh.token.expose()))
        .await
        .unwrap();
    assert_eq!(fixture.revoker.calls.lock().unwrap().last(), Some(&event));
    let none = fixture
        .service(AuthenticationMode::TrustedNone {
            owner: admin.id.clone(),
        })
        .await
        .unwrap();
    let none_auth = none
        .trusted_none(PerimeterAttestation::attest_checked(), budget())
        .await
        .unwrap();
    assert_eq!(none_auth.principal(), &admin.id);
    denied(
        none.resolve(evidence(AuthEvidenceKind::Session, "nts_invalid"))
            .await,
    );
    // A canonical failure after creation leaves one durable pending Space.
    fixture
        .catalog
        .fail_after_create
        .store(true, Ordering::SeqCst);
    let admin_current = restarted
        .account(actor.clone(), admin.id.clone())
        .await
        .unwrap();
    let creation = AccountMutation {
        identity: command(&admin.id, &admin.id, 6, admin_current.revision),
        input: NewAccount {
            username: "carol".into(),
            email: None,
            display_name: "Carol".into(),
        },
    };
    unknown(
        restarted
            .create_account(actor.clone(), creation.clone())
            .await,
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM space_admission WHERE state='pending'")
            .await,
        1
    );
    assert!(fixture.service(AuthenticationMode::Password).await.is_err());
    fixture
        .catalog
        .fail_after_create
        .store(false, Ordering::SeqCst);
    let recovered = fixture.service(AuthenticationMode::Password).await.unwrap();
    recovered.create_account(actor, creation).await.unwrap();
    assert_eq!(fixture.catalog.entries.lock().unwrap().len(), 4);
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM space_admission WHERE state='pending'")
            .await,
        0
    );
    let hash = fixture
        .observer
        .text("SELECT password_hash FROM users WHERE username='bob'")
        .await;
    assert!(hash.starts_with("$argon2id$"));
    drop((service, restarted, recovered, none));
    fixture.close().await;
}
#[tokio::test]
async fn sqlite_auth_lifecycle_and_recovery() {
    lifecycle(false).await;
}
#[tokio::test]
async fn postgres_auth_lifecycle_and_recovery() {
    lifecycle(true).await;
}

async fn rbac(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "rbac").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(secret("owner password")),
            },
        )
        .await
        .unwrap();
    let owner = bootstrap.account;
    let owner_session = bootstrap.session.unwrap();
    let owner_ctx = account_context(&service, owner_session.token.expose()).await;
    let created = service
        .create_account(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner.id, &owner.id, 20, owner.revision),
                input: NewAccount {
                    username: "second".into(),
                    email: None,
                    display_name: "Second".into(),
                },
            },
        )
        .await
        .unwrap();
    let second = created.value;
    let invite = service
        .issue_one_time(
            owner_ctx.clone(),
            IssueOneTime {
                account: second.id.clone(),
                purpose: OneTimePurpose::Invite,
                expected: second.revision,
            },
        )
        .await
        .unwrap();
    let second_session = service
        .consume_one_time(
            budget(),
            ConsumeOneTime {
                token: invite.value.token,
                purpose: OneTimePurpose::Invite,
                password: secret("second password"),
            },
        )
        .await
        .unwrap();
    let shared = service
        .create_space(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner.id, &owner.id, 21, created.revision),
                input: CreateSpace {
                    id: SpaceId::from_bytes([21; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let owner_ctx = account_context(&service, owner_session.token.expose()).await;
    let owner_space = SpaceContext::new(
        owner_ctx.auth().clone(),
        shared.value.history.clone(),
        budget(),
    )
    .unwrap();
    assert!(
        service
            .change_membership(
                owner_space.clone(),
                MembershipChange {
                    command: CommandKey::from_bytes([22; 16]),
                    member: owner.id.clone(),
                    role: None,
                    expected: ControlRevision::ZERO
                }
            )
            .await
            .is_err()
    );
    let viewer = service
        .change_membership(
            owner_space.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([23; 16]),
                member: second.id.clone(),
                role: Some(SpaceRole::Viewer),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();
    let second_ctx = account_context(&service, second_session.token.expose()).await;
    let second_space = SpaceContext::new(
        second_ctx.auth().clone(),
        shared.value.history.clone(),
        budget(),
    )
    .unwrap();
    assert_eq!(
        second_ctx.auth().spaces()[&shared.value.space.id].role,
        SpaceRole::Viewer
    );
    assert!(
        second_ctx.auth().spaces()[&shared.value.space.id]
            .write_classes
            .is_empty()
    );
    assert!(
        service
            .change_membership(
                second_space,
                MembershipChange {
                    command: CommandKey::from_bytes([24; 16]),
                    member: second.id.clone(),
                    role: Some(SpaceRole::Owner),
                    expected: viewer.revision
                }
            )
            .await
            .is_err()
    );
    let personal = fixture.catalog.entries.lock().unwrap()[owner.personal_space.as_ref().unwrap()]
        .2
        .history
        .clone();
    let personal = SpaceContext::new(owner_ctx.auth().clone(), personal, budget()).unwrap();
    assert!(
        service
            .change_membership(
                personal,
                MembershipChange {
                    command: CommandKey::from_bytes([25; 16]),
                    member: second.id.clone(),
                    role: Some(SpaceRole::Viewer),
                    expected: ControlRevision::ZERO
                }
            )
            .await
            .is_err()
    );
    let promoted = service
        .change_membership(
            owner_space.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([26; 16]),
                member: second.id.clone(),
                role: Some(SpaceRole::Owner),
                expected: viewer.revision,
            },
        )
        .await
        .unwrap();
    // An old viewer context remains narrowed even after the account is promoted.
    let old_spaces = service
        .list_spaces(second_ctx, ControlPageRequest::new(200, None).unwrap())
        .await
        .unwrap();
    assert_eq!(
        old_spaces
            .items
            .iter()
            .find(|space| space.space.id == shared.value.space.id)
            .unwrap()
            .role,
        SpaceRole::Viewer
    );
    let second_ctx = account_context(&service, second_session.token.expose()).await;
    let second_space = SpaceContext::new(
        second_ctx.auth().clone(),
        shared.value.history.clone(),
        budget(),
    )
    .unwrap();
    let first_request = MembershipChange {
        command: CommandKey::from_bytes([27; 16]),
        member: owner.id.clone(),
        role: Some(SpaceRole::Viewer),
        expected: promoted.revision,
    };
    let second_request = MembershipChange {
        command: CommandKey::from_bytes([28; 16]),
        member: second.id.clone(),
        role: Some(SpaceRole::Viewer),
        expected: promoted.revision,
    };
    let (first_result, second_result) = tokio::join!(
        service.change_membership(owner_space, first_request),
        service.change_membership(second_space, second_request)
    );
    assert_ne!(
        first_result.is_ok(),
        second_result.is_ok(),
        "one of two owner removals must succeed"
    );
    let (remaining_session, revision) = if let Ok(changed) = first_result {
        (&second_session, changed.revision)
    } else {
        (&owner_session, second_result.unwrap().revision)
    };
    assert_eq!(fixture.observer.count("SELECT count(*) FROM space_members WHERE space_id='sp_15151515151515151515151515151515' AND role='owner'").await,1);
    let remaining = account_context(&service, remaining_session.token.expose()).await;
    let management = service
        .admit_space_management(remaining.clone(), shared.value.history.clone())
        .await
        .unwrap();
    fixture.revoker.fail.store(true, Ordering::SeqCst);
    let archive = SpaceLifecycleChange {
        command: CommandKey::from_bytes([29; 16]),
        lifecycle: SpaceLifecycle::Archived,
        expected: revision,
    };
    unknown(
        service
            .change_space_lifecycle(management, archive.clone())
            .await,
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM space_admission WHERE state='closing'")
            .await,
        1
    );
    let closing_auth = account_context(&service, remaining_session.token.expose()).await;
    assert!(
        !closing_auth
            .auth()
            .spaces()
            .contains_key(&shared.value.space.id)
    );
    fixture.revoker.fail.store(false, Ordering::SeqCst);
    fixture
        .catalog
        .fail_after_lifecycle
        .store(true, Ordering::SeqCst);
    assert!(fixture.service(AuthenticationMode::Password).await.is_err());
    assert_eq!(
        fixture.catalog.entries.lock().unwrap()[&shared.value.space.id]
            .2
            .space
            .lifecycle,
        SpaceLifecycle::Archived
    );
    fixture
        .catalog
        .fail_after_lifecycle
        .store(false, Ordering::SeqCst);
    let recovered = fixture.service(AuthenticationMode::Password).await.unwrap();
    let management = recovered
        .admit_space_management(closing_auth, shared.value.history.clone())
        .await
        .unwrap();
    assert!(
        management.auth().spaces().is_empty()
            && management.auth().inactive_management_space() == Some(&shared.value.space.id)
    );
    // An inactive-Space lifecycle context must NOT satisfy general human_management
    // or mint PATs (even with empty `selected_spaces`), while still authorizing
    // `change_space_lifecycle` on its own Space.
    let inactive_pat_err = recovered
        .create_pat(
            AccountContext::new(management.auth().clone(), budget()),
            CreatePat {
                name: "inactive-escape-pat".into(),
                scope: BearerScope::Write,
                ability_write: false,
                selected_spaces: Some(Vec::new()),
                expires_at_ms: None,
                expected: ControlRevision::ZERO,
            },
        )
        .await;
    assert!(
        matches!(
            inactive_pat_err,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "for_inactive_space_management must not pass create_pat, got {inactive_pat_err:?}"
    );
    let archived = recovered
        .change_space_lifecycle(management.clone(), archive)
        .await
        .unwrap();
    assert_eq!(archived.value.space.lifecycle, SpaceLifecycle::Archived);
    let active = recovered
        .change_space_lifecycle(
            management,
            SpaceLifecycleChange {
                command: CommandKey::from_bytes([30; 16]),
                lifecycle: SpaceLifecycle::Active,
                expected: archived.revision,
            },
        )
        .await
        .unwrap();
    assert_eq!(active.value.space.lifecycle, SpaceLifecycle::Active);
    let fresh = account_context(&recovered, remaining_session.token.expose()).await;
    assert!(fresh.auth().spaces().contains_key(&shared.value.space.id));
    let mut old_history = shared.value.history;
    old_history.incarnation = HistoryIncarnation::from_bytes([99; 16]);
    assert!(
        recovered
            .admit_space_management(fresh, old_history)
            .await
            .is_err()
    );
    drop((service, recovered));
    fixture.close().await;
}
#[tokio::test]
async fn sqlite_space_rbac_and_lifecycle() {
    rbac(false).await;
}
#[tokio::test]
async fn postgres_space_rbac_and_lifecycle() {
    rbac(true).await;
}

async fn bounds(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use notarium_control::auth::token::{TokenKind, mint};
    let mut fixture = Fixture::new(pg, "bounds").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "bounded".into(),
                email: None,
                display_name: "Bounded account".into(),
                password: Some(secret("bounded password")),
            },
        )
        .await
        .unwrap();
    let issued = bootstrap.session.unwrap();
    let original_expiry = issued.expires_at_ms;
    let current = account_context(&service, issued.token.expose()).await;
    fixture.clock.0.fetch_add(59 * 60 * 1000, Ordering::SeqCst);
    service
        .resolve(evidence(AuthEvidenceKind::Session, issued.token.expose()))
        .await
        .unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT max(expires_at) FROM sessions")
            .await,
        original_expiry
    );
    fixture.clock.0.fetch_add(60 * 1000, Ordering::SeqCst);
    service
        .resolve(evidence(AuthEvidenceKind::Session, issued.token.expose()))
        .await
        .unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT max(expires_at) FROM sessions")
            .await,
        original_expiry + 60 * 60 * 1000
    );
    assert!(matches!(
        service
            .create_pat(
                current.clone(),
                CreatePat {
                    ability_write: true,
                    name: "empty selection rejected".into(),
                    scope: BearerScope::Write,
                    selected_spaces: Some(vec![]),
                    expires_at_ms: Some(fixture.clock.0.load(Ordering::SeqCst) + 1000),
                    expected: issued.account.revision,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));
    let mut aw_ev = evidence(AuthEvidenceKind::Session, issued.token.expose());
    aw_ev.evidence = aw_ev.evidence.with_ability_write();
    let current_aw = AccountContext::new(service.resolve(aw_ev).await.unwrap(), budget());
    let pat = service
        .create_pat(
            current_aw,
            CreatePat {
                ability_write: true,
                name: "empty selection".into(),
                scope: BearerScope::Write,
                selected_spaces: Some(vec![]),
                expires_at_ms: Some(fixture.clock.0.load(Ordering::SeqCst) + 1000),
                expected: issued.account.revision,
            },
        )
        .await
        .unwrap();
    let auth = service
        .resolve(evidence(AuthEvidenceKind::Pat, pat.value.token.expose()))
        .await
        .unwrap();
    assert!(auth.spaces().is_empty());
    assert_eq!(auth.bearer_scope(), Some(BearerScope::Write));
    assert!(!auth.has_cap(Cap::AbilityWrite));
    fixture.clock.0.fetch_add(1000, Ordering::SeqCst);
    denied(
        service
            .resolve(evidence(AuthEvidenceKind::Pat, pat.value.token.expose()))
            .await,
    );
    denied(
        service
            .resolve(evidence(AuthEvidenceKind::Oidc, "eyJ.invalid.jwt"))
            .await,
    );
    let access = mint(TokenKind::Access).unwrap();
    fixture
        .observer
        .seed_oauth_access(&issued.account.id, &access)
        .await;
    let oauth = service
        .resolve(evidence(AuthEvidenceKind::OAuth, access.secret.expose()))
        .await
        .unwrap();
    assert!(matches!(oauth.kind(), PrincipalKind::OAuth { .. }));
    assert_eq!(oauth.bearer_scope(), Some(BearerScope::Read));
    assert!(!oauth.has_cap(Cap::AbilityWrite));
    assert!(
        oauth
            .spaces()
            .values()
            .all(|space| space.write_classes.is_empty())
    );
    let delegated = oauth
        .for_agent_run(
            AgentRunId::from_bytes([1; 16]),
            issued.account.personal_space.clone().unwrap(),
            ChatAudience::Personal,
            oauth.spaces().clone(),
        )
        .unwrap();
    service
        .whoami(AccountContext::new(delegated.clone(), budget()))
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE oauth_refresh_families SET revoked_at=1700000000000")
        .await;
    denied(
        service
            .resolve(evidence(AuthEvidenceKind::OAuth, access.secret.expose()))
            .await,
    );
    denied(
        service
            .whoami(AccountContext::new(delegated, budget()))
            .await,
    );
    let mut key = [0; 32];
    scrypt::scrypt(
        b"bounded password",
        &[2; 16],
        &scrypt::Params::new(17, 8, 1).unwrap(),
        &mut key,
    )
    .unwrap();
    let native = format!(
        "scrypt:17:8:1:{}:{}",
        STANDARD.encode([2; 16]),
        STANDARD.encode(key)
    );
    fixture
        .observer
        .set_password_hash(&issued.account.id, &native)
        .await;
    denied(
        service
            .login(
                budget(),
                PasswordLogin {
                    identifier: "bounded".into(),
                    password: secret("wrong"),
                },
            )
            .await,
    );
    assert_eq!(
        fixture
            .observer
            .text("SELECT password_hash FROM users")
            .await,
        native
    );
    let migrated = service
        .login(
            budget(),
            PasswordLogin {
                identifier: "bounded".into(),
                password: secret("bounded password"),
            },
        )
        .await
        .unwrap();
    assert!(
        fixture
            .observer
            .text("SELECT password_hash FROM users")
            .await
            .starts_with("$argon2id$")
    );
    // Automatic rehash does not invalidate an already admitted native session.
    service
        .resolve(evidence(AuthEvidenceKind::Session, issued.token.expose()))
        .await
        .unwrap();
    fixture
        .clock
        .0
        .fetch_add(31 * 24 * 60 * 60 * 1000, Ordering::SeqCst);
    denied(
        service
            .resolve(evidence(AuthEvidenceKind::Session, migrated.token.expose()))
            .await,
    );
    denied(service.account(current, issued.account.id).await);
    drop(service);
    fixture.close().await;
}
#[tokio::test]
async fn sqlite_auth_expiry_lineage_and_native_rehash() {
    bounds(false).await;
}
#[tokio::test]
async fn postgres_auth_expiry_lineage_and_native_rehash() {
    bounds(true).await;
}

async fn second_account(
    service: &notarium_control::service::ControlService,
    actor: AccountContext,
    admin: &AccountInfo,
) -> (IssuedSession, ControlRevision) {
    let created = service
        .create_account(
            actor.clone(),
            AccountMutation {
                identity: command(&admin.id, &admin.id, 70, admin.revision),
                input: NewAccount {
                    username: "second".into(),
                    email: None,
                    display_name: "Second".into(),
                },
            },
        )
        .await
        .unwrap();
    let invite = service
        .issue_one_time(
            actor,
            IssueOneTime {
                account: created.value.id,
                purpose: OneTimePurpose::Invite,
                expected: created.value.revision,
            },
        )
        .await
        .unwrap();
    let session = service
        .consume_one_time(
            budget(),
            ConsumeOneTime {
                token: invite.value.token,
                purpose: OneTimePurpose::Invite,
                password: secret("second password"),
            },
        )
        .await
        .unwrap();
    (session, created.revision)
}

async fn committed_recovery(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "committed_recovery").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(secret("owner password")),
            },
        )
        .await
        .unwrap();
    let owner = bootstrap.account;
    let session = bootstrap.session.unwrap();
    let actor = account_context(&service, session.token.expose()).await;
    let (second, revision) = second_account(&service, actor.clone(), &owner).await;
    let shared = service
        .create_space(
            actor,
            AccountMutation {
                identity: command(&owner.id, &owner.id, 71, revision),
                input: CreateSpace {
                    id: SpaceId::from_bytes([71; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let actor = account_context(&service, session.token.expose()).await;
    let scope = shared.value.history.clone();
    let context = SpaceContext::new(actor.auth().clone(), scope.clone(), budget()).unwrap();
    let promoted = service
        .change_membership(
            context.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([72; 16]),
                member: second.account.id.clone(),
                role: Some(SpaceRole::Owner),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();
    let removal = MembershipChange {
        command: CommandKey::from_bytes([73; 16]),
        member: owner.id.clone(),
        role: None,
        expected: promoted.revision,
    };
    fixture.revoker.fail.store(true, Ordering::SeqCst);
    unknown(service.change_membership(context, removal.clone()).await);
    drop(actor);
    // A new request has no old SpaceContext and no membership in its fresh grants.
    let actor = account_context(&service, session.token.expose()).await;
    assert!(!actor.auth().spaces().contains_key(&scope.space_id));
    assert!(SpaceContext::new(actor.auth().clone(), scope.clone(), budget()).is_err());
    assert!(
        service
            .admit_space_management(actor.clone(), scope.clone())
            .await
            .is_err()
    );
    unknown(
        service
            .resume_membership_change(actor.clone(), scope.clone(), removal.clone())
            .await,
    );
    for changed in [
        MembershipChange {
            role: Some(SpaceRole::Owner),
            ..removal.clone()
        },
        MembershipChange {
            expected: ControlRevision::ZERO,
            ..removal.clone()
        },
        MembershipChange {
            member: second.account.id.clone(),
            ..removal.clone()
        },
    ] {
        assert!(matches!(
            service
                .resume_membership_change(actor.clone(), scope.clone(), changed)
                .await,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ));
    }
    let mut changed_scope = scope.clone();
    changed_scope.incarnation = HistoryIncarnation::from_bytes([99; 16]);
    assert!(matches!(
        service
            .resume_membership_change(actor.clone(), changed_scope, removal.clone())
            .await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
    assert!(matches!(
        service
            .resume_membership_change(
                actor.clone(),
                scope.clone(),
                MembershipChange {
                    command: CommandKey::from_bytes([74; 16]),
                    ..removal.clone()
                }
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let other = account_context(&service, second.token.expose()).await;
    assert!(matches!(
        service
            .resume_membership_change(other, scope.clone(), removal.clone())
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let pending_event = fixture
        .revoker
        .calls
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    fixture.revoker.fail.store(false, Ordering::SeqCst);
    fixture.revoker.gate.store(true, Ordering::SeqCst);
    fixture
        .revoker
        .entered
        .forget_permits(fixture.revoker.entered.available_permits());
    let task = {
        let service = service.clone();
        let (actor, scope, removal) = (actor.clone(), scope.clone(), removal.clone());
        tokio::spawn(async move {
            service
                .resume_membership_change(actor, scope, removal)
                .await
        })
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fixture.revoker.entered.acquire(),
    )
    .await
    .unwrap()
    .unwrap()
    .forget();
    assert!(
        !task.is_finished(),
        "replay must wait for revocation acknowledgement"
    );
    assert_eq!(
        fixture.revoker.calls.lock().unwrap().last(),
        Some(&pending_event)
    );
    fixture.revoker.release.add_permits(1);
    let resumed = task.await.unwrap().unwrap();
    fixture.revoker.gate.store(false, Ordering::SeqCst);
    assert_eq!(resumed.value.role, None);
    assert_eq!(resumed.value.member, owner.id);
    assert_eq!(resumed.value.space, scope.space_id);
    let calls = fixture.revoker.calls.lock().unwrap().len();
    assert_eq!(
        service
            .resume_membership_change(actor.clone(), scope, removal)
            .await
            .unwrap()
            .revision,
        resumed.revision
    );
    assert_eq!(fixture.revoker.calls.lock().unwrap().len(), calls);
    assert_eq!(fixture.observer.count("SELECT count(*) FROM space_members WHERE space_id='sp_47474747474747474747474747474747'").await, 1);
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        0
    );

    // Creation and its exact replay use the committed receipt, even if a later
    // catalog read would fail or report inconsistent metadata.
    let mut revision = shared.revision;
    for fault in 1..=3 {
        fixture
            .catalog
            .space_read_fault
            .store(fault, Ordering::SeqCst);
        let reads = fixture.catalog.space_reads.load(Ordering::SeqCst);
        let key = 74 + fault;
        let request = AccountMutation {
            identity: command(&owner.id, &owner.id, key, revision),
            input: CreateSpace {
                id: SpaceId::from_bytes([key; 16]),
                kind: SpaceKind::Shared,
                name: format!("Receipt {fault}"),
            },
        };
        let created = service
            .create_space(actor.clone(), request.clone())
            .await
            .unwrap();
        let replay = service.create_space(actor.clone(), request).await.unwrap();
        assert_eq!(replay.value.space, created.value.space);
        assert_eq!(replay.value.history, created.value.history);
        assert_eq!(replay.revision, created.revision);
        assert_eq!(fixture.catalog.space_reads.load(Ordering::SeqCst), reads);
        revision = created.revision;
    }
    assert_eq!(fixture.catalog.entries.lock().unwrap().len(), 7);
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM space_admission")
            .await,
        7
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM control_operations WHERE state='committed'")
            .await,
        7
    );
    drop(service);
    fixture.close().await;
}
#[tokio::test]
async fn sqlite_committed_space_recovery() {
    committed_recovery(false).await;
}
#[tokio::test]
async fn postgres_committed_space_recovery() {
    committed_recovery(true).await;
}

async fn bootstrap_revocation(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    for disable_cycle in [false, true] {
        let mut fixture = Fixture::new(
            pg,
            if disable_cycle {
                "bootstrap_disable"
            } else {
                "bootstrap_password"
            },
        )
        .await;
        let service = fixture.service(AuthenticationMode::Password).await.unwrap();
        fixture
            .catalog
            .create_gate
            .enabled
            .store(true, Ordering::SeqCst);
        let task = {
            let service = service.clone();
            tokio::spawn(async move {
                let mut long_budget = budget();
                long_budget.remaining = std::time::Duration::from_secs(120);
                service
                    .bootstrap(
                        empty(),
                        long_budget,
                        BootstrapAccount {
                            username: "admin".into(),
                            email: None,
                            display_name: "Administrator".into(),
                            password: Some(secret("original password")),
                        },
                    )
                    .await
            })
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            fixture.catalog.create_gate.entered.acquire(),
        )
        .await
        .unwrap()
        .unwrap()
        .forget();
        let original = service
            .login(
                budget(),
                PasswordLogin {
                    identifier: "admin".into(),
                    password: secret("original password"),
                },
            )
            .await
            .unwrap();
        let actor = account_context(&service, original.token.expose()).await;
        assert!(actor.auth().spaces().is_empty());
        if disable_cycle {
            let (second, revision) = second_account(&service, actor, &original.account).await;
            // Seed a second administrator in the composition fixture; the
            // revocations themselves use the real public account commands.
            fixture
                .observer
                .execute("UPDATE users SET is_admin=1 WHERE username='second'")
                .await;
            let other = account_context(&service, second.token.expose()).await;
            let disabled = service
                .set_disabled(
                    other.clone(),
                    AccountMutation {
                        identity: command(&second.account.id, &original.account.id, 80, revision),
                        input: SetAccountDisabled {
                            account: original.account.id.clone(),
                            disabled: true,
                        },
                    },
                )
                .await
                .unwrap();
            service
                .set_disabled(
                    other,
                    AccountMutation {
                        identity: command(
                            &second.account.id,
                            &original.account.id,
                            81,
                            disabled.revision,
                        ),
                        input: SetAccountDisabled {
                            account: original.account.id.clone(),
                            disabled: false,
                        },
                    },
                )
                .await
                .unwrap();
        } else {
            service
                .change_password(
                    actor,
                    ChangePassword {
                        account: original.account.id.clone(),
                        current: Some(secret("original password")),
                        replacement: secret("replacement password"),
                        expected: original.account.revision,
                    },
                )
                .await
                .unwrap();
        }
        denied(
            service
                .resolve(evidence(AuthEvidenceKind::Session, original.token.expose()))
                .await,
        );
        assert_eq!(fixture.observer.count("SELECT count(*) FROM sessions s JOIN users u ON u.user_id=s.user_id WHERE u.username='admin' AND s.revoked_at IS NULL").await, 0);
        assert!(!task.is_finished());
        fixture.catalog.create_gate.release.add_permits(1);
        unknown(task.await.unwrap());
        assert_eq!(fixture.observer.count("SELECT count(*) FROM sessions s JOIN users u ON u.user_id=s.user_id WHERE u.username='admin' AND s.revoked_at IS NULL").await, 0);
        assert_eq!(
            fixture
                .observer
                .count("SELECT count(*) FROM revocation_events WHERE delivered_at IS NULL")
                .await,
            0
        );
        assert_eq!(
            fixture
                .observer
                .count("SELECT count(*) FROM space_admission WHERE state='pending'")
                .await,
            0
        );
        service
            .login(
                budget(),
                PasswordLogin {
                    identifier: "admin".into(),
                    password: secret(if disable_cycle {
                        "original password"
                    } else {
                        "replacement password"
                    }),
                },
            )
            .await
            .unwrap();
        drop(service);
        fixture.close().await;
    }
}
#[tokio::test]
async fn sqlite_bootstrap_concurrent_revocation() {
    bootstrap_revocation(false).await;
}
#[tokio::test]
async fn postgres_bootstrap_concurrent_revocation() {
    bootstrap_revocation(true).await;
}

async fn interactive_management_and_account_guards(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let fixture = Fixture::new(pg, "auth_management_guards").await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let boot = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: Some("owner@example.test".into()),
                display_name: "Owner".into(),
                password: Some(secret("management fixture password")),
            },
        )
        .await
        .unwrap();
    let owner = boot.account.id.clone();
    let personal_id = boot.account.personal_space.clone().unwrap();
    let token = boot.session.unwrap().token;

    // Ambient sessions (`human_management = false`) can read identity, cannot perform management
    // mutations or logout, and never mint `Cap::AbilityWrite` without `human_management`.
    let ambient_ctx = AccountContext::new(
        control
            .resolve(unconfirmed_evidence(
                AuthEvidenceKind::Session,
                token.expose(),
            ))
            .await
            .unwrap(),
        budget(),
    );
    control.whoami(ambient_ctx.clone()).await.unwrap();
    let ambient_with_ability_flag = control
        .resolve(PreAuthContext {
            budget: budget(),
            evidence: AuthEvidence::new(AuthEvidenceKind::Session, token.expose().into())
                .with_ability_write(),
        })
        .await
        .unwrap();
    assert!(!ambient_with_ability_flag.human_management());
    assert!(
        !ambient_with_ability_flag.has_cap(Cap::AbilityWrite),
        "Cap::AbilityWrite must never be granted without human_management"
    );
    assert!(matches!(
        control
            .logout(PreAuthContext {
                budget: budget(),
                evidence: AuthEvidence::new(AuthEvidenceKind::Session, token.expose().into()),
            })
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        control
            .create_space(
                ambient_ctx.clone(),
                AccountMutation {
                    identity: command(&owner, &owner, 1, boot.account.revision),
                    input: CreateSpace {
                        id: SpaceId::from_bytes([21; 16]),
                        kind: SpaceKind::Shared,
                        name: "Blocked".into(),
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        control
            .create_pat(
                ambient_ctx.clone(),
                CreatePat {
                    ability_write: false,
                    name: "Blocked".into(),
                    scope: BearerScope::Read,
                    selected_spaces: None,
                    expires_at_ms: None,
                    expected: boot.account.revision,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    // Interactive human session (`human_management = true`, `ability_write = false`).
    let mgmt_ctx = account_context(&control, token.expose()).await;
    let shared = control
        .create_space(
            mgmt_ctx.clone(),
            AccountMutation {
                identity: command(
                    &owner,
                    &owner,
                    2,
                    control
                        .account(mgmt_ctx.clone(), owner.clone())
                        .await
                        .unwrap()
                        .revision,
                ),
                input: CreateSpace {
                    id: SpaceId::from_bytes([22; 16]),
                    kind: SpaceKind::Shared,
                    name: "Team".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let mgmt_ctx = account_context(&control, token.expose()).await;

    let project_ok = FolderRef {
        space_id: shared.space.id.clone(),
        folder_id: FolderId::from_bytes([23; 16]),
    };
    fixture.catalog.project_entries.lock().unwrap().insert(
        (project_ok.space_id.clone(), project_ok.folder_id.clone()),
        project_info(project_ok.clone(), "Allowed project", "project"),
    );
    fixture.catalog.folder_entries.lock().unwrap().insert(
        (project_ok.space_id.clone(), project_ok.folder_id.clone()),
        CatalogFolder {
            reference: project_ok.clone(),
            project: Some(project_ok.folder_id.clone()),
            space: shared.space.clone(),
            lifecycle: Lifecycle::Active,
            ancestor_folders: vec![],
            write_locked: false,
        },
    );

    let ability_note = NoteRef {
        space_id: shared.space.id.clone(),
        note_id: NoteId::from_bytes([26; 16]),
    };
    let ability_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: ability_note.clone(),
        },
        scope: AbilityScope::Space(shared.space.id.clone()),
        revision: RevisionId::from_bytes([1; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: ability_ref.clone(),
            kind: AbilityKind::Role,
            name: "selected-guide".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
    fixture.catalog.note_entries.lock().unwrap().insert(
        (shared.space.id.clone(), ability_note.note_id.clone()),
        CatalogNote {
            reference: ability_note.clone(),
            lifecycle: Lifecycle::Active,
            facts: ResourceFacts {
                space: shared.space,
                class: DocClass::Skill,
                project: None,
                ancestor_folders: vec![],
                space_ability: false,
                folder_write_locked: false,
                note: Some(ability_note.note_id),
            },
            fixed_memory: false,
        },
    );

    let rev = control
        .account(mgmt_ctx.clone(), owner.clone())
        .await
        .unwrap()
        .revision;
    control
        .set_favorite(
            mgmt_ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 3, rev),
                input: SetFavorite {
                    reference: FavoriteRef::Folder(project_ok.clone()),
                    saved: true,
                    rank: 1,
                },
            },
        )
        .await
        .unwrap();
    let rev = control
        .account(mgmt_ctx.clone(), owner.clone())
        .await
        .unwrap()
        .revision;
    assert!(matches!(
        control
            .set_favorite(
                ambient_ctx.clone(),
                AccountMutation {
                    identity: command(&owner, &owner, 4, rev),
                    input: SetFavorite {
                        reference: FavoriteRef::Folder(project_ok.clone()),
                        saved: false,
                        rank: 1,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        control
            .set_ability_mute(
                ambient_ctx,
                AccountMutation {
                    identity: command(&owner, &owner, 5, rev),
                    input: SetAbilityMute {
                        ability: ability_ref.identity,
                        muted: true,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));

    // Personal Space cannot be archived; malformed email and duplicate username return typed validation errors.
    let personal_history = fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get(&personal_id)
        .unwrap()
        .2
        .history
        .clone();
    let personal_ctx =
        SpaceContext::new(mgmt_ctx.auth().clone(), personal_history, budget()).unwrap();
    assert!(matches!(
        control
            .change_space_lifecycle(
                personal_ctx,
                SpaceLifecycleChange {
                    command: CommandKey::from_bytes([41; 16]),
                    lifecycle: SpaceLifecycle::Archived,
                    expected: ControlRevision::ZERO,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        control
            .create_account(
                mgmt_ctx.clone(),
                AccountMutation {
                    identity: command(&owner, &owner, 42, rev),
                    input: NewAccount {
                        username: "alice".into(),
                        email: Some("invalid-email-without-at".into()),
                        display_name: "Alice".into(),
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed {
            diagnostic: Diagnostic {
                reason: ValidationReason::InvalidQuery,
                ..
            }
        }))
    ));
    assert!(matches!(
        control
            .create_account(
                mgmt_ctx.clone(),
                AccountMutation {
                    identity: command(&owner, &owner, 43, rev),
                    input: NewAccount {
                        username: "owner".into(),
                        email: None,
                        display_name: "Duplicate".into(),
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed {
            diagnostic: Diagnostic {
                reason: ValidationReason::DuplicateKey,
                ..
            }
        }))
    ));

    // Caller lacking `Instance` `Skill` read cannot launder Instance visibility via create_pat.
    let inst_id = mgmt_ctx
        .auth()
        .instance_space()
        .expect("instance space")
        .clone();
    let no_inst_ctx = AccountContext::new(
        mgmt_ctx
            .auth()
            .restrict_read_classes(&inst_id, &std::collections::BTreeSet::new())
            .unwrap(),
        budget(),
    );
    let rev_pat = control
        .account(mgmt_ctx.clone(), owner.clone())
        .await
        .unwrap()
        .revision;
    for selected_spaces in [None, Some(vec![personal_id.clone()])] {
        assert!(matches!(
            control
                .create_pat(
                    no_inst_ctx.clone(),
                    CreatePat {
                        ability_write: false,
                        name: "laundered-instance".into(),
                        scope: BearerScope::Read,
                        selected_spaces,
                        expires_at_ms: None,
                        expected: rev_pat,
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ));
    }

    // Project-pinned caller narrowed away from its pinned Space (`restrict_to_project` ->
    // `restrict_to_spaces({Instance})`) still stays explicitly project-pinned and fails `create_pat`.
    let pinned_then_instance_only = AccountContext::new(
        mgmt_ctx
            .auth()
            .restrict_to_project(&project_ok)
            .unwrap()
            .restrict_to_spaces(&std::collections::BTreeSet::from([inst_id.clone()])),
        budget(),
    );
    assert!(
        pinned_then_instance_only
            .auth()
            .is_explicitly_project_pinned()
    );
    assert!(matches!(
        control
            .create_pat(
                pinned_then_instance_only,
                CreatePat {
                    ability_write: false,
                    name: "laundered-pin".into(),
                    scope: BearerScope::Read,
                    selected_spaces: None,
                    expires_at_ms: None,
                    expected: rev_pat,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    // Read-only management surfaces (`list_pats`, `account`) reject
    // `InAppProvider`, `for_proposal_human(ReadOnly)`, and tainted `DirectHuman`.
    let in_app_auth = mgmt_ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x50; 16]),
            personal_id.clone(),
            notarium_core::auth::ChatAudience::Personal,
            mgmt_ctx.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            notarium_core::auth::InAppProviderScope {
                provider: ProviderResourceId::from_bytes([0x51; 16]),
                model: ModelProfileId::from_bytes([0x52; 16]),
                primary_space: personal_id.clone(),
                primary_project: None,
                primary_classes: std::collections::BTreeSet::from([DocClass::UserDoc]),
            },
            std::collections::BTreeMap::from([(
                personal_id.clone(),
                notarium_core::auth::ProviderSpaceGrant {
                    read_classes: std::collections::BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let mut live_human = notarium_core::auth::VerifiedHuman::attest(
        owner.clone(),
        mgmt_ctx.auth().grant().clone(),
        mgmt_ctx.auth().spaces().clone(),
        false,
    )
    .with_human_management(true)
    .with_instance_space(mgmt_ctx.auth().instance_space().cloned());
    if let Some(cred) = mgmt_ctx.auth().credential().cloned() {
        live_human = live_human.with_credential(cred);
    }
    let proposal_ro_auth = EngineAuthContext::for_proposal_human(
        mgmt_ctx.auth(),
        live_human,
        notarium_core::auth::ProposalHumanAccess::ReadOnly,
    )
    .unwrap();
    let tainted_human_auth = mgmt_ctx.auth().with_staged_taint();
    tainted_human_auth.taint().mark_external_read();
    for restricted in [in_app_auth, proposal_ro_auth, tainted_human_auth] {
        let rctx = AccountContext::new(restricted, budget());
        assert!(matches!(
            control
                .list_pats(
                    rctx.clone(),
                    owner.clone(),
                    ControlPageRequest::new(10, None).unwrap(),
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ));
        assert!(matches!(
            control.account(rctx, owner.clone()).await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ));
    }

    // `list_spaces` omits any Space whose `read_classes` grant was narrowed to empty.
    let empty_read_ctx = AccountContext::new(
        mgmt_ctx
            .auth()
            .restrict_read_classes(&personal_id, &std::collections::BTreeSet::new())
            .unwrap(),
        budget(),
    );
    let listed = control
        .list_spaces(empty_read_ctx, ControlPageRequest::new(50, None).unwrap())
        .await
        .unwrap();
    assert!(
        listed.items.iter().all(|s| s.space.id != personal_id),
        "list_spaces must omit Spaces whose narrowed read_classes are empty"
    );

    control
        .logout(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();

    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_interactive_management_attestation_and_account_guards() {
    interactive_management_and_account_guards(false).await;
}
#[tokio::test]
async fn postgres_interactive_management_attestation_and_account_guards() {
    interactive_management_and_account_guards(true).await;
}

async fn replaying_membership_change_receipt_does_not_refence_active_work(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "replay_membership_no_refence").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(secret("owner password")),
            },
        )
        .await
        .unwrap();
    let owner = bootstrap.account;
    let session = bootstrap.session.unwrap();
    let actor = account_context(&service, session.token.expose()).await;
    let (second, revision) = second_account(&service, actor.clone(), &owner).await;
    let shared = service
        .create_space(
            actor,
            AccountMutation {
                identity: command(&owner.id, &owner.id, 91, revision),
                input: CreateSpace {
                    id: SpaceId::from_bytes([91; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let actor = account_context(&service, session.token.expose()).await;
    let scope = shared.value.history.clone();
    let context = SpaceContext::new(actor.auth().clone(), scope.clone(), budget()).unwrap();
    let added = service
        .change_membership(
            context.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([92; 16]),
                member: second.account.id.clone(),
                role: Some(SpaceRole::Editor),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();
    let demotion = MembershipChange {
        command: CommandKey::from_bytes([93; 16]),
        member: second.account.id.clone(),
        role: Some(SpaceRole::Viewer),
        expected: added.revision,
    };
    fixture.revoker.fail.store(true, Ordering::SeqCst);
    unknown(
        service
            .change_membership(context.clone(), demotion.clone())
            .await,
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        1
    );

    // Register a new provider call authorized under the member's post-commit role,
    // carrying the post-commit admission epoch observed from Control SQL.
    let post_commit_auth = service
        .resolve(evidence(AuthEvidenceKind::Session, second.token.expose()))
        .await
        .unwrap();
    let active_cancel = Cancellation::default();
    let active_lease = fixture
        .revoker
        .register(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                budget: budget(),
            },
            post_commit_auth
                .selectors_for_revocation([&scope.space_id])
                .unwrap(),
            active_cancel.clone(),
        )
        .await
        .unwrap();

    // Replaying the saved receipt delivers the committed revocation event at
    // the committed admission epoch; monotonic versioning must not cancel work
    // authorized at or after that epoch.
    fixture.revoker.fail.store(false, Ordering::SeqCst);
    let replayed = service
        .change_membership(context, demotion)
        .await
        .expect("replaying saved membership change receipt must succeed");
    assert_eq!(replayed.value.role, Some(SpaceRole::Viewer));
    assert!(
        !active_cancel.is_cancelled(),
        "replaying a committed membership receipt must not re-fence newly authorized work"
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        0
    );

    // No-op `set-account-disabled` when a prior principal revocation is still
    // pending in the outbox must succeed and flush the pending event, while a
    // corrupted replay claiming non-empty command-owned events on an unchanged
    // account revision must fail closed with `InvalidState`.
    let second_rev = service
        .account(actor.clone(), second.account.id.clone())
        .await
        .unwrap()
        .revision;
    fixture.revoker.fail.store(true, Ordering::SeqCst);
    unknown(
        service
            .set_disabled(
                actor.clone(),
                AccountMutation {
                    identity: command(&owner.id, &second.account.id, 97, second_rev),
                    input: SetAccountDisabled {
                        account: second.account.id.clone(),
                        disabled: true,
                    },
                },
            )
            .await,
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        1
    );
    let disabled_rev = service
        .account(actor.clone(), second.account.id.clone())
        .await
        .unwrap()
        .revision;
    assert!(disabled_rev > second_rev);
    fixture.revoker.fail.store(false, Ordering::SeqCst);
    let noop_disable_cmd = AccountMutation {
        identity: command(&owner.id, &second.account.id, 98, disabled_rev),
        input: SetAccountDisabled {
            account: second.account.id.clone(),
            disabled: true,
        },
    };
    let noop_commit = service
        .set_disabled(actor.clone(), noop_disable_cmd.clone())
        .await
        .expect(
            "no-op set-account-disabled with pending principal revocation must succeed and flush",
        );
    assert_eq!(noop_commit.revision, disabled_rev);
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        0,
        "no-op set-account-disabled must deliver the pending principal revocation"
    );
    let bogus_ev = RequestId::from_bytes([0xde; 16]);
    let tamper_noop_sql = if pg {
        "UPDATE v1_control.control_commands SET safe_result=$1 WHERE target='set-account-disabled' AND result_revision=expected"
    } else {
        "UPDATE control_commands SET safe_result=$1 WHERE target='set-account-disabled' AND result_revision=expected"
    };
    fixture
        .observer
        .execute_with_arg(
            tamper_noop_sql,
            &format!("{{\"value\":null,\"events\":[\"{bogus_ev}\"]}}"),
        )
        .await;
    let noop_tampered = service
        .set_disabled(actor.clone(), noop_disable_cmd)
        .await
        .expect_err(
            "no-op set-account-disabled replay with non-empty saved events must fail closed",
        );
    assert!(
        matches!(
            noop_tampered,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidState
        ),
        "expected InvalidState on tampered no-op set-account-disabled replay, got {noop_tampered:?}"
    );

    // `set-context-pin` replay must require `result_revision == next(expected)`.
    let personal_space_id = owner.personal_space.clone().expect("personal space");
    let personal_space = service
        .list_spaces(actor.clone(), ControlPageRequest::new(50, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.id == personal_space_id)
        .expect("owner personal space must be listed")
        .space;
    let pin_note_ref = NoteRef {
        space_id: personal_space_id.clone(),
        note_id: NoteId::from_bytes([99; 16]),
    };
    fixture.catalog.note_entries.lock().unwrap().insert(
        (personal_space_id.clone(), pin_note_ref.note_id.clone()),
        CatalogNote {
            reference: pin_note_ref.clone(),
            lifecycle: Lifecycle::Active,
            facts: ResourceFacts {
                space: personal_space,
                class: DocClass::UserDoc,
                project: None,
                ancestor_folders: Vec::new(),
                space_ability: false,
                folder_write_locked: false,
                note: None,
            },
            fixed_memory: false,
        },
    );
    let pin_owner_rev = service
        .account(actor.clone(), owner.id.clone())
        .await
        .unwrap()
        .revision;
    let pin_cmd = AccountMutation {
        identity: command(&owner.id, &owner.id, 99, pin_owner_rev),
        input: SetContextPin {
            scope: ContextScope::Personal,
            expected: ControlRevision::ZERO,
            note: pin_note_ref,
            pinned: true,
        },
    };
    let pinned = service
        .set_context_pin(actor.clone(), pin_cmd.clone())
        .await
        .expect("initial set_context_pin must succeed");
    assert_eq!(pinned.revision.get(), pin_owner_rev.get() + 1);
    let tamper_pin_sql = if pg {
        "UPDATE v1_control.control_commands SET result_revision=expected WHERE target='set-context-pin'"
    } else {
        "UPDATE control_commands SET result_revision=expected WHERE target='set-context-pin'"
    };
    fixture.observer.execute(tamper_pin_sql).await;
    let pin_tampered = service
        .set_context_pin(actor.clone(), pin_cmd)
        .await
        .expect_err(
            "set-context-pin replay with stale result_revision == expected must fail closed",
        );
    assert!(
        matches!(
            pin_tampered,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidState
        ),
        "expected InvalidState on set-context-pin replay stale result_revision, got {pin_tampered:?}"
    );

    // Explicitly project-pinned callers must be rejected from space management
    // and from global/instance ability mutes even when targeting an unpinned Space.
    let personal_space = owner.personal_space.clone().expect("personal space");
    let pin_folder = FolderRef {
        space_id: personal_space.clone(),
        folder_id: FolderId::from_bytes([94; 16]),
    };
    let pinned_actor = AccountContext::new(
        actor.auth().restrict_to_project(&pin_folder).unwrap(),
        budget(),
    );
    assert!(pinned_actor.auth().is_explicitly_project_pinned());
    assert!(matches!(
        service
            .admit_space_management(pinned_actor.clone(), scope.clone())
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    let owner_rev = service
        .account(actor.clone(), owner.id.clone())
        .await
        .unwrap()
        .revision;
    assert!(matches!(
        service
            .set_ability_mute(
                pinned_actor.clone(),
                AccountMutation {
                    identity: command(&owner.id, &owner.id, 95, owner_rev),
                    input: SetAbilityMute {
                        ability: AbilityIdentity::System {
                            name: "research".into(),
                        },
                        muted: true,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));
    let instance_space = pinned_actor
        .auth()
        .instance_space()
        .cloned()
        .expect("instance space");
    assert!(matches!(
        service
            .set_ability_mute(
                pinned_actor,
                AccountMutation {
                    identity: command(&owner.id, &owner.id, 96, owner_rev),
                    input: SetAbilityMute {
                        ability: AbilityIdentity::Note {
                            note: NoteRef {
                                space_id: instance_space,
                                note_id: NoteId::from_bytes([96; 16]),
                            },
                        },
                        muted: true,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));

    drop(active_lease);
    drop(service);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_replaying_membership_change_receipt_does_not_refence_active_work() {
    replaying_membership_change_receipt_does_not_refence_active_work(false).await;
}

#[tokio::test]
async fn postgres_replaying_membership_change_receipt_does_not_refence_active_work() {
    replaying_membership_change_receipt_does_not_refence_active_work(true).await;
}
