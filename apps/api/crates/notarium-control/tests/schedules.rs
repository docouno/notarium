#[allow(dead_code)]
#[path = "support/provider.rs"]
mod provider;
#[allow(dead_code)]
mod support;
use notarium_control::{
    outbound::{NetworkPolicy, OutboundTransport},
    service::{
        AuthenticationMode, ControlService,
        provider::{ProviderConfig, ProviderService},
    },
    store::{TargetRecord, TargetTable},
};
use notarium_core::{
    DomainError,
    auth::*,
    classes::{AbilityKind, DocClass},
    error::{PortError, ValidationReason},
    ids::*,
    model::*,
    ports::{control::*, *},
    receipt::AccountCommandIdentity,
    value::Timestamp,
};
use provider::NoEgress;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, atomic::Ordering},
};
use support::*;

fn tick(ms: i64) -> Timestamp {
    Timestamp::parse(
        &chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .to_rfc3339(),
    )
    .unwrap()
}
fn scheduler() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
        budget: budget(),
    }
}
async fn identity(
    service: &ControlService,
    ctx: &AccountContext,
    key: u8,
) -> AccountCommandIdentity {
    let owner = ctx.auth().principal();
    command(
        owner,
        owner,
        key,
        service
            .account(ctx.clone(), owner.clone())
            .await
            .unwrap()
            .revision,
    )
}
async fn exercise(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "schedules").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new("schedule password fixture".into())),
            },
        )
        .await
        .unwrap();
    let token = bootstrap.session.unwrap().token;
    let auth = service
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    let ctx = AccountContext::new(auth, budget());
    let personal = service
        .list_spaces(ctx.clone(), ControlPageRequest::new(200, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap();
    let space_ctx =
        SpaceContext::new(ctx.auth().clone(), personal.history.clone(), budget()).unwrap();
    let role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "scheduled-guide".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([7; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: role.clone(),
            kind: AbilityKind::Role,
            name: "scheduled-guide".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
    let now = fixture.clock.0.load(Ordering::SeqCst);
    let definition = ScheduleDefinition {
        space: personal.space.id.clone(),
        project: None,
        title: "private schedule title".into(),
        init_prompt: "private initial prompt".into(),
        cron: "20 * * * * * *".into(),
        timezone: "UTC".into(),
        approved_role: role.clone(),
        limits: RunLimits::default(),
    };
    assert!(!format!("{definition:?}").contains("private"));
    let request = AccountMutation {
        identity: identity(&service, &ctx, 1).await,
        input: CreateSchedule {
            id: ScheduleId::from_bytes([1; 16]),
            definition: definition.clone(),
            approved_skills: vec![],
            next_slot: tick(now),
            paused: false,
        },
    };
    let created = service
        .create_schedule(ctx.clone(), request.clone())
        .await
        .unwrap()
        .value;
    let replay = service
        .create_schedule(ctx.clone(), request.clone())
        .await
        .unwrap()
        .value;
    assert_eq!(created.id, replay.id);
    let mut reused = request.clone();
    reused.input.definition.init_prompt.push('!');
    assert!(matches!(
        service.create_schedule(ctx.clone(), reused).await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
    // Reusing a committed CommandKey with an invalid cron must still return
    // IdempotencyKeyReused rather than failing pre-command validation.
    let mut reused_invalid = request.clone();
    reused_invalid.input.definition.cron = "not a cron".into();
    assert!(matches!(
        service.create_schedule(ctx.clone(), reused_invalid).await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
    // Idempotent replay of an already-committed create_schedule must succeed even
    // after deployment `schedule_limits` are tightened below the original limits.
    let tighter = ControlService::open(
        fixture.store.clone(),
        fixture.catalog.clone(),
        fixture.revoker.clone(),
        fixture.clock.clone(),
        notarium_control::service::ControlConfig {
            authentication: AuthenticationMode::Password,
            resource_uri: "https://resource.example/".into(),
            max_auth_spaces: 100,
            schedule_limits: RunLimits {
                max_steps: 5,
                max_tokens: 100_000,
                timeout_ms: 300_000,
            },
        },
        budget(),
    )
    .await
    .unwrap();
    let tightened_replay = tighter
        .create_schedule(ctx.clone(), request.clone())
        .await
        .expect("replaying committed create_schedule must succeed after tightening schedule_limits")
        .value;
    assert_eq!(tightened_replay.id, created.id);
    drop(tighter);
    let due = service
        .list_due_schedules(
            scheduler(),
            tick(now),
            ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(due.items.len(), 1);
    let sub_ms = Timestamp::parse(
        &chrono::DateTime::from_timestamp(now / 1000, 500_123)
            .unwrap()
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
    )
    .unwrap();
    assert_eq!(
        service
            .list_due_schedules(
                scheduler(),
                sub_ms,
                ControlPageRequest::new(1, None).unwrap(),
            )
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert!(
        service
            .list_due_schedules(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                    budget: budget()
                },
                tick(now),
                ControlPageRequest::new(1, None).unwrap()
            )
            .await
            .is_err()
    );
    assert_eq!(
        service
            .list_schedules(space_ctx.clone(), ControlPageRequest::new(1, None).unwrap())
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    let claim = ClaimSchedule {
        schedule: created.id.clone(),
        slot: tick(now),
        current_role: role.clone(),
        expected: created.revision,
    };
    let mut workers = Vec::new();
    for _ in 0..3 {
        let service = service.clone();
        let claim = claim.clone();
        workers.push(tokio::spawn(async move {
            service.claim_schedule(scheduler(), claim).await
        }));
    }
    let mut winner = None;
    let mut receipts = Vec::new();
    for worker in workers {
        match worker.await.unwrap().unwrap() {
            ScheduleClaim::Claimed {
                run,
                lease,
                schedule,
                context,
            } => {
                assert!(winner.is_none());
                winner = Some((run, lease, schedule, context));
            }
            ScheduleClaim::AlreadyClaimed(receipt) => receipts.push(receipt),
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(receipts.len(), 2);
    let (run, lease, advanced, keeper) = winner.unwrap();
    assert!(receipts.iter().all(|r| r.run == run && r.lease == lease));
    assert_eq!(keeper.auth().kind(), &PrincipalKind::Keeper(run.clone()));
    assert!(!keeper.auth().has_cap(Cap::AbilityWrite));
    assert_eq!(keeper.auth().spaces().len(), 2);
    assert!(keeper.auth().instance_space().is_some());
    assert_eq!(
        keeper
            .auth()
            .spaces()
            .get(&space_ctx.scope().space_id)
            .unwrap()
            .write_classes,
        BTreeSet::from([DocClass::AgentMemory])
    );
    let account_keeper = AccountContext::new(keeper.auth().clone(), budget());
    service.whoami(account_keeper.clone()).await.unwrap();
    assert!(
        service
            .account(account_keeper.clone(), ctx.auth().principal().clone())
            .await
            .is_err()
    );
    let restarted = fixture.service(AuthenticationMode::Password).await.unwrap();
    assert!(matches!(
        restarted
            .claim_schedule(scheduler(), claim.clone())
            .await
            .unwrap(),
        ScheduleClaim::AlreadyClaimed(_)
    ));
    assert_eq!(
        restarted
            .get_schedule_run(
                ScheduleRunContext::Scheduler(scheduler()),
                created.id.clone(),
                run.clone()
            )
            .await
            .unwrap()
            .status,
        ScheduleRunStatus::Claimed
    );
    assert_eq!(advanced.next_slot, Some(tick(now + 60_000)));
    fixture.clock.0.store(now + 60_000, Ordering::SeqCst);
    let (run2, lease2, keeper2) = match service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: created.id.clone(),
                slot: tick(now + 60_000),
                current_role: role.clone(),
                expected: advanced.revision,
            },
        )
        .await
        .unwrap()
    {
        ScheduleClaim::Claimed {
            run,
            lease,
            context,
            ..
        } => (run, lease, context),
        other => panic!("{other:?}"),
    };
    service.whoami(account_keeper.clone()).await.unwrap(); // Cursor advance does not revoke run 1.
    let current = service
        .get_schedule(space_ctx.clone(), created.id.clone())
        .await
        .unwrap();
    assert_eq!(current.config_revision, created.config_revision);
    let terminal = ScheduleResult {
        schedule: created.id.clone(),
        run: run.clone(),
        lease,
        outcome: ScheduleOutcome::Succeeded,
    };
    let receipt = service
        .record_schedule_result(scheduler(), terminal.clone())
        .await
        .unwrap();
    assert_eq!(
        receipt.status,
        ScheduleRunStatus::Terminal(ScheduleOutcome::Succeeded)
    );
    assert_eq!(
        service
            .record_schedule_result(scheduler(), terminal.clone())
            .await
            .unwrap(),
        receipt
    );
    assert!(service.whoami(account_keeper.clone()).await.is_err());
    service
        .whoami(AccountContext::new(keeper2.auth().clone(), budget()))
        .await
        .unwrap();
    assert_eq!(
        service
            .get_schedule(space_ctx.clone(), created.id.clone())
            .await
            .unwrap()
            .revision,
        current.revision
    );
    let mut bad = terminal;
    bad.outcome = ScheduleOutcome::Failed;
    assert!(
        service
            .record_schedule_result(scheduler(), bad)
            .await
            .is_err()
    );
    let runs = service
        .list_schedule_runs(
            ScheduleRunContext::Owner(Box::new(ctx.clone())),
            created.id.clone(),
            ControlPageRequest::new(1, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(runs.items[0].run, run);
    let runs2 = service
        .list_schedule_runs(
            ScheduleRunContext::Owner(Box::new(ctx.clone())),
            created.id.clone(),
            ControlPageRequest::new(1, runs.continuation).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(runs2.items[0].run, run2);
    let space_reads_before_live = fixture.catalog.space_reads.load(Ordering::SeqCst);
    assert_eq!(
        service
            .episode_project_hint(
                AccountContext::new(keeper2.auth().clone(), budget()),
                notarium_core::ids::EpisodeId::from_bytes([99; 16]),
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound)),
        "live Keeper calling episode_project_hint must get ResourceNotFound"
    );
    assert_eq!(
        fixture.catalog.space_reads.load(Ordering::SeqCst),
        space_reads_before_live,
        "live Keeper episode_project_hint must perform zero Canonical space reads"
    );
    // Live Keeper with a real approved in-app provider attachment must pass
    // provider revalidation while unexpired (returning ResourceNotFound on a
    // missing episode) and fail closed with AuthenticationFailed (never leaking
    // Provider::Unavailable) with 0 Canonical reads once the attachment expires
    // while the Keeper lease itself is still live.
    let provider_svc = ProviderService::new(
        service.clone(),
        provider::keyring(&mut fixture).await,
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        Arc::new(NoEgress),
        ProviderConfig::default(),
    )
    .unwrap();
    let keeper2_space = keeper2.scope().space_id.clone();
    let live_res_id = ProviderResourceId::from_bytes([0xE1; 16]);
    let live_model_id = ModelProfileId::from_bytes([0xE2; 16]);
    let created_res = provider_svc
        .create_resource(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 91).await,
                input: ProviderResourceSpec {
                    id: live_res_id.clone(),
                    name: "keeper-expiry-provider".into(),
                    wire: ProviderWireKind::OpenaiCompatible,
                    base_url: "https://provider.example/v1".into(),
                    credential: None,
                    headers: vec![],
                    limits: ProviderLimits::default(),
                    timeout_ms: 10_000,
                },
            },
        )
        .await
        .unwrap();
    provider_svc
        .put_model(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 92).await,
                input: PutProviderModel {
                    resource: live_res_id.clone(),
                    expected: created_res.value.revision,
                    model: ProviderModelSpec {
                        id: live_model_id.clone(),
                        wire_name: "gpt-keeper-test".into(),
                        kind: ProviderModelKind::Completion,
                        accounting: TokenAccountingProfile::ConservativeModelCapV1,
                        max_input_tokens: 8192,
                        max_output_tokens: 1024,
                        tools: true,
                    },
                    default: true,
                },
            },
        )
        .await
        .unwrap();
    let clock_before_expiry = fixture.clock.0.load(Ordering::SeqCst);
    let attachment_expires_at = clock_before_expiry + 10_000;
    let att = provider_svc
        .request_attachment(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 93).await,
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([0xE3; 16]),
                    expected: None,
                    resource: live_res_id.clone(),
                    resource_consent_epoch: created_res.value.consent_epoch + 1,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: ctx.auth().principal().clone(),
                        space: keeper2_space.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                    expires_at_ms: Some(attachment_expires_at),
                },
            },
        )
        .await
        .unwrap()
        .value;
    if att.state != ProviderAttachmentState::Approved {
        provider_svc
            .approve_attachment(
                ctx.clone(),
                AccountMutation {
                    identity: identity(&service, &ctx, 94).await,
                    input: ApproveProviderAttachment {
                        id: att.id,
                        expected: att.revision,
                        resource_consent_epoch: att.resource_consent_epoch,
                        credential_consent_epoch: att.credential_consent_epoch,
                        consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                            classes: BTreeSet::from([DocClass::UserDoc]),
                        }),
                    },
                },
            )
            .await
            .unwrap();
    }
    let keeper2_iap = keeper2
        .auth()
        .for_in_app_provider(
            InAppProviderScope {
                provider: live_res_id,
                model: live_model_id,
                primary_space: keeper2_space.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc]),
            },
            BTreeMap::from([(
                keeper2_space,
                ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let space_reads_before_live_iap = fixture.catalog.space_reads.load(Ordering::SeqCst);
    assert_eq!(
        service
            .episode_project_hint(
                AccountContext::new(keeper2_iap.clone(), budget()),
                notarium_core::ids::EpisodeId::from_bytes([99; 16]),
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound)),
        "live Keeper with unexpired approved IAP attachment must pass provider revalidation"
    );
    assert_eq!(
        fixture.catalog.space_reads.load(Ordering::SeqCst),
        space_reads_before_live_iap,
        "unexpired Keeper IAP episode_project_hint must perform zero Canonical reads"
    );
    // Advance clock past attachment expiry while Keeper lease (300s) remains live.
    fixture
        .clock
        .0
        .store(attachment_expires_at + 1, Ordering::SeqCst);
    let space_reads_before_expired_iap = fixture.catalog.space_reads.load(Ordering::SeqCst);
    assert_eq!(
        service
            .episode_project_hint(
                AccountContext::new(keeper2_iap, budget()),
                notarium_core::ids::EpisodeId::from_bytes([99; 16]),
            )
            .await,
        Err(PortError::Domain(DomainError::AuthenticationFailed)),
        "Keeper whose approved IAP attachment expired must fail closed with AuthenticationFailed"
    );
    assert_eq!(
        fixture.catalog.space_reads.load(Ordering::SeqCst),
        space_reads_before_expired_iap,
        "Keeper expired IAP provider-revalidation failure must perform zero Canonical reads"
    );
    // Restore clock before continuing the rest of the lifecycle timeline.
    fixture.clock.0.store(clock_before_expiry, Ordering::SeqCst);
    let update = AccountMutation {
        identity: identity(&service, &ctx, 2).await,
        input: UpdateSchedule {
            schedule: created.id.clone(),
            expected: current.revision,
            definition: definition.clone(),
            approved_skills: None,
            next_slot: current.next_slot,
            paused: true,
        },
    };
    let cancelled = Cancellation::default();
    let registration = fixture
        .revoker
        .register(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                budget: budget(),
            },
            vec![VersionedSelector::new(
                RevocationSelector::Schedule(created.id.clone()),
                created.config_revision.get(),
            )],
            cancelled.clone(),
        )
        .await
        .unwrap();
    fixture.catalog.ability_entries.lock().unwrap()[0].healthy = false;
    let paused = service
        .update_schedule(ctx.clone(), update.clone())
        .await
        .unwrap()
        .value;
    assert!(cancelled.is_cancelled());
    assert!(registration.check().is_err());
    drop(registration);
    fixture.catalog.ability_entries.lock().unwrap()[0].healthy = true;
    assert_eq!(paused.paused_reason, Some(SchedulePauseReason::Manual));
    assert!(
        service
            .whoami(AccountContext::new(keeper2.auth().clone(), budget()))
            .await
            .is_err()
    );
    let space_reads_before_paused = fixture.catalog.space_reads.load(Ordering::SeqCst);
    assert_eq!(
        service
            .episode_project_hint(
                AccountContext::new(keeper2.auth().clone(), budget()),
                notarium_core::ids::EpisodeId::from_bytes([99; 16]),
            )
            .await,
        Err(PortError::Domain(DomainError::AuthenticationFailed)),
        "paused Keeper calling episode_project_hint must fail closed with AuthenticationFailed"
    );
    assert_eq!(
        fixture.catalog.space_reads.load(Ordering::SeqCst),
        space_reads_before_paused,
        "paused Keeper episode_project_hint must perform zero Canonical space reads"
    );
    service.update_schedule(ctx.clone(), update).await.unwrap();
    let resumed = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 3).await,
                input: UpdateSchedule {
                    schedule: created.id.clone(),
                    expected: paused.revision,
                    definition: definition.clone(),
                    approved_skills: None,
                    next_slot: Some(tick(now + 120_000)),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    fixture.clock.0.store(now + 120_000, Ordering::SeqCst);
    fixture.catalog.ability_entries.lock().unwrap()[0]
        .reference
        .revision = RevisionId::from_bytes([8; 16]);
    let changed = service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: created.id.clone(),
                slot: tick(now + 120_000),
                current_role: role.clone(),
                expected: resumed.revision,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        changed,
        ScheduleClaim::Paused(SchedulePauseReason::RoleChanged)
    ));
    assert!(
        service
            .list_due_schedules(
                scheduler(),
                tick(now + 120_000),
                ControlPageRequest::new(200, None).unwrap()
            )
            .await
            .unwrap()
            .items
            .is_empty()
    );
    fixture.catalog.ability_entries.lock().unwrap()[0].reference = role.clone();
    let changed = service
        .get_schedule(space_ctx.clone(), created.id.clone())
        .await
        .unwrap();
    let active = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 4).await,
                input: UpdateSchedule {
                    schedule: created.id.clone(),
                    expected: changed.revision,
                    definition: definition.clone(),
                    approved_skills: None,
                    next_slot: Some(tick(now + 120_000)),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let (run3, lease3, keeper3) = match service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: created.id.clone(),
                slot: tick(now + 120_000),
                current_role: role.clone(),
                expected: active.revision,
            },
        )
        .await
        .unwrap()
    {
        ScheduleClaim::Claimed {
            run,
            lease,
            context,
            ..
        } => (run, lease, context),
        other => panic!("{other:?}"),
    };
    fixture.clock.0.store(now + 480_000, Ordering::SeqCst);
    assert!(
        service
            .whoami(AccountContext::new(keeper3.auth().clone(), budget()))
            .await
            .is_err()
    );
    // Audit can finish expired or invalidated runs; no schedule cursor changes.
    let before_delete = service
        .get_schedule(space_ctx.clone(), created.id.clone())
        .await
        .unwrap();
    let delete = AccountMutation {
        identity: identity(&service, &ctx, 5).await,
        input: DeleteSchedule {
            schedule: created.id.clone(),
            expected: before_delete.revision,
        },
    };
    service
        .delete_schedule(ctx.clone(), delete.clone())
        .await
        .unwrap();
    service.delete_schedule(ctx.clone(), delete).await.unwrap();
    assert!(
        service
            .get_schedule(space_ctx.clone(), created.id.clone())
            .await
            .is_err()
    );
    let wrong = ScheduleResult {
        schedule: created.id.clone(),
        run: run3.clone(),
        lease: LeaseEpoch::new(2).unwrap(),
        outcome: ScheduleOutcome::Unknown,
    };
    assert!(
        service
            .record_schedule_result(scheduler(), wrong)
            .await
            .is_err()
    );
    service
        .record_schedule_result(
            scheduler(),
            ScheduleResult {
                schedule: created.id.clone(),
                run: run2,
                lease: lease2,
                outcome: ScheduleOutcome::Failed,
            },
        )
        .await
        .unwrap();
    service
        .record_schedule_result(
            scheduler(),
            ScheduleResult {
                schedule: created.id.clone(),
                run: run3,
                lease: lease3,
                outcome: ScheduleOutcome::Unknown,
            },
        )
        .await
        .unwrap();
    let persisted = fixture
        .observer
        .count("SELECT next_slot_utc_ms FROM agent_schedules LIMIT 1")
        .await;
    assert_eq!(persisted, now + 180_000);
    assert_eq!(
        fixture
            .observer
            .text("SELECT init_prompt FROM agent_schedules LIMIT 1")
            .await,
        ""
    );
    assert!(!fixture.revoker.calls.lock().unwrap().is_empty());
    // Invalid parser input, sub-minute cron, and over-budget runs cannot create rows.
    for (i, mut def) in [
        (6, definition.clone()),
        (7, definition.clone()),
        (8, definition.clone()),
        (9, definition),
    ]
    .into_iter()
    {
        match i {
            6 => def.timezone = "invalid/zone".into(),
            7 => def.cron = "every day".into(),
            8 => def.limits.max_steps = 1001,
            _ => def.cron = "* * * * * * *".into(),
        }
        assert!(
            service
                .create_schedule(
                    ctx.clone(),
                    AccountMutation {
                        identity: identity(&service, &ctx, i).await,
                        input: CreateSchedule {
                            id: ScheduleId::from_bytes([i; 16]),
                            definition: def,
                            approved_skills: vec![],
                            next_slot: tick(now),
                            paused: false
                        }
                    }
                )
                .await
                .is_err()
        );
    }
    authority_changes(&mut fixture, &service, ctx, token.expose(), role).await;
    drop(restarted);
    drop(service);
    fixture.close().await;
}
async fn authority_changes(
    fixture: &mut Fixture,
    service: &ControlService,
    mut ctx: AccountContext,
    token: &str,
    role: AbilityRef,
) {
    let other = service
        .create_account(
            ctx.clone(),
            AccountMutation {
                identity: identity(service, &ctx, 30).await,
                input: NewAccount {
                    username: "successor".into(),
                    email: None,
                    display_name: "Successor".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let shared = service
        .create_space(
            ctx.clone(),
            AccountMutation {
                identity: identity(service, &ctx, 31).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([30; 16]),
                    kind: SpaceKind::Shared,
                    name: "Scheduled workspace".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    ctx = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, token))
            .await
            .unwrap(),
        budget(),
    );
    let management =
        SpaceContext::new(ctx.auth().clone(), shared.history.clone(), budget()).unwrap();
    let membership = service
        .change_membership(
            management.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([32; 16]),
                member: other.id,
                role: Some(SpaceRole::Owner),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();
    let project = FolderRef {
        space_id: shared.space.id.clone(),
        folder_id: FolderId::from_bytes([30; 16]),
    };
    fixture.catalog.project_entries.lock().unwrap().insert(
        (project.space_id.clone(), project.folder_id.clone()),
        project_info(project.clone(), "Scheduled project", "scheduled-project"),
    );
    let now = fixture.clock.0.load(Ordering::SeqCst);
    let definition = ScheduleDefinition {
        space: shared.space.id.clone(),
        project: Some(project.clone()),
        title: "Scope checks".into(),
        init_prompt: "Inspect project memory".into(),
        cron: "20 * * * * * *".into(),
        timezone: "UTC".into(),
        approved_role: role.clone(),
        limits: RunLimits::default(),
    };
    let created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(service, &ctx, 33).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([30; 16]),
                    definition,
                    approved_skills: vec![],
                    next_slot: tick(now),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let (run, lease, advanced, keeper) = match service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: created.id.clone(),
                slot: tick(now),
                current_role: role.clone(),
                expected: created.revision,
            },
        )
        .await
        .unwrap()
    {
        ScheduleClaim::Claimed {
            run,
            lease,
            schedule,
            context,
        } => (run, lease, schedule, context),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        keeper
            .auth()
            .spaces()
            .get(&shared.space.id)
            .unwrap()
            .project_root,
        Some(project.folder_id)
    );
    let account = AccountContext::new(keeper.auth().clone(), budget());
    service.whoami(account.clone()).await.unwrap();
    fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get_mut(&shared.space.id)
        .unwrap()
        .2
        .history
        .incarnation = HistoryIncarnation::from_bytes([99; 16]);
    assert!(service.whoami(account.clone()).await.is_err());
    fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get_mut(&shared.space.id)
        .unwrap()
        .2
        .history = shared.history.clone();
    service.whoami(account.clone()).await.unwrap();
    service
        .change_membership(
            management,
            MembershipChange {
                command: CommandKey::from_bytes([34; 16]),
                member: ctx.auth().principal().clone(),
                role: Some(SpaceRole::Viewer),
                expected: membership.revision,
            },
        )
        .await
        .unwrap();
    assert!(service.whoami(account).await.is_err());
    fixture.clock.0.store(now + 60_000, Ordering::SeqCst);
    assert!(matches!(
        service
            .claim_schedule(
                scheduler(),
                ClaimSchedule {
                    schedule: created.id.clone(),
                    slot: tick(now + 60_000),
                    current_role: role.clone(),
                    expected: advanced.revision
                }
            )
            .await
            .unwrap(),
        ScheduleClaim::Paused(SchedulePauseReason::OwnerRevoked)
    ));
    service
        .record_schedule_result(
            scheduler(),
            ScheduleResult {
                schedule: created.id,
                run,
                lease,
                outcome: ScheduleOutcome::Unknown,
            },
        )
        .await
        .unwrap();
    // Scheduled credentials are independent of session expiry, but account
    // credential resets revoke their pinned auth version too.
    let owner = service
        .account(ctx.clone(), ctx.auth().principal().clone())
        .await
        .unwrap();
    let definition = ScheduleDefinition {
        space: owner.personal_space.unwrap(),
        project: None,
        title: "Auth version check".into(),
        init_prompt: "Inspect memory".into(),
        cron: "20 * * * * * *".into(),
        timezone: "UTC".into(),
        approved_role: role.clone(),
        limits: RunLimits::default(),
    };
    let created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(service, &ctx, 35).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([31; 16]),
                    definition,
                    approved_skills: vec![],
                    next_slot: tick(now + 60_000),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let keeper = match service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: created.id,
                slot: tick(now + 60_000),
                current_role: role,
                expected: created.revision,
            },
        )
        .await
        .unwrap()
    {
        ScheduleClaim::Claimed { context, .. } => context,
        other => panic!("{other:?}"),
    };
    service
        .whoami(AccountContext::new(keeper.auth().clone(), budget()))
        .await
        .unwrap();
    service
        .change_password(
            ctx.clone(),
            ChangePassword {
                account: ctx.auth().principal().clone(),
                current: Some(SecretString::new("schedule password fixture".into())),
                replacement: SecretString::new("replacement schedule password".into()),
                expected: service
                    .account(ctx.clone(), ctx.auth().principal().clone())
                    .await
                    .unwrap()
                    .revision,
            },
        )
        .await
        .unwrap();
    assert!(
        service
            .whoami(AccountContext::new(keeper.auth().clone(), budget()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sqlite_schedule_claims_and_authority() {
    exercise(false).await;
}
#[tokio::test]
async fn postgres_schedule_claims_and_authority() {
    exercise(true).await;
}

async fn role_placement_scope_and_run_inspection_access(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "schedules_role_scope").await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let boot = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: Some("owner@example.test".into()),
                display_name: "Owner".into(),
                password: Some(SecretString::new("schedule scope fixture password".into())),
            },
        )
        .await
        .unwrap();
    let raw_token = boot.session.unwrap().token;
    let mut aw_ev = evidence(AuthEvidenceKind::Session, raw_token.expose());
    aw_ev.evidence = aw_ev.evidence.with_ability_write();
    let ctx = AccountContext::new(control.resolve(aw_ev).await.unwrap(), budget());

    let shared_a = control
        .create_space(
            ctx.clone(),
            AccountMutation {
                identity: identity(&control, &ctx, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([31; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared A".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let shared_b = control
        .create_space(
            ctx.clone(),
            AccountMutation {
                identity: identity(&control, &ctx, 2).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([32; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared B".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let mut aw_ev = evidence(AuthEvidenceKind::Session, raw_token.expose());
    aw_ev.evidence = aw_ev.evidence.with_ability_write();
    let ctx = AccountContext::new(control.resolve(aw_ev).await.unwrap(), budget());

    let project_a1 = FolderRef {
        space_id: shared_a.space.id.clone(),
        folder_id: FolderId::from_bytes([41; 16]),
    };
    let project_a2 = FolderRef {
        space_id: shared_a.space.id.clone(),
        folder_id: FolderId::from_bytes([42; 16]),
    };
    let project_b = FolderRef {
        space_id: shared_b.space.id.clone(),
        folder_id: FolderId::from_bytes([43; 16]),
    };
    for (proj, title) in [
        (&project_a1, "Project A1"),
        (&project_a2, "Project A2"),
        (&project_b, "Project B"),
    ] {
        fixture.catalog.project_entries.lock().unwrap().insert(
            (proj.space_id.clone(), proj.folder_id.clone()),
            project_info(
                proj.clone(),
                title,
                title.to_ascii_lowercase().replace(' ', "-"),
            ),
        );
    }

    let seed_role =
        |space: &Space, scope: AbilityScope, id: u8, name: &str, ancestors: Vec<FolderId>| {
            let note = NoteRef {
                space_id: space.id.clone(),
                note_id: NoteId::from_bytes([id; 16]),
            };
            let reference = AbilityRef {
                identity: AbilityIdentity::Note { note: note.clone() },
                scope,
                revision: RevisionId::from_bytes([id; 16]),
            };
            fixture
                .catalog
                .ability_entries
                .lock()
                .unwrap()
                .push(AbilitySummary {
                    reference: reference.clone(),
                    kind: AbilityKind::Role,
                    name: name.into(),
                    description: None,
                    healthy: true,
                    lifecycle: Lifecycle::Active,
                    skill_links: vec![],
                    metadata: None,
                });
            fixture.catalog.note_entries.lock().unwrap().insert(
                (space.id.clone(), note.note_id.clone()),
                CatalogNote {
                    reference: note.clone(),
                    lifecycle: Lifecycle::Active,
                    facts: ResourceFacts {
                        space: space.clone(),
                        class: DocClass::Skill,
                        project: match &reference.scope {
                            AbilityScope::Project(project) => Some(project.folder_id.clone()),
                            _ => None,
                        },
                        ancestor_folders: ancestors,
                        space_ability: false,
                        folder_write_locked: false,
                        note: Some(note.note_id),
                    },
                    fixed_memory: false,
                },
            );
            reference
        };

    let role_pa1 = seed_role(
        &shared_a.space,
        AbilityScope::Project(project_a1.clone()),
        50,
        "role-pa1",
        vec![project_a1.folder_id.clone()],
    );
    let role_space_a = seed_role(
        &shared_a.space,
        AbilityScope::Space(shared_a.space.id.clone()),
        51,
        "role-space-a",
        vec![],
    );

    // Role placement scope enforced in episodes.
    let ep_id = EpisodeId::from_bytes([70; 16]);
    control
        .start_or_resume_episode(
            ctx.clone(),
            AccountMutation {
                identity: identity(&control, &ctx, 3).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: ep_id.clone(),
                        name: Some("scope-ep".into()),
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();

    for bad_project in [None, Some(project_a2.clone()), Some(project_b.clone())] {
        let err = control
            .update_episode(
                ctx.clone(),
                AccountMutation {
                    identity: identity(&control, &ctx, 4).await,
                    input: EpisodeMutation::Full(EpisodeUpdate {
                        episode: ep_id.clone(),
                        name: Some("scope-ep".into()),
                        active_role: Some(role_pa1.clone()),
                        project_hint: bad_project,
                    }),
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            PortError::Domain(DomainError::ResourceNotFound)
        ));
    }
    let cross_space_err = control
        .update_episode(
            ctx.clone(),
            AccountMutation {
                identity: identity(&control, &ctx, 5).await,
                input: EpisodeMutation::Full(EpisodeUpdate {
                    episode: ep_id.clone(),
                    name: Some("scope-ep".into()),
                    active_role: Some(role_space_a.clone()),
                    project_hint: Some(project_b),
                }),
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        cross_space_err,
        PortError::Domain(DomainError::ResourceNotFound)
    ));

    let updated_ep = control
        .update_episode(
            ctx.clone(),
            AccountMutation {
                identity: identity(&control, &ctx, 6).await,
                input: EpisodeMutation::Full(EpisodeUpdate {
                    episode: ep_id,
                    name: Some("scope-ep".into()),
                    active_role: Some(role_pa1.clone()),
                    project_hint: Some(project_a1.clone()),
                }),
            },
        )
        .await
        .unwrap()
        .value;
    assert_eq!(updated_ep.active_role, Some(role_pa1.clone()));

    // Space-wide schedule (`project: None`) rejects project-scoped role `role_pa1`.
    let now_ts = Timestamp::parse("2023-11-14T22:15:00Z").unwrap();
    let bad_sched = control
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&control, &ctx, 7).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([71; 16]),
                    definition: ScheduleDefinition {
                        space: shared_a.space.id.clone(),
                        project: None,
                        title: "Project role on space schedule".into(),
                        init_prompt: "Check".into(),
                        cron: "0 */5 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: role_pa1.clone(),
                        limits: RunLimits::default(),
                    },
                    approved_skills: vec![],
                    next_slot: now_ts,
                    paused: false,
                },
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        bad_sched,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::InvalidState
    ));

    // Project-pinned schedule claimed -> Keeper inspects its own run via revalidated read,
    // while narrowed credentials outside the target Space or project receive ResourceNotFound.
    let good_sched_id = ScheduleId::from_bytes([72; 16]);
    control
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&control, &ctx, 8).await,
                input: CreateSchedule {
                    id: good_sched_id.clone(),
                    definition: ScheduleDefinition {
                        space: shared_a.space.id.clone(),
                        project: Some(project_a1.clone()),
                        title: "Project A1 schedule".into(),
                        init_prompt: "Check".into(),
                        cron: "0 */5 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: role_pa1.clone(),
                        limits: RunLimits::default(),
                    },
                    approved_skills: vec![],
                    next_slot: Timestamp::parse("2023-11-14T22:15:00Z").unwrap(),
                    paused: false,
                },
            },
        )
        .await
        .unwrap();
    fixture.clock.0.store(1_700_000_100_000, Ordering::SeqCst);
    let (claimed_run, keeper_space_ctx) = match control
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: good_sched_id.clone(),
                slot: Timestamp::parse("2023-11-14T22:15:00Z").unwrap(),
                current_role: role_pa1,
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap()
    {
        ScheduleClaim::Claimed { run, context, .. } => (run, context),
        other => panic!("expected Claimed, got {other:?}"),
    };
    let keeper_owner_ctx = ScheduleRunContext::Owner(Box::new(AccountContext::new(
        keeper_space_ctx.auth().clone(),
        budget(),
    )));
    let run_receipt = control
        .get_schedule_run(keeper_owner_ctx, good_sched_id.clone(), claimed_run.clone())
        .await
        .unwrap();
    assert_eq!(run_receipt.run, claimed_run);

    // A Keeper auth context pinned to a different AgentRunId for the same schedule
    // must NOT read another run's receipt.
    let foreign_run_keeper_auth = ctx
        .auth()
        .for_keeper(
            AgentRunId::from_bytes([74; 16]),
            shared_a.space.id.clone(),
            Some(project_a1.folder_id.clone()),
            BTreeSet::new(),
        )
        .unwrap();
    let foreign_run_err = control
        .get_schedule_run(
            ScheduleRunContext::Owner(Box::new(AccountContext::new(
                foreign_run_keeper_auth,
                budget(),
            ))),
            good_sched_id.clone(),
            claimed_run.clone(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        foreign_run_err,
        PortError::Domain(DomainError::ResourceNotFound)
    ));

    let pat_shared_b = ctx
        .auth()
        .for_pat(BTreeMap::from([(
            shared_b.space.id.clone(),
            ctx.auth().spaces().get(&shared_b.space.id).unwrap().clone(),
        )]))
        .unwrap();
    let narrowed_err = control
        .list_schedule_runs(
            ScheduleRunContext::Owner(Box::new(AccountContext::new(pat_shared_b, budget()))),
            good_sched_id.clone(),
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        narrowed_err,
        PortError::Domain(DomainError::ResourceNotFound)
    ));

    let wrong_proj_auth = ctx
        .auth()
        .for_keeper(
            AgentRunId::from_bytes([73; 16]),
            shared_a.space.id.clone(),
            Some(project_a2.folder_id.clone()),
            BTreeSet::new(),
        )
        .unwrap();
    let wrong_proj_err = control
        .get_schedule_run(
            ScheduleRunContext::Owner(Box::new(AccountContext::new(wrong_proj_auth, budget()))),
            good_sched_id,
            claimed_run,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        wrong_proj_err,
        PortError::Domain(DomainError::ResourceNotFound)
    ));

    // An ordinary schedule owner can review and explicitly approve current
    // dependency tips without authority to edit the Role or Skill.
    let interactive = AccountContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, raw_token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    assert!(!interactive.auth().has_cap(Cap::AbilityWrite));
    let skill = seed_role(
        &shared_a.space,
        AbilityScope::Space(shared_a.space.id.clone()),
        63,
        "schedule-skill",
        vec![],
    );
    let skill_note = skill.note_ref().unwrap().clone();
    {
        let mut abilities = fixture.catalog.ability_entries.lock().unwrap();
        abilities
            .iter_mut()
            .find(|entry| entry.reference == skill)
            .unwrap()
            .kind = AbilityKind::Skill;
        abilities
            .iter_mut()
            .find(|entry| entry.reference == role_space_a)
            .unwrap()
            .skill_links = vec![AbilitySkillLink::Note {
            space_id: Some(skill_note.space_id.clone()),
            note_id: skill_note.note_id.clone(),
        }];
    }
    let selection = ScheduleAbilitySelection {
        space: shared_a.space.id.clone(),
        project: Some(project_a1.clone()),
        role: role_space_a.identity.clone(),
    };
    let reviewed = control
        .schedule_ability_candidate(interactive.clone(), selection.clone())
        .await
        .unwrap();
    assert_eq!(reviewed.approved_skills, vec![skill.clone()]);
    let id = ScheduleId::from_bytes([78; 16]);
    let definition = ScheduleDefinition {
        space: selection.space.clone(),
        project: selection.project.clone(),
        title: "Review project memory".into(),
        init_prompt: "Review".into(),
        cron: "0 */5 * * * *".into(),
        timezone: "UTC".into(),
        approved_role: reviewed.approved_role.clone(),
        limits: RunLimits::default(),
    };
    let created = control
        .create_schedule(
            interactive.clone(),
            AccountMutation {
                identity: command(
                    interactive.auth().principal(),
                    interactive.auth().principal(),
                    91,
                    reviewed.account_revision,
                ),
                input: CreateSchedule {
                    id: id.clone(),
                    definition: definition.clone(),
                    approved_skills: reviewed.approved_skills,
                    next_slot: now_ts,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let next_slot = Timestamp::parse("2023-11-14T22:20:00Z").unwrap();
    let first = control
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: id.clone(),
                slot: now_ts,
                current_role: role_space_a.clone(),
                expected: created.revision,
            },
        )
        .await
        .unwrap();
    let ScheduleClaim::Claimed {
        run,
        lease,
        schedule: advanced,
        context,
    } = first
    else {
        panic!("approved run was not claimed");
    };
    let log_a1 = context.auth().keeper_log().unwrap().clone();
    assert!(context.auth().readonly_abilities().contains(&skill_note));
    control
        .record_schedule_result(
            scheduler(),
            ScheduleResult {
                schedule: id.clone(),
                run: run.clone(),
                lease,
                outcome: ScheduleOutcome::Succeeded,
            },
        )
        .await
        .unwrap();

    let change_skill = |revision: u8| {
        let mut abilities = fixture.catalog.ability_entries.lock().unwrap();
        let reference = &mut abilities
            .iter_mut()
            .find(|entry| entry.reference.identity == skill.identity)
            .unwrap()
            .reference;
        reference.revision = RevisionId::from_bytes([revision; 16]);
        reference.clone()
    };
    let skill2 = change_skill(64);
    fixture
        .clock
        .0
        .store(next_slot.unix_seconds() * 1000, Ordering::SeqCst);
    assert!(matches!(
        control
            .claim_schedule(
                scheduler(),
                ClaimSchedule {
                    schedule: id.clone(),
                    slot: next_slot,
                    current_role: role_space_a.clone(),
                    expected: advanced.revision,
                }
            )
            .await
            .unwrap(),
        ScheduleClaim::Paused(SchedulePauseReason::RoleChanged)
    ));

    let scope_ctx = SpaceContext::new(
        interactive.auth().clone(),
        shared_a.history.clone(),
        budget(),
    )
    .unwrap();
    let paused = control.get_schedule(scope_ctx, id.clone()).await.unwrap();
    let selection = ScheduleAbilitySelection {
        project: Some(project_a2.clone()),
        ..selection
    };
    let reviewed = control
        .schedule_ability_candidate(interactive.clone(), selection.clone())
        .await
        .unwrap();
    assert_eq!(reviewed.approved_skills, vec![skill2]);
    let skill3 = change_skill(65);
    let mut definition = definition;
    definition.project = Some(project_a2.clone());
    let update = |key, reviewed: ScheduleAbilityCandidate| AccountMutation {
        identity: command(
            interactive.auth().principal(),
            interactive.auth().principal(),
            key,
            reviewed.account_revision,
        ),
        input: UpdateSchedule {
            schedule: id.clone(),
            expected: paused.revision,
            definition: definition.clone(),
            approved_skills: Some(reviewed.approved_skills),
            next_slot: paused.next_slot,
            paused: false,
        },
    };
    assert!(
        control
            .update_schedule(interactive.clone(), update(92, reviewed))
            .await
            .is_err()
    );
    let reviewed = control
        .schedule_ability_candidate(interactive.clone(), selection)
        .await
        .unwrap();
    assert_eq!(reviewed.approved_skills, vec![skill3.clone()]);
    let reapproved = control
        .update_schedule(interactive.clone(), update(93, reviewed))
        .await
        .unwrap()
        .value;
    assert_eq!(reapproved.approved_skills, vec![skill3]);
    let second = control
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: id.clone(),
                slot: next_slot,
                current_role: role_space_a,
                expected: reapproved.revision,
            },
        )
        .await
        .unwrap();
    let ScheduleClaim::Claimed {
        run: second,
        context,
        ..
    } = second
    else {
        panic!("reapproved run was not claimed");
    };
    assert_ne!(context.auth().keeper_log(), Some(&log_a1));
    assert!(matches!(
        control
            .get_schedule_run(
                ScheduleRunContext::Owner(Box::new(AccountContext::new(
                    context.auth().clone(),
                    budget(),
                ))),
                id.clone(),
                run.clone(),
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    let keeper_runs = control
        .list_schedule_runs(
            ScheduleRunContext::Owner(Box::new(AccountContext::new(
                context.auth().clone(),
                budget(),
            ))),
            id.clone(),
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        keeper_runs
            .items
            .iter()
            .map(|r| r.run.clone())
            .collect::<Vec<_>>(),
        vec![second.clone()],
        "Keeper run listing must only return its own run"
    );
    let mut project_a2_grant = interactive
        .auth()
        .spaces()
        .get(&shared_a.space.id)
        .unwrap()
        .clone();
    project_a2_grant.project_root = Some(project_a2.folder_id.clone());
    let project_a2_pat = interactive
        .auth()
        .for_pat(BTreeMap::from([(
            shared_a.space.id.clone(),
            project_a2_grant,
        )]))
        .unwrap();
    let project_reader =
        ScheduleRunContext::Owner(Box::new(AccountContext::new(project_a2_pat, budget())));
    let old = control
        .get_schedule_run(project_reader.clone(), id, run)
        .await
        .unwrap();
    assert!(
        old.keeper_log.is_none(),
        "the project grant cannot disclose the former project's log"
    );

    let expired_at = next_slot.unix_seconds() * 1000 + 300_000;
    fixture.clock.0.store(expired_at, Ordering::SeqCst);
    let expired = control
        .list_expired_schedule_runs(
            scheduler(),
            tick(expired_at),
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap();
    let second = expired
        .items
        .into_iter()
        .find(|item| item.run == second)
        .unwrap();
    assert_eq!(second.keeper_log.as_ref(), context.auth().keeper_log());
    control
        .record_schedule_result(
            scheduler(),
            ScheduleResult {
                schedule: second.schedule.clone(),
                run: second.run,
                lease: second.lease,
                outcome: ScheduleOutcome::Unknown,
            },
        )
        .await
        .unwrap();

    // 1. Delete must scrub schedule `title` and `init_prompt` to empty strings.
    let del_rev = control
        .get_schedule(
            SpaceContext::new(
                interactive.auth().clone(),
                shared_a.history.clone(),
                budget(),
            )
            .unwrap(),
            second.schedule.clone(),
        )
        .await
        .unwrap()
        .revision;
    let del_acct_rev = control
        .account(interactive.clone(), interactive.auth().principal().clone())
        .await
        .unwrap()
        .revision;
    control
        .delete_schedule(
            interactive.clone(),
            AccountMutation {
                identity: command(
                    interactive.auth().principal(),
                    interactive.auth().principal(),
                    94,
                    del_acct_rev,
                ),
                input: DeleteSchedule {
                    schedule: second.schedule,
                    expected: del_rev,
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        fixture
            .observer
            .count(
                "SELECT count(*) FROM agent_schedules WHERE deleted_at IS NOT NULL AND (title <> '' OR init_prompt <> '')"
            )
            .await,
        0,
        "delete_schedule must scrub both title and init_prompt on soft-deleted schedules"
    );

    // 2. Project-pinned owner must be able to review and approve a role inside their own project.
    let proj_a1_role = seed_role(
        &shared_a.space,
        AbilityScope::Project(project_a1.clone()),
        66,
        "proj-a1-role",
        vec![project_a1.folder_id.clone()],
    );
    let proj_a1_auth = interactive.auth().restrict_to_project(&project_a1).unwrap();
    let pinned_candidate = control
        .schedule_ability_candidate(
            AccountContext::new(proj_a1_auth.clone(), budget()),
            ScheduleAbilitySelection {
                space: shared_a.space.id.clone(),
                project: Some(project_a1.clone()),
                role: proj_a1_role.identity.clone(),
            },
        )
        .await
        .expect("project-pinned owner must approve a role living inside their project");
    assert_eq!(pinned_candidate.approved_role, proj_a1_role);

    // 3. Narrowed caller that retains project (`UserDoc`) and role (`Skill`) read classes
    //    but lacks another required Keeper class (`AgentMemory`) must fail with `AccessDenied`,
    //    while the exact same request with the full class set succeeds.
    let mut missing_memory_classes = DocClass::all();
    missing_memory_classes.remove(&DocClass::EncryptedNote);
    missing_memory_classes.remove(&DocClass::Profile);
    missing_memory_classes.remove(&DocClass::AgentMemory);
    let narrow_read_auth = proj_a1_auth
        .restrict_read_classes(&shared_a.space.id, &missing_memory_classes)
        .unwrap();
    let narrow_acct_rev = control
        .account(interactive.clone(), interactive.auth().principal().clone())
        .await
        .unwrap()
        .revision;
    let narrow_input = || CreateSchedule {
        id: ScheduleId::from_bytes([79; 16]),
        definition: ScheduleDefinition {
            space: shared_a.space.id.clone(),
            project: Some(project_a1.clone()),
            title: "Narrow mint blocked".into(),
            init_prompt: "Blocked".into(),
            cron: "0 */5 * * * *".into(),
            timezone: "UTC".into(),
            approved_role: proj_a1_role.clone(),
            limits: RunLimits::default(),
        },
        approved_skills: vec![],
        next_slot: Timestamp::parse("2023-11-14T22:35:00Z").unwrap(),
        paused: false,
    };
    let narrow_create = control
        .create_schedule(
            AccountContext::new(narrow_read_auth, budget()),
            AccountMutation {
                identity: command(
                    interactive.auth().principal(),
                    interactive.auth().principal(),
                    95,
                    narrow_acct_rev,
                ),
                input: narrow_input(),
            },
        )
        .await;
    assert!(
        matches!(
            narrow_create,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "narrowed read_classes caller missing AgentMemory must fail with AccessDenied, got {narrow_create:?}"
    );
    control
        .create_schedule(
            AccountContext::new(proj_a1_auth.clone(), budget()),
            AccountMutation {
                identity: command(
                    interactive.auth().principal(),
                    interactive.auth().principal(),
                    196,
                    narrow_acct_rev,
                ),
                input: narrow_input(),
            },
        )
        .await
        .expect("identical schedule creation with full project read_classes must succeed");

    // 4. Claiming a schedule with a System role must NOT insert anything into
    // `readonly_abilities`, keeping system abilities isolated from note-backed abilities.
    let sys_role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "sys-role-collision-check".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([67; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: sys_role.clone(),
            kind: AbilityKind::Role,
            name: "sys-role-collision-check".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
    let sys_acct_rev = control
        .account(interactive.clone(), interactive.auth().principal().clone())
        .await
        .unwrap()
        .revision;
    let sys_slot = Timestamp::parse("2023-11-14T22:40:00Z").unwrap();
    let sys_sched_id = ScheduleId::from_bytes([80; 16]);
    let sys_sched = control
        .create_schedule(
            interactive.clone(),
            AccountMutation {
                identity: command(
                    interactive.auth().principal(),
                    interactive.auth().principal(),
                    96,
                    sys_acct_rev,
                ),
                input: CreateSchedule {
                    id: sys_sched_id.clone(),
                    definition: ScheduleDefinition {
                        space: shared_a.space.id.clone(),
                        project: Some(project_a1.clone()),
                        title: "System role isolation".into(),
                        init_prompt: "Run".into(),
                        cron: "0 */5 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: sys_role.clone(),
                        limits: RunLimits::default(),
                    },
                    approved_skills: vec![],
                    next_slot: sys_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    fixture
        .clock
        .0
        .store(sys_slot.unix_seconds() * 1000, Ordering::SeqCst);
    let ScheduleClaim::Claimed {
        run: sys_run,
        context: sys_ctx,
        ..
    } = control
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: sys_sched_id,
                slot: sys_slot,
                current_role: sys_role.clone(),
                expected: sys_sched.revision,
            },
        )
        .await
        .unwrap()
    else {
        panic!("system-role schedule was not claimed");
    };
    assert!(
        sys_ctx.auth().readonly_abilities().is_empty(),
        "System ability must never be inserted into readonly_abilities"
    );
    assert!(
        sys_ctx
            .auth()
            .readonly_system_abilities()
            .contains("sys-role-collision-check")
    );

    check_keeper_log_restore(&mut fixture, pg, &old.run, &sys_run, &project_a2.folder_id).await;
    let restored = control
        .get_schedule_run(
            ScheduleRunContext::Owner(Box::new(interactive)),
            old.schedule.clone(),
            old.run.clone(),
        )
        .await
        .unwrap();
    assert_eq!(restored.keeper_log, Some(log_a1));

    // An already published snapshot may predate the import check. Mislabel
    // the first run with A2 and verify both owner receipt paths hide its log.
    fixture
        .observer
        .execute(
            "UPDATE agent_schedule_runs SET keeper_project_folder_id=(
                SELECT project_folder_id FROM agent_schedules s
                WHERE s.schedule_id=agent_schedule_runs.schedule_id
             ) WHERE status='succeeded'",
        )
        .await;
    let hidden = control
        .get_schedule_run(
            project_reader.clone(),
            old.schedule.clone(),
            old.run.clone(),
        )
        .await
        .unwrap();
    assert_eq!(hidden, old);
    let page = control
        .list_schedule_runs(
            project_reader,
            old.schedule.clone(),
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0], old);
    assert_eq!(
        page.items[1].keeper_log.as_ref(),
        context.auth().keeper_log()
    );

    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_role_placement_scope_and_run_inspection_access() {
    role_placement_scope_and_run_inspection_access(false).await;
}
#[tokio::test]
async fn postgres_role_placement_scope_and_run_inspection_access() {
    role_placement_scope_and_run_inspection_access(true).await;
}

async fn terminal_slots_and_migrated_folds(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "schedule_civil_windows").await;
    let mode = AuthenticationMode::TrustedNone {
        owner: PrincipalId::from_bytes([177; 16]),
    };
    let service = fixture.service(mode.clone()).await.unwrap();
    service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: None,
            },
        )
        .await
        .unwrap();
    let ctx = AccountContext::new(
        service
            .trusted_none(
                PerimeterAttestation::attest_checked().with_human_management(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let space = service
        .list_spaces(ctx.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap()
        .space
        .id;
    let role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "calendar-test".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([173; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: role.clone(),
            kind: AbilityKind::Role,
            name: "calendar-test".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
    let parse = |date| Timestamp::parse(date).unwrap();
    let first = parse("2026-11-01T05:30:00Z");
    let next = parse("2026-11-08T06:30:00Z");
    let terminal = parse("2026-12-01T12:00:00Z");
    let first_time = first.unix_seconds() * 1000;
    fixture.clock.0.store(first_time, Ordering::SeqCst);
    let calendars = [
        (
            "Repeated local hour",
            "0 30 1 * * Sun *",
            "America/New_York",
            next,
        ),
        ("Finite UTC calendar", "0 0 12 1 12 * 2026", "UTC", terminal),
    ];
    let mut schedules = Vec::new();
    for (key, (title, cron, timezone, slot)) in (81..).zip(calendars) {
        let created = service
            .create_schedule(
                ctx.clone(),
                AccountMutation {
                    identity: identity(&service, &ctx, key).await,
                    input: CreateSchedule {
                        id: ScheduleId::from_bytes([key; 16]),
                        definition: ScheduleDefinition {
                            space: space.clone(),
                            project: None,
                            title: title.into(),
                            init_prompt: "Review space".into(),
                            cron: cron.into(),
                            timezone: timezone.into(),
                            approved_role: role.clone(),
                            limits: RunLimits::default(),
                        },
                        approved_skills: Vec::new(),
                        next_slot: slot,
                        paused: false,
                    },
                },
            )
            .await
            .unwrap()
            .value;
        schedules.push(created);
    }
    let replace_due = |schedule: &AgentSchedule, slot| UpdateSchedule {
        schedule: schedule.id.clone(),
        expected: schedule.revision,
        definition: schedule.definition.clone(),
        approved_skills: None,
        next_slot: Some(slot),
        paused: false,
    };
    // Before any claim, an unissued replacement may equal both now and updated_at.
    let weekly = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 83).await,
                input: replace_due(&schedules[0], first),
            },
        )
        .await
        .unwrap()
        .value;
    fixture.clock.0.store(first_time + 15_000, Ordering::SeqCst);
    let make_claim =
        |schedule: &AgentSchedule, slot, _next_slot: Option<Timestamp>| ClaimSchedule {
            schedule: schedule.id.clone(),
            expected: schedule.revision,
            slot,
            current_role: role.clone(),
        };
    let first_claim = service
        .claim_schedule(scheduler(), make_claim(&weekly, first, Some(next)))
        .await
        .unwrap();
    let ScheduleClaim::Claimed {
        schedule: advanced, ..
    } = first_claim
    else {
        panic!("early civil occurrence was not retained");
    };
    assert_eq!(
        advanced.next_slot,
        Some(next),
        "autumn DST fold must advance directly past the late fold to next week"
    );

    // Rolling back to an unissued earlier Sunday would advance straight into
    // the already claimed fold and leave the scheduler racing its own receipt.
    let earlier = parse("2026-10-25T05:30:00Z");
    fixture
        .clock
        .0
        .store(earlier.unix_seconds() * 1000 - 1_000, Ordering::SeqCst);
    let rewind = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 84).await,
                input: replace_due(&advanced, earlier),
            },
        )
        .await;
    assert!(matches!(
        rewind,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidTimestamp
    ));

    let terminal_ms = terminal.unix_seconds() * 1000;
    let final_claim = make_claim(&schedules[1], terminal, None);
    // A new claim must be due both before and after the canonical pin.
    let gate = &fixture.catalog.pin_schedule_gate;
    gate.enabled.store(true, Ordering::SeqCst);
    fixture.clock.0.store(terminal_ms, Ordering::SeqCst);
    let (early, ()) = tokio::join!(
        service.claim_schedule(scheduler(), final_claim.clone()),
        async {
            gate.entered.acquire().await.unwrap().forget();
            fixture.clock.0.store(terminal_ms - 1, Ordering::SeqCst);
            gate.release.add_permits(1);
        }
    );
    assert!(matches!(
        early,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidTimestamp
    ));
    assert!(matches!(
        service.claim_schedule(scheduler(), final_claim.clone()).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidTimestamp
    ));

    // Claim exactly at the due instant so updated_at equals the issued slot.
    fixture.clock.0.store(terminal_ms, Ordering::SeqCst);
    let last = service
        .claim_schedule(scheduler(), final_claim.clone())
        .await
        .unwrap();
    let ScheduleClaim::Claimed {
        run,
        context,
        schedule,
        lease,
    } = last
    else {
        panic!("finite calendar lost its final due");
    };
    assert!(schedule.next_slot.is_none());
    let restarted = fixture.service(mode).await.unwrap();
    restarted
        .whoami(AccountContext::new(context.auth().clone(), budget()))
        .await
        .unwrap();
    // A lost acknowledgement is recoverable after a restart even if Control
    // now considers the issued slot to be in the future.
    for now in [terminal_ms, terminal_ms - 1] {
        fixture.clock.0.store(now, Ordering::SeqCst);
        assert!(matches!(
            restarted.claim_schedule(scheduler(), final_claim.clone()).await.unwrap(),
            ScheduleClaim::AlreadyClaimed(previous) if previous.run == run && previous.reserved_next_slot.is_none()
        ));
    }
    let mut changed = final_claim;
    changed.expected = schedule.revision;
    assert!(matches!(
        restarted.claim_schedule(scheduler(), changed).await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
    fixture.clock.0.store(terminal_ms, Ordering::SeqCst);
    restarted
        .record_schedule_result(
            scheduler(),
            ScheduleResult {
                schedule: schedule.id.clone(),
                run: run.clone(),
                lease,
                outcome: ScheduleOutcome::Succeeded,
            },
        )
        .await
        .unwrap();
    let owner_scope =
        SpaceContext::new(ctx.auth().clone(), context.scope().clone(), budget()).unwrap();
    fixture.clock.0.fetch_add(91 * 86_400_000, Ordering::SeqCst);
    let maintenance = || MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
        budget: budget(),
    };
    let receipts = "SELECT COUNT(*) FROM agent_schedule_runs WHERE slot_utc_ms=1796126400000";
    assert_eq!(fixture.observer.count(receipts).await, 1);
    restarted
        .cleanup_telemetry(maintenance(), 200)
        .await
        .unwrap();
    assert_eq!(fixture.observer.count(receipts).await, 0);

    // Re-approval may preserve a legitimate overdue due through restore.
    let mut edit = replace_due(&advanced, next);
    edit.approved_skills = Some(Vec::new());
    restarted
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&restarted, &ctx, 85).await,
                input: edit,
            },
        )
        .await
        .unwrap();
    check_schedule_restore(&mut fixture, pg, &weekly.id, first_time, earlier).await;

    let current = restarted
        .get_schedule(owner_scope, schedule.id.clone())
        .await
        .unwrap();
    // The slot stays unavailable even if the clock returns to the exact
    // millisecond of the claim after its durable receipt has been removed.
    for (key, now) in [(90, terminal_ms + 91 * 86_400_000), (91, terminal_ms)] {
        fixture.clock.0.store(now, Ordering::SeqCst);
        let rewind = restarted
            .update_schedule(
                ctx.clone(),
                AccountMutation {
                    identity: identity(&restarted, &ctx, key).await,
                    input: replace_due(&current, terminal),
                },
            )
            .await;
        assert!(matches!(
            rewind,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidTimestamp
        ));
    }

    // A genuinely new slot can still be scheduled for the current instant.
    let fresh = tick(terminal_ms + 60_000);
    fixture
        .clock
        .0
        .store(terminal_ms + 60_000, Ordering::SeqCst);
    let mut resume = replace_due(&current, fresh);
    resume.definition.cron = "0 * * * * * *".into();
    let resumed = restarted
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&restarted, &ctx, 92).await,
                input: resume,
            },
        )
        .await
        .unwrap()
        .value;
    let ScheduleClaim::Claimed { schedule, .. } = restarted
        .claim_schedule(scheduler(), make_claim(&resumed, fresh, None))
        .await
        .unwrap()
    else {
        panic!("the fresh slot was not issued");
    };
    assert_eq!(schedule.next_slot, Some(tick(terminal_ms + 120_000)));

    // The owner can move the next due to a different second of the minute.
    // Automatic advancement then measures the interval from that new due.
    let shifted = tick(terminal_ms + 90_000);
    let mut shift = replace_due(&schedule, shifted);
    shift.definition.cron = "30 * * * * * *".into();
    let edited = restarted
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&restarted, &ctx, 93).await,
                input: shift,
            },
        )
        .await
        .unwrap()
        .value;
    fixture
        .clock
        .0
        .store(terminal_ms + 90_000, Ordering::SeqCst);
    let ScheduleClaim::Claimed { schedule, .. } = restarted
        .claim_schedule(scheduler(), make_claim(&edited, shifted, None))
        .await
        .unwrap()
    else {
        panic!("the updated slot was not issued");
    };
    assert_eq!(schedule.next_slot, Some(tick(terminal_ms + 150_000)));
    drop(restarted);
    drop(service);
    fixture.close().await;
}

async fn take_schedule_pages(
    fixture: &mut Fixture,
    pg: bool,
) -> (Vec<TargetRecord>, Vec<TargetRecord>) {
    let mut export = fixture
        .store
        .export_target(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Backup),
                budget: budget(),
            },
            BackupBudget {
                deadline: budget().remaining,
                retention: if pg {
                    BackupRetentionBudget::PostgresSnapshot {
                        max_age: budget().remaining,
                    }
                } else {
                    BackupRetentionBudget::SqliteWal {
                        max_pinned_bytes: 64 * 1024 * 1024,
                    }
                },
                max_spool_bytes: 8 * 1024 * 1024,
            },
        )
        .await
        .unwrap();
    let schedules = export
        .page(TargetTable::AgentSchedules, None, 10)
        .await
        .unwrap()
        .records;
    let runs = export
        .page(TargetTable::AgentScheduleRuns, None, 10)
        .await
        .unwrap()
        .records;
    export.close().await.unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture
        .observer
        .execute("DELETE FROM agent_schedule_runs")
        .await;
    fixture
        .observer
        .execute("DELETE FROM agent_schedules")
        .await;

    (schedules, runs)
}

async fn import_schedule_pages(
    fixture: &Fixture,
    schedules: &[TargetRecord],
    runs: &[TargetRecord],
) -> Result<(), PortError> {
    let mut import = fixture
        .store
        .begin_target_import(MaintenanceContext {
            authority: ServiceAuthority::admit(ServicePurpose::Restore),
            budget: budget(),
        })
        .await
        .unwrap();
    import.append(schedules).await.unwrap();
    import.append(runs).await.unwrap();
    import.finish().await
}

async fn check_keeper_log_restore(
    fixture: &mut Fixture,
    pg: bool,
    historical_run: &AgentRunId,
    active_run: &AgentRunId,
    current_project: &FolderId,
) {
    let (schedules, runs) = take_schedule_pages(fixture, pg).await;
    // The deleted schedule moved from A1 to A2. Its terminal run still
    // belongs to A1. A separate live schedule has an outstanding claim.
    for target in [historical_run, active_run] {
        let mut damaged = runs.clone();
        let row = damaged
            .iter_mut()
            .find(|row| matches!(row, TargetRecord::AgentScheduleRuns { run_id, .. } if run_id == target.as_str()))
            .unwrap();
        let TargetRecord::AgentScheduleRuns {
            keeper_log_id,
            keeper_project_folder_id,
            ..
        } = row
        else {
            unreachable!()
        };
        if target == historical_run {
            *keeper_project_folder_id = Some(current_project.to_string());
        } else {
            *keeper_log_id = ChatThreadId::from_bytes([77; 16]).to_string();
        }
        assert!(matches!(
            import_schedule_pages(fixture, &schedules, &damaged).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState
        ));
    }
    import_schedule_pages(fixture, &schedules, &runs)
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
}

async fn check_schedule_restore(
    fixture: &mut Fixture,
    pg: bool,
    weekly: &ScheduleId,
    issued: i64,
    earlier: Timestamp,
) {
    let (schedules, runs) = take_schedule_pages(fixture, pg).await;
    assert_eq!(schedules.len(), 2);
    assert_eq!(runs.len(), 1);
    // Both pages are well-formed in isolation. Unpausing an older due would
    // advance into a retained slot. Losing the revision or clock guard would
    // make an issued slot reusable after its receipt expires.
    for damage in ["same due", "earlier paused due", "revision", "clock"] {
        let mut damaged = schedules.clone();
        let row = damaged
            .iter_mut()
            .find(|row| matches!(row, TargetRecord::AgentSchedules { schedule_id, .. } if schedule_id == weekly.as_str()))
            .unwrap();
        let TargetRecord::AgentSchedules {
            next_slot_utc_ms,
            paused_reason,
            config_revision,
            revision,
            updated_at,
            ..
        } = row
        else {
            unreachable!()
        };
        match damage {
            "same due" => *next_slot_utc_ms = Some(issued),
            "earlier paused due" => {
                *next_slot_utc_ms = Some(earlier.unix_seconds() * 1000);
                *paused_reason = Some("manual".into());
            }
            "revision" => *revision = *config_revision,
            "clock" => *updated_at = issued - 1,
            _ => unreachable!(),
        }
        assert!(
            matches!(
                import_schedule_pages(fixture, &damaged, &runs).await,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidState
            ),
            "accepted inconsistent schedule history: {damage}"
        );
    }

    // The failed imports rolled back both pages. Keep the genuine DST due
    // and the exhausted calendar whose terminal receipt was already pruned.
    import_schedule_pages(fixture, &schedules, &runs)
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
}

#[tokio::test]
async fn sqlite_terminal_slots_and_migrated_folds() {
    terminal_slots_and_migrated_folds(false).await;
}

#[tokio::test]
async fn postgres_terminal_slots_and_migrated_folds() {
    terminal_slots_and_migrated_folds(true).await;
}

async fn pinned_schedule_cursors_and_control_next_slot(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let fixture = Fixture::new(pg, "schedules_pinned_cursors").await;
    let t0 = 1_767_225_600_000_i64; // 2026-01-01T00:00:00Z
    fixture.clock.0.store(t0, Ordering::SeqCst);
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "cursor-owner".into(),
                email: None,
                display_name: "Cursor Owner".into(),
                password: Some(SecretString::new("cursor password fixture".into())),
            },
        )
        .await
        .unwrap();
    let token = bootstrap.session.unwrap().token;
    let auth = service
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    let ctx = AccountContext::new(auth, budget());
    let personal = service
        .list_spaces(ctx.clone(), ControlPageRequest::new(200, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap();
    let role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "pinned-role".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([0x52; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: role.clone(),
            kind: AbilityKind::Role,
            name: "pinned-role".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });

    let mut created = Vec::new();
    for idx in 1u8..=3 {
        let sched = service
            .create_schedule(
                ctx.clone(),
                AccountMutation {
                    identity: identity(&service, &ctx, 200 + idx).await,
                    input: CreateSchedule {
                        id: ScheduleId::from_bytes([0x40 + idx; 16]),
                        definition: ScheduleDefinition {
                            space: personal.space.id.clone(),
                            project: None,
                            title: format!("Pinned {idx}"),
                            init_prompt: "Run checks".into(),
                            cron: "0 */5 * * * * *".into(),
                            timezone: "UTC".into(),
                            approved_role: role.clone(),
                            limits: RunLimits::default(),
                        },
                        approved_skills: vec![],
                        next_slot: tick(t0),
                        paused: false,
                    },
                },
            )
            .await
            .unwrap()
            .value;
        created.push(sched);
    }

    // Add a 4th schedule whose next_slot crosses the cutoff BETWEEN page 1 and page 2:
    // the continued scan must pin page 1's cutoff and exclude it, while a fresh scan
    // after the clock advances must include all 4.
    let boundary_due = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 204).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0x44; 16]),
                    definition: ScheduleDefinition {
                        space: personal.space.id.clone(),
                        project: None,
                        title: "Pinned Boundary".into(),
                        init_prompt: "Run checks".into(),
                        cron: "0 */1 * * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: role.clone(),
                        limits: RunLimits::default(),
                    },
                    approved_skills: vec![],
                    next_slot: tick(t0 + 60_000),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;

    // 1. Paginate `list_due_schedules` with `requested > control_now` and advance Control's
    //    clock between page 1 and page 2: cursor pins page-1 cutoff (`t0`) so `boundary_due`
    //    (`t0 + 60s`) stays excluded even after Control's clock passes `t0 + 60s`.
    let requested = tick(t0 + 120_000);
    let mut seen_due = Vec::new();
    let mut cursor = None;
    loop {
        let page = service
            .list_due_schedules(
                scheduler(),
                requested,
                ControlPageRequest::new(1, cursor).unwrap(),
            )
            .await
            .expect("due schedule page must stay valid as Control clock advances");
        seen_due.extend(page.items.into_iter().map(|s| s.id));
        if page.continuation.is_none() {
            break;
        }
        cursor = page.continuation;
        // Advance Control clock past `t0 + 60_000` between pages!
        fixture.clock.0.fetch_add(40_000, Ordering::SeqCst);
    }
    let expected_due: std::collections::BTreeSet<_> =
        created.iter().map(|s| s.id.clone()).collect();
    let seen_due_set: std::collections::BTreeSet<_> = seen_due.iter().cloned().collect();
    assert_eq!(seen_due.len(), 3);
    assert_eq!(
        seen_due_set, expected_due,
        "continued due scan must pin page-1 cutoff and exclude boundary_due"
    );
    let mut fresh_due = std::collections::BTreeSet::new();
    let mut fresh_cursor = None;
    loop {
        let page = service
            .list_due_schedules(
                scheduler(),
                requested,
                ControlPageRequest::new(10, fresh_cursor).unwrap(),
            )
            .await
            .unwrap();
        fresh_due.extend(page.items.into_iter().map(|s| s.id));
        if page.continuation.is_none() {
            break;
        }
        fresh_cursor = page.continuation;
    }
    let mut expected_all_due = expected_due;
    expected_all_due.insert(boundary_due.id.clone());
    assert_eq!(
        fresh_due, expected_all_due,
        "fresh due scan after clock advance must observe boundary_due"
    );

    // 2. Claim all 3 schedules when Control clock is 7 minutes ahead of `slot` (t0):
    //    Control must authoritatively compute `next_slot` strictly after Control's clock (t0 + 10m).
    let ahead = t0 + 7 * 60_000;
    fixture.clock.0.store(ahead, Ordering::SeqCst);
    let mut claimed_runs = Vec::new();
    for sched in &created {
        let ScheduleClaim::Claimed { run, schedule, .. } = service
            .claim_schedule(
                scheduler(),
                ClaimSchedule {
                    schedule: sched.id.clone(),
                    slot: tick(t0),
                    current_role: role.clone(),
                    expected: sched.revision,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected Claimed");
        };
        assert_eq!(
            schedule.next_slot,
            Some(tick(t0 + 10 * 60_000)),
            "Control must compute next_slot from max(slot, control_now)"
        );
        claimed_runs.push(run);
    }
    // Claim `boundary_due` 25s later so its run expires 25s after `claimed_runs`.
    fixture.clock.0.store(ahead + 25_000, Ordering::SeqCst);
    let ScheduleClaim::Claimed {
        run: boundary_run, ..
    } = service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: boundary_due.id.clone(),
                slot: tick(t0 + 60_000),
                current_role: role.clone(),
                expected: boundary_due.revision,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected boundary Claimed");
    };

    // 3. Advance past the first 3 runs' expiry (`ahead + 300_000`) while `boundary_run`
    //    expires at `ahead + 325_000`, then advance clock across `+325_000` between pages:
    //    continued scan must pin page-1 cutoff and exclude `boundary_run`, while a fresh
    //    scan after the clock advances must include all 4 runs.
    let after_expiry = ahead + 305_000;
    fixture.clock.0.store(after_expiry, Ordering::SeqCst);
    let expired_cutoff = tick(after_expiry + 120_000);
    let mut seen_expired = Vec::new();
    let mut cursor = None;
    loop {
        let page = service
            .list_expired_schedule_runs(
                scheduler(),
                expired_cutoff,
                ControlPageRequest::new(1, cursor).unwrap(),
            )
            .await
            .expect("expired run page must stay valid as Control clock advances");
        seen_expired.extend(page.items.into_iter().map(|r| r.run));
        if page.continuation.is_none() {
            break;
        }
        cursor = page.continuation;
        fixture.clock.0.fetch_add(15_000, Ordering::SeqCst);
    }
    let expected_expired: std::collections::BTreeSet<_> = claimed_runs.iter().cloned().collect();
    let seen_expired_set: std::collections::BTreeSet<_> = seen_expired.iter().cloned().collect();
    assert_eq!(seen_expired.len(), claimed_runs.len());
    assert_eq!(
        seen_expired_set, expected_expired,
        "continued expired-run scan must pin page-1 cutoff and exclude boundary_run"
    );
    let mut fresh_expired = std::collections::BTreeSet::new();
    let mut fresh_exp_cursor = None;
    loop {
        let page = service
            .list_expired_schedule_runs(
                scheduler(),
                expired_cutoff,
                ControlPageRequest::new(10, fresh_exp_cursor).unwrap(),
            )
            .await
            .unwrap();
        fresh_expired.extend(page.items.into_iter().map(|r| r.run));
        if page.continuation.is_none() {
            break;
        }
        fresh_exp_cursor = page.continuation;
    }
    let mut expected_all_expired = expected_expired;
    expected_all_expired.insert(boundary_run);
    assert_eq!(
        fresh_expired, expected_all_expired,
        "fresh expired-run scan after clock advance must observe boundary_run"
    );

    // 4. Config edit after a claim must fail with IdempotencyKeyReused when
    //    re-claiming the same slot with a stale revision:
    //    claim(T1, rev=0) -> update_schedule(rev=1 -> rev=2) -> claim(T1, rev=1).
    let mut updated_def = created[0].definition.clone();
    updated_def.title = "Pinned 1 renamed".into();
    let updated = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 210).await,
                input: UpdateSchedule {
                    schedule: created[0].id.clone(),
                    expected: ControlRevision::new(1).unwrap(),
                    definition: updated_def,
                    approved_skills: None,
                    next_slot: Some(tick(t0 + 20 * 60_000)),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    assert_eq!(updated.revision, ControlRevision::new(2).unwrap());
    assert!(matches!(
        service
            .claim_schedule(
                scheduler(),
                ClaimSchedule {
                    schedule: created[0].id.clone(),
                    slot: tick(t0),
                    current_role: role.clone(),
                    expected: ControlRevision::new(1).unwrap(),
                },
            )
            .await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));

    // 5. Concurrent schedule edit between precheck (`observe_schedule` + `pin_schedule_abilities`)
    //    and the write transaction must be rejected with `ControlRevisionConflict` pointing to the
    //    schedule's new revision even when BOTH the caller's account revision AND schedule expected
    //    revision match the post-B state.
    let mut def_race_a = updated.definition.clone();
    def_race_a.title = "Race A stale precheck".into();
    let mut def_race_b = updated.definition.clone();
    def_race_b.title = "Race B winner".into();
    fixture
        .catalog
        .pin_schedule_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let svc_a = service.clone();
    let ctx_a = ctx.clone();
    let mut id_a = identity(&service, &ctx, 211).await;
    // Set A's expected account revision to the post-B account revision so A passes
    // `expect_revision(&owner, ...)` and specifically trips the observed-schedule-revision check!
    id_a.expected = ControlRevision::new(id_a.expected.get() + 1).unwrap();
    let sched_id = created[0].id.clone();
    let mut task_a = tokio::spawn(async move {
        svc_a
            .update_schedule(
                ctx_a,
                AccountMutation {
                    identity: id_a,
                    input: UpdateSchedule {
                        schedule: sched_id,
                        expected: ControlRevision::new(3).unwrap(),
                        definition: def_race_a,
                        approved_skills: None,
                        next_slot: Some(tick(t0 + 30 * 60_000)),
                        paused: false,
                    },
                },
            )
            .await
    });
    tokio::select! {
        permit = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fixture.catalog.pin_schedule_gate.entered.acquire(),
        ) => {
            permit
                .expect("timed out waiting for race A to enter pin_schedule_gate")
                .unwrap()
                .forget();
        }
        early = &mut task_a => {
            panic!("race A exited before entering pin_schedule_gate: {early:?}");
        }
    }
    // Commit B (rev 2 -> rev 3, account rev -> +1) while A is paused after observing rev 2.
    let winner_b = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 212).await,
                input: UpdateSchedule {
                    schedule: created[0].id.clone(),
                    expected: ControlRevision::new(2).unwrap(),
                    definition: def_race_b,
                    approved_skills: None,
                    next_slot: Some(tick(t0 + 25 * 60_000)),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    assert_eq!(winner_b.revision, ControlRevision::new(3).unwrap());
    fixture.catalog.pin_schedule_gate.release.add_permits(1);
    let race_a_res = task_a.await.unwrap();
    assert!(
        matches!(
            race_a_res,
            Err(PortError::Domain(
                DomainError::ControlRevisionConflict { current }
            )) if current == winner_b.revision
        ),
        "update_schedule whose observed (revision, config_revision) changed before write lock must fail ControlRevisionConflict(current=winner_b.revision), got {race_a_res:?}"
    );
    let stored_after_race = service
        .get_schedule(
            SpaceContext::new(ctx.auth().clone(), personal.history.clone(), budget()).unwrap(),
            created[0].id.clone(),
        )
        .await
        .unwrap();
    assert_eq!(stored_after_race.revision, winner_b.revision);
    assert_eq!(stored_after_race.definition.title, "Race B winner");
    fixture
        .catalog
        .pin_schedule_gate
        .enabled
        .store(false, Ordering::SeqCst);

    // 6. Non-concurrent failing `update_schedule` must return its exact validation / scope error
    //    rather than a spurious `ControlRevisionConflict` when no concurrent writer raced.
    let mut bad_cron_def = winner_b.definition.clone();
    bad_cron_def.cron = "not-a-valid-cron".into();
    let bad_cron_res = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 213).await,
                input: UpdateSchedule {
                    schedule: created[0].id.clone(),
                    expected: winner_b.revision,
                    definition: bad_cron_def,
                    approved_skills: None,
                    next_slot: Some(tick(t0 + 35 * 60_000)),
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            bad_cron_res,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ),
        "non-concurrent invalid cron update_schedule must return InvalidQuery (not ControlRevisionConflict), got {bad_cron_res:?}"
    );
    let mut wrong_space_def = winner_b.definition.clone();
    wrong_space_def.space = SpaceId::from_bytes([0xFE; 16]);
    let wrong_space_res = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 214).await,
                input: UpdateSchedule {
                    schedule: created[0].id.clone(),
                    expected: winner_b.revision,
                    definition: wrong_space_def,
                    approved_skills: None,
                    next_slot: Some(tick(t0 + 35 * 60_000)),
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            wrong_space_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "non-concurrent inaccessible-space update_schedule must return ResourceNotFound (not ControlRevisionConflict), got {wrong_space_res:?}"
    );
    let mut role_changed_def = winner_b.definition.clone();
    role_changed_def.approved_role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "different-role".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([0x53; 16]),
    };
    let role_change_res = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 215).await,
                input: UpdateSchedule {
                    schedule: created[0].id.clone(),
                    expected: winner_b.revision,
                    definition: role_changed_def,
                    approved_skills: None,
                    next_slot: Some(tick(t0 + 35 * 60_000)),
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            role_change_res,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "non-concurrent role change with approved_skills=None must return InvalidState (not ControlRevisionConflict), got {role_change_res:?}"
    );

    // 7. `get_schedule`, `list_schedules`, `get_schedule_run`, and `list_schedule_runs` must
    //    reject `InAppProvider`, `ProposalHumanAccess::ReadOnly`, and tainted callers.
    let tainted_auth = ctx.auth().with_staged_taint();
    tainted_auth.taint().mark_external_read();
    let tainted_space =
        SpaceContext::new(tainted_auth.clone(), personal.history.clone(), budget()).unwrap();
    let tainted_acc = AccountContext::new(tainted_auth, budget());
    let mut verified_prop = VerifiedHuman::attest(
        ctx.auth().principal().clone(),
        ctx.auth().grant().clone(),
        ctx.auth().spaces().clone(),
        false,
    )
    .with_human_management(ctx.auth().human_management())
    .with_instance_space(ctx.auth().instance_space().cloned());
    if let Some(cred) = ctx.auth().credential().cloned() {
        verified_prop = verified_prop.with_credential(cred);
    }
    let prop_ro_auth = EngineAuthContext::for_proposal_human(
        ctx.auth(),
        verified_prop,
        ProposalHumanAccess::ReadOnly,
    )
    .unwrap();
    let prop_ro_space =
        SpaceContext::new(prop_ro_auth.clone(), personal.history.clone(), budget()).unwrap();
    let prop_ro_acc = AccountContext::new(prop_ro_auth, budget());
    let mut all_consented = BTreeMap::new();
    for (sp, grant) in ctx.auth().spaces() {
        if !ctx.auth().is_instance_space(sp) {
            all_consented.insert(
                sp.clone(),
                ProviderSpaceGrant {
                    read_classes: grant.read_classes.clone(),
                    project_root: None,
                },
            );
        }
    }
    let iap_auth = ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x76; 16]),
            personal.history.space_id.clone(),
            notarium_core::auth::ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            InAppProviderScope {
                provider: ProviderResourceId::from_bytes([0x77; 16]),
                model: ModelProfileId::from_bytes([0x78; 16]),
                primary_space: personal.history.space_id.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
            },
            all_consented,
        )
        .unwrap();
    let iap_space =
        SpaceContext::new(iap_auth.clone(), personal.history.clone(), budget()).unwrap();
    let iap_acc = AccountContext::new(iap_auth, budget());

    fn check_err<T: std::fmt::Debug>(
        label: &str,
        expect_tainted: bool,
        res: Result<T, PortError>,
        op: &str,
    ) {
        if expect_tainted {
            assert!(
                matches!(res, Err(PortError::Domain(DomainError::CrossSpaceTainted))),
                "{label} {op} must fail CrossSpaceTainted, got {res:?}"
            );
        } else {
            assert!(
                matches!(res, Err(PortError::Domain(DomainError::AccessDenied))),
                "{label} {op} must fail AccessDenied, got {res:?}"
            );
        }
    }

    for (label, sp_ctx, acc_ctx, expect_tainted) in [
        ("tainted", tainted_space, tainted_acc, true),
        ("proposal_ro", prop_ro_space, prop_ro_acc, false),
        ("in_app_provider", iap_space, iap_acc, false),
    ] {
        check_err(
            label,
            expect_tainted,
            service
                .get_schedule(sp_ctx.clone(), created[0].id.clone())
                .await,
            "get_schedule",
        );
        check_err(
            label,
            expect_tainted,
            service
                .list_schedules(sp_ctx, ControlPageRequest::new(10, None).unwrap())
                .await,
            "list_schedules",
        );
        check_err(
            label,
            expect_tainted,
            service
                .get_schedule_run(
                    ScheduleRunContext::Owner(Box::new(acc_ctx.clone())),
                    created[0].id.clone(),
                    claimed_runs[0].clone(),
                )
                .await,
            "get_schedule_run",
        );
        check_err(
            label,
            expect_tainted,
            service
                .list_schedule_runs(
                    ScheduleRunContext::Owner(Box::new(acc_ctx)),
                    created[0].id.clone(),
                    ControlPageRequest::new(10, None).unwrap(),
                )
                .await,
            "list_schedule_runs",
        );
    }

    drop(service);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_pinned_schedule_cursors_and_control_next_slot() {
    pinned_schedule_cursors_and_control_next_slot(false).await;
}

#[tokio::test]
async fn postgres_pinned_schedule_cursors_and_control_next_slot() {
    pinned_schedule_cursors_and_control_next_slot(true).await;
}

async fn schedule_instance_mint_and_empty_read_hiding(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "schedules_instance_and_empty_read").await;
    let t0 = 1_767_225_600_000_i64;
    fixture.clock.0.store(t0, Ordering::SeqCst);
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "inst-guard-owner".into(),
                email: None,
                display_name: "Inst Guard Owner".into(),
                password: Some(SecretString::new("inst guard password".into())),
            },
        )
        .await
        .unwrap();
    let token = bootstrap.session.unwrap().token;
    let auth = service
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    let inst_id = auth
        .instance_space()
        .cloned()
        .expect("bootstrap fixture provisions active Instance space");
    let ctx = AccountContext::new(auth.clone(), budget());
    let personal = service
        .list_spaces(ctx.clone(), ControlPageRequest::new(200, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap();
    let role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "inst-guard-role".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([0x61; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: role.clone(),
            kind: AbilityKind::Role,
            name: "inst-guard-role".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });

    let base_def = ScheduleDefinition {
        space: personal.space.id.clone(),
        project: None,
        title: "Guarded".into(),
        init_prompt: "Check".into(),
        cron: "0 */10 * * * * *".into(),
        timezone: "UTC".into(),
        approved_role: role.clone(),
        limits: RunLimits::default(),
    };
    let existing = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 230).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0x62; 16]),
                    definition: base_def.clone(),
                    approved_skills: vec![],
                    next_slot: tick(t0),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;

    // 1. Caller stripped of Instance Skill read cannot mint/update schedules that spawn Keepers.
    let no_inst_empty = auth
        .restrict_read_classes(&inst_id, &BTreeSet::new())
        .unwrap();
    let no_inst_spaces = auth.restrict_to_spaces(&BTreeSet::from([personal.space.id.clone()]));
    for (label, narrowed, key_offset) in [
        ("empty_inst_read", no_inst_empty, 0u8),
        ("excluded_inst_space", no_inst_spaces, 10u8),
    ] {
        let n_ctx = AccountContext::new(narrowed, budget());
        let create_err = service
            .create_schedule(
                n_ctx.clone(),
                AccountMutation {
                    identity: identity(&service, &ctx, 231 + key_offset).await,
                    input: CreateSchedule {
                        id: ScheduleId::from_bytes([0x63 + key_offset; 16]),
                        definition: base_def.clone(),
                        approved_skills: vec![],
                        next_slot: tick(t0 + 600_000),
                        paused: false,
                    },
                },
            )
            .await;
        assert!(
            matches!(
                create_err,
                Err(PortError::Domain(DomainError::AccessDenied))
            ),
            "pg={pg} {label}: create_schedule without Instance Skill read must fail AccessDenied, got {create_err:?}"
        );
        let mut edited_def = base_def.clone();
        edited_def.title = format!("Edited {label}");
        let update_err = service
            .update_schedule(
                n_ctx.clone(),
                AccountMutation {
                    identity: identity(&service, &ctx, 232 + key_offset).await,
                    input: UpdateSchedule {
                        schedule: existing.id.clone(),
                        expected: existing.revision,
                        definition: edited_def,
                        approved_skills: None,
                        next_slot: existing.next_slot,
                        paused: false,
                    },
                },
            )
            .await;
        assert!(
            matches!(
                update_err,
                Err(PortError::Domain(DomainError::AccessDenied))
            ),
            "pg={pg} {label}: non-pause update_schedule without Instance Skill read must fail AccessDenied, got {update_err:?}"
        );
    }

    // Positive control: `restrict_to_space` preserves readonly Instance grant and may mint.
    let space_only = auth.restrict_to_space(&personal.space.id).unwrap();
    let space_only_ctx = AccountContext::new(space_only, budget());
    let created_ok = service
        .create_schedule(
            space_only_ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 245).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0x6F; 16]),
                    definition: base_def.clone(),
                    approved_skills: vec![],
                    next_slot: tick(t0 + 600_000),
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        created_ok.is_ok(),
        "pg={pg}: restrict_to_space preserving readonly Instance grant must succeed, got {created_ok:?}"
    );

    // 2. Claim a live run on `existing`, then verify empty-read_classes hides Space across
    //    list_schedules (matching & wrong epoch), ensure_run_inactive, pause_only update, and delete.
    let existing_claim = ClaimSchedule {
        schedule: existing.id.clone(),
        slot: tick(t0),
        current_role: role.clone(),
        expected: existing.revision,
    };
    let ScheduleClaim::Claimed {
        run,
        schedule: after_claim,
        ..
    } = service
        .claim_schedule(scheduler(), existing_claim.clone())
        .await
        .unwrap()
    else {
        panic!("expected Claimed");
    };
    let empty_read = auth
        .restrict_read_classes(&personal.space.id, &BTreeSet::new())
        .unwrap();
    assert!(
        !empty_read.spaces().contains_key(&personal.space.id) && empty_read.is_space_narrowed(),
        "pg={pg}: empty read_classes must drop the Space and mark spaces_narrowed"
    );
    let empty_ctx = AccountContext::new(empty_read.clone(), budget());
    for (label, scope) in [
        ("matching_epoch", personal.history.clone()),
        (
            "wrong_epoch",
            HistoryScope {
                space_id: personal.space.id.clone(),
                incarnation: HistoryIncarnation::from_bytes([0xAA; 16]),
            },
        ),
    ] {
        let ctx_err = SpaceContext::new(empty_read.clone(), scope, budget());
        assert!(
            matches!(ctx_err, Err(DomainError::ResourceNotFound)),
            "pg={pg} {label}: SpaceContext::new must reject dropped empty-read_classes Space, got {ctx_err:?}"
        );
    }
    let inactive_err = service
        .ensure_run_inactive(empty_ctx.clone(), personal.space.id.clone(), run)
        .await;
    assert!(
        matches!(
            inactive_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: empty read_classes ensure_run_inactive must return ResourceNotFound, got {inactive_err:?}"
    );
    let pause_err = service
        .update_schedule(
            empty_ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 246).await,
                input: UpdateSchedule {
                    schedule: after_claim.id.clone(),
                    expected: after_claim.revision,
                    definition: after_claim.definition.clone(),
                    approved_skills: None,
                    next_slot: after_claim.next_slot,
                    paused: true,
                },
            },
        )
        .await;
    assert!(
        matches!(
            pause_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: empty read_classes pause_only update_schedule must return ResourceNotFound, got {pause_err:?}"
    );
    let del_err = service
        .delete_schedule(
            empty_ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 247).await,
                input: DeleteSchedule {
                    schedule: after_claim.id.clone(),
                    expected: after_claim.revision,
                },
            },
        )
        .await;
    assert!(
        matches!(
            del_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: empty read_classes delete_schedule must return ResourceNotFound, got {del_err:?}"
    );

    // 3. Project-pinned caller (`readonly_abilities_in_project_only`) must be rejected
    //    when approving a Project-scoped role carrying a Slug that resolves below Project
    //    precedence (System skill) because the Space-root tier is unobserved.
    let proj_folder = FolderId::from_bytes([0x6A; 16]);
    let proj_ref = FolderRef {
        space_id: personal.space.id.clone(),
        folder_id: proj_folder.clone(),
    };
    fixture.catalog.project_entries.lock().unwrap().insert(
        (personal.space.id.clone(), proj_folder.clone()),
        project_info(proj_ref.clone(), "Pinned Proj", "pinned-proj"),
    );
    let sys_skill_ref = AbilityRef {
        identity: AbilityIdentity::System {
            name: "lower-tier-slug-skill".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([0x6B; 16]),
    };
    let proj_role_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: personal.space.id.clone(),
                note_id: NoteId::from_bytes([0x6C; 16]),
            },
        },
        scope: AbilityScope::Project(proj_ref.clone()),
        revision: RevisionId::from_bytes([0x6D; 16]),
    };
    let proj_skill_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: personal.space.id.clone(),
                note_id: NoteId::from_bytes([0x6E; 16]),
            },
        },
        scope: AbilityScope::Project(proj_ref.clone()),
        revision: RevisionId::from_bytes([0x6F; 16]),
    };
    let proj_local_role_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: personal.space.id.clone(),
                note_id: NoteId::from_bytes([0x70; 16]),
            },
        },
        scope: AbilityScope::Project(proj_ref.clone()),
        revision: RevisionId::from_bytes([0x71; 16]),
    };
    {
        let mut entries = fixture.catalog.ability_entries.lock().unwrap();
        entries.push(AbilitySummary {
            reference: sys_skill_ref.clone(),
            kind: AbilityKind::Skill,
            name: "lower-tier-slug-skill".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
        entries.push(AbilitySummary {
            reference: proj_role_ref.clone(),
            kind: AbilityKind::Role,
            name: "proj-slug-role".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![AbilitySkillLink::Slug("lower-tier-slug-skill".into())],
            metadata: None,
        });
        entries.push(AbilitySummary {
            reference: proj_skill_ref.clone(),
            kind: AbilityKind::Skill,
            name: "proj-local-slug-skill".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
        entries.push(AbilitySummary {
            reference: proj_local_role_ref.clone(),
            kind: AbilityKind::Role,
            name: "proj-local-slug-role".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![AbilitySkillLink::Slug("proj-local-slug-skill".into())],
            metadata: None,
        });
    }
    // Positive control: Space-wide caller resolves the Project role + System skill cleanly.
    let space_wide_cand = service
        .schedule_ability_candidate(
            ctx.clone(),
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: Some(proj_ref.clone()),
                role: proj_role_ref.identity.clone(),
            },
        )
        .await;
    assert!(
        space_wide_cand.is_ok(),
        "pg={pg}: Space-wide caller must resolve Project role with Slug -> System skill, got {space_wide_cand:?}"
    );
    // Project-pinned DirectHuman (retaining `human_management = true` while setting
    // `grant.project_root = Some(proj_folder)`) must fail closed rather than approving
    // a Slug resolving below Project precedence.
    let proj_pinned_human = auth.restrict_to_project(&proj_ref).unwrap();
    assert!(proj_pinned_human.human_management());
    assert_eq!(
        proj_pinned_human
            .spaces()
            .get(&personal.space.id)
            .and_then(|grant| grant.project_root.as_ref()),
        Some(&proj_folder)
    );
    let pinned_ctx = AccountContext::new(proj_pinned_human, budget());
    let pinned_cand = service
        .schedule_ability_candidate(
            pinned_ctx.clone(),
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: Some(proj_ref.clone()),
                role: proj_role_ref.identity.clone(),
            },
        )
        .await;
    assert!(
        matches!(
            pinned_cand,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: project-pinned DirectHuman must fail ResourceNotFound on Project role with Slug -> System skill, got {pinned_cand:?}"
    );
    // Positive control: the same project-pinned DirectHuman approves a Project role
    // whose Slug resolves to a Project-scoped skill.
    let pinned_local_cand = service
        .schedule_ability_candidate(
            pinned_ctx.clone(),
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: Some(proj_ref.clone()),
                role: proj_local_role_ref.identity.clone(),
            },
        )
        .await;
    assert!(
        pinned_local_cand.is_ok(),
        "pg={pg}: project-pinned DirectHuman must resolve Project role with Project-scoped Slug skill, got {pinned_local_cand:?}"
    );
    // Directly exercise `ApprovalRefs::matches` via `create_schedule` with the
    // Project role + System skill under the project-pinned DirectHuman.
    let mut pinned_def = base_def.clone();
    pinned_def.title = "Pinned Slug Reject".into();
    pinned_def.project = Some(proj_ref.clone());
    pinned_def.approved_role = proj_role_ref.clone();
    let pinned_create = service
        .create_schedule(
            pinned_ctx,
            AccountMutation {
                identity: identity(&service, &ctx, 248).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0x72; 16]),
                    definition: pinned_def,
                    approved_skills: vec![sys_skill_ref],
                    next_slot: tick(t0 + 600_000),
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            pinned_create,
            Err(PortError::Domain(DomainError::ValidationFailed {
                ref diagnostic
            })) if diagnostic.reason == ValidationReason::InvalidState
        ),
        "pg={pg}: project-pinned create_schedule must reject System skill for Project role Slug with InvalidState, got {pinned_create:?}"
    );

    // Sibling-project unqualified Note-link isolation & Space precedence/mute:
    // A project-scoped schedule in `proj_ref` (P1) must NOT resolve an
    // unqualified `AbilitySkillLink::Note { space_id: None, note_id }` stored
    // in sibling project `P2` of the same Space; adding a Space-level skill of
    // the same NoteId resolves cleanly until muted.
    let sibling_proj_id = FolderId::from_bytes([0x73; 16]);
    let sibling_proj_ref = FolderRef {
        space_id: personal.space.id.clone(),
        folder_id: sibling_proj_id.clone(),
    };
    fixture.catalog.project_entries.lock().unwrap().insert(
        (personal.space.id.clone(), sibling_proj_id),
        project_info(sibling_proj_ref.clone(), "Sibling P2", "sibling-p2"),
    );
    let shared_note_id = NoteId::from_bytes([0x74; 16]);
    let sibling_skill_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: personal.space.id.clone(),
                note_id: shared_note_id.clone(),
            },
        },
        scope: AbilityScope::Project(sibling_proj_ref.clone()),
        revision: RevisionId::from_bytes([0x75; 16]),
    };
    let unq_note_role_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: personal.space.id.clone(),
                note_id: NoteId::from_bytes([0x76; 16]),
            },
        },
        scope: AbilityScope::Project(proj_ref.clone()),
        revision: RevisionId::from_bytes([0x77; 16]),
    };
    {
        let mut entries = fixture.catalog.ability_entries.lock().unwrap();
        entries.push(AbilitySummary {
            reference: sibling_skill_ref.clone(),
            kind: AbilityKind::Skill,
            name: "sibling-only-skill".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: Vec::new(),
            metadata: None,
        });
        entries.push(AbilitySummary {
            reference: unq_note_role_ref.clone(),
            kind: AbilityKind::Role,
            name: "p1-unq-note-role".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![AbilitySkillLink::Note {
                space_id: None,
                note_id: shared_note_id.clone(),
            }],
            metadata: None,
        });
    }
    let sibling_unq_err = service
        .schedule_ability_candidate(
            ctx.clone(),
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: Some(proj_ref.clone()),
                role: unq_note_role_ref.identity.clone(),
            },
        )
        .await;
    assert!(
        matches!(
            sibling_unq_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: project-scoped approval must ignore sibling-project unqualified Note link, got {sibling_unq_err:?}"
    );
    // Add a Space-scoped skill in the same Space with the same NoteId -> now resolves!
    let space_skill_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: personal.space.id.clone(),
                note_id: shared_note_id.clone(),
            },
        },
        scope: AbilityScope::Space(personal.space.id.clone()),
        revision: RevisionId::from_bytes([0x78; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: space_skill_ref.clone(),
            kind: AbilityKind::Skill,
            name: "space-level-skill".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: Vec::new(),
            metadata: None,
        });
    let space_unq_ok = service
        .schedule_ability_candidate(
            ctx.clone(),
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: Some(proj_ref.clone()),
                role: unq_note_role_ref.identity.clone(),
            },
        )
        .await
        .expect("Space-scoped skill must resolve unqualified Note link for project-scoped role");
    assert_eq!(space_unq_ok.approved_skills, vec![space_skill_ref.clone()]);
    // Mute that Space-scoped skill -> candidate resolution must fail closed.
    service
        .set_ability_mute(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 249).await,
                input: SetAbilityMute {
                    ability: space_skill_ref.identity.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let muted_unq_err = service
        .schedule_ability_candidate(
            ctx.clone(),
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: Some(proj_ref.clone()),
                role: unq_note_role_ref.identity.clone(),
            },
        )
        .await;
    assert!(
        matches!(
            muted_unq_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: muted Space-scoped unqualified Note link must fail ResourceNotFound, got {muted_unq_err:?}"
    );

    // Expired `ScheduleAbilityLease::pin_deadline` must abort schedule claim
    // with `CommitEffect::NotCommitted` and leave zero run/outbox writes.
    let exp_sched_id = ScheduleId::from_bytes([0x79; 16]);
    let mut exp_def = base_def.clone();
    exp_def.title = "Expired Pin Deadline".into();
    let exp_slot = tick(t0);
    let exp_created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 250).await,
                input: CreateSchedule {
                    id: exp_sched_id.clone(),
                    definition: exp_def,
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    *fixture.catalog.pin_deadline.lock().unwrap() =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
    let expired_claim = service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: exp_sched_id.clone(),
                slot: exp_slot,
                current_role: role.clone(),
                expected: exp_created.revision,
            },
        )
        .await;
    *fixture.catalog.pin_deadline.lock().unwrap() = None;
    assert!(
        matches!(
            expired_claim,
            Err(PortError::Unavailable(ref f) | PortError::DeadlineExceeded(ref f))
                if f.effect() == notarium_core::error::CommitEffect::NotCommitted
        ),
        "pg={pg}: expired ScheduleAbilityLease::pin_deadline must fail with CommitEffect::NotCommitted, got {expired_claim:?}"
    );
    let runs_after_expired = service
        .list_schedule_runs(
            ScheduleRunContext::Owner(Box::new(ctx.clone())),
            exp_sched_id.clone(),
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap();
    assert!(
        runs_after_expired.items.is_empty(),
        "pg={pg}: expired pin_deadline claim must leave zero schedule_runs rows"
    );

    // `ScheduleAbilityPin::ProjectUnavailable` separation:
    // 1. A project-scoped schedule whose project disappears pauses on claim with
    //    `SchedulePauseReason::SpaceUnavailable` (NOT `RoleChanged`).
    // 2. Creating a new schedule on that unavailable project fails with
    //    `DomainError::ResourceNotFound` (NOT `InvalidState`).
    let proj_sched_id = ScheduleId::from_bytes([0x7A; 16]);
    let mut proj_def = base_def.clone();
    proj_def.title = "Project Unavailable Check".into();
    proj_def.project = Some(proj_ref.clone());
    let proj_created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 251).await,
                input: CreateSchedule {
                    id: proj_sched_id.clone(),
                    definition: proj_def.clone(),
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    // Remove `proj_ref` from the catalog so `pin_schedule_approval` returns `ProjectUnavailable`.
    fixture
        .catalog
        .project_entries
        .lock()
        .unwrap()
        .remove(&(proj_ref.space_id.clone(), proj_ref.folder_id.clone()));
    let unavail_claim = service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: proj_sched_id.clone(),
                slot: exp_slot,
                current_role: role.clone(),
                expected: proj_created.revision,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(
            unavail_claim,
            ScheduleClaim::Paused(SchedulePauseReason::SpaceUnavailable)
        ),
        "pg={pg}: missing schedule project must pause with SpaceUnavailable (not RoleChanged), got {unavail_claim:?}"
    );
    let create_missing_proj = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 252).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0x7B; 16]),
                    definition: proj_def,
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            create_missing_proj,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: create_schedule with unavailable project must fail ResourceNotFound (not InvalidState), got {create_missing_proj:?}"
    );

    // `precheck_keeper_catalog` closed-read ordering:
    // When the approved role's revision has drifted in Canonical (which would cause
    // `probe_schedule_approval` to return `RoleModifiedReconsent`), revoked/muted/stale
    // Keepers MUST fail closed BEFORE probing Canonical:
    //  1. Muted approved role -> `AuthenticationFailed` (NOT `RoleModifiedReconsent`)
    //  2. Stale `history.incarnation` -> `HistoryIncarnationMismatch` (NOT `RoleModifiedReconsent`)
    //  3. Paused schedule (`paused_reason IS NOT NULL`) -> `AuthenticationFailed` (NOT `RoleModifiedReconsent`)
    //  4. Paired live control (unmuted, unpaused, matching history, drifted role rev) -> `RoleModifiedReconsent`.
    let precheck_sched_id = ScheduleId::from_bytes([0x7C; 16]);
    let mut precheck_def = base_def.clone();
    precheck_def.title = "Precheck Ordering".into();
    let precheck_created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 253).await,
                input: CreateSchedule {
                    id: precheck_sched_id.clone(),
                    definition: precheck_def.clone(),
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let (claimed_sched, keeper_ctx, claimed_run_id) = match service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: precheck_sched_id.clone(),
                slot: exp_slot,
                current_role: role.clone(),
                expected: precheck_created.revision,
            },
        )
        .await
        .unwrap()
    {
        ScheduleClaim::Claimed {
            schedule,
            context,
            run,
            ..
        } => (schedule, context, run),
        other => panic!("pg={pg}: expected Claimed for precheck ordering test, got {other:?}"),
    };
    let keeper_acct = AccountContext::new(keeper_ctx.auth().clone(), budget());
    // 0. Monotonic `restrict_to_project` narrowing on a Space-wide Keeper MUST succeed
    //    through `precheck_keeper_catalog` (`whoami` / `query_disclosure` / `embed`),
    //    while a forged `GrantId` must fail closed with `AuthenticationFailed`.
    let narrowed_keeper_auth = keeper_ctx
        .auth()
        .restrict_to_project(&FolderRef {
            space_id: personal.space.id.clone(),
            folder_id: FolderId::from_bytes([0xFB; 16]),
        })
        .expect("Space-wide Keeper must support restrict_to_project narrowing");
    let narrowed_whoami = service
        .whoami(AccountContext::new(narrowed_keeper_auth, budget()))
        .await;
    assert!(
        narrowed_whoami.is_ok(),
        "pg={pg}: project-narrowed Space-wide Keeper must pass precheck_keeper_catalog, got {narrowed_whoami:?}"
    );
    // Paired positive control vs forged `GrantId` Keeper (differing ONLY in `GrantId`).
    let build_keeper_with_grant = |grant: GrantId| {
        EngineAuthContext::for_human(
            VerifiedHuman::attest(
                auth.principal().clone(),
                grant,
                auth.spaces().clone(),
                false,
            )
            .with_instance_space(auth.instance_space().cloned())
            .with_credential(keeper_ctx.auth().credential().cloned().unwrap()),
        )
        .for_keeper_with_abilities(
            claimed_run_id.clone(),
            personal.space.id.clone(),
            None,
            BTreeSet::new(),
            BTreeSet::from(["inst-guard-role".to_owned()]),
        )
        .unwrap()
        .with_verified_keeper_log(keeper_ctx.auth().keeper_log().cloned().unwrap())
        .unwrap()
    };
    let legit_rebuilt_whoami = service
        .whoami(AccountContext::new(
            build_keeper_with_grant(keeper_ctx.auth().grant().clone()),
            budget(),
        ))
        .await;
    assert!(
        legit_rebuilt_whoami.is_ok(),
        "pg={pg}: Keeper rebuilt with authentic GrantId must pass whoami, got {legit_rebuilt_whoami:?}"
    );
    let forged_grant_whoami = service
        .whoami(AccountContext::new(
            build_keeper_with_grant(GrantId::from_bytes([0xE9; 16])),
            budget(),
        ))
        .await;
    assert!(
        matches!(
            forged_grant_whoami,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: Keeper with forged GrantId must fail AuthenticationFailed, got {forged_grant_whoami:?}"
    );

    // 0b. Symmetric `instance_space` divergence (`Some(I1) -> None` and `None -> Some(I1)`)
    //     must fail closed with `AuthenticationFailed` in BOTH `precheck_keeper_catalog`
    //     and `scheduled_context`.
    let deactivate_inst_sql = if pg {
        "UPDATE v1_control.space_admission SET state = 'archived' WHERE space_id IN (SELECT space_id FROM v1_control.instance_space)"
    } else {
        "UPDATE space_admission SET state = 'archived' WHERE space_id IN (SELECT space_id FROM instance_space)"
    };
    let reactivate_inst_sql = if pg {
        "UPDATE v1_control.space_admission SET state = 'active' WHERE space_id IN (SELECT space_id FROM v1_control.instance_space)"
    } else {
        "UPDATE space_admission SET state = 'active' WHERE space_id IN (SELECT space_id FROM instance_space)"
    };
    // Mid-probe `Some(I1) -> None` (catches `scheduled_context` divergence after `precheck` succeeded):
    fixture
        .catalog
        .ability_tip_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let (mid_probe_diverge, ()) = tokio::join!(service.whoami(keeper_acct.clone()), async {
        fixture
            .catalog
            .ability_tip_gate
            .entered
            .acquire()
            .await
            .unwrap()
            .forget();
        fixture.observer.execute(deactivate_inst_sql).await;
        fixture.catalog.ability_tip_gate.release.add_permits(1);
    });
    assert!(
        matches!(
            mid_probe_diverge,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: mid-probe Some(I1)->None instance_space divergence in scheduled_context must fail AuthenticationFailed, got {mid_probe_diverge:?}"
    );
    // Pre-probe `Some(I1) -> None` (catches `precheck_keeper_catalog` while Instance Space is inactive):
    let precheck_some_to_none = service.whoami(keeper_acct.clone()).await;
    assert!(
        matches!(
            precheck_some_to_none,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: Some(I1)->None instance_space divergence in precheck_keeper_catalog must fail AuthenticationFailed, got {precheck_some_to_none:?}"
    );
    // Claim a fresh schedule while Instance Space is inactive so its Keeper has `instance_space == None`,
    // confirm positive control while inactive, then reactivate Instance Space (`None -> Some(I1)`):
    let no_inst_sched_id = ScheduleId::from_bytes([0x7D; 16]);
    let mut no_inst_def = base_def.clone();
    no_inst_def.title = "No Instance Space Divergence".into();
    // Create the schedule after briefly reactivating (minting requires Instance Skill read), then deactivate before claim.
    fixture.observer.execute(reactivate_inst_sql).await;
    let no_inst_created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 239).await,
                input: CreateSchedule {
                    id: no_inst_sched_id.clone(),
                    definition: no_inst_def,
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    fixture.observer.execute(deactivate_inst_sql).await;
    let no_inst_keeper_ctx = match service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: no_inst_sched_id,
                slot: exp_slot,
                current_role: role.clone(),
                expected: no_inst_created.revision,
            },
        )
        .await
        .unwrap()
    {
        ScheduleClaim::Claimed { context, .. } => context,
        other => panic!("pg={pg}: expected Claimed while Instance Space archived, got {other:?}"),
    };
    assert!(
        no_inst_keeper_ctx.auth().instance_space().is_none(),
        "pg={pg}: Keeper claimed with archived Instance Space must have instance_space == None"
    );
    let no_inst_keeper_acct = AccountContext::new(no_inst_keeper_ctx.auth().clone(), budget());
    assert!(
        service.whoami(no_inst_keeper_acct.clone()).await.is_ok(),
        "pg={pg}: positive control — Keeper with instance_space == None must pass whoami while Instance Space stays inactive"
    );
    // Reactivate Instance Space (`None -> Some(I1)`) -> must fail AuthenticationFailed!
    fixture.observer.execute(reactivate_inst_sql).await;
    let precheck_none_to_some = service.whoami(no_inst_keeper_acct).await;
    assert!(
        matches!(
            precheck_none_to_some,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: None->Some(I1) instance_space divergence in precheck_keeper_catalog must fail AuthenticationFailed, got {precheck_none_to_some:?}"
    );

    // 0b2. Mid-pin `instance_space` TOCTOU between precheck and commit/revalidation must fail
    //      closed with `ControlRevisionConflict` in `claim_schedule`, `create_schedule`, and
    //      `schedule_ability_candidate`.
    let toctou_sched_id = ScheduleId::from_bytes([0x81; 16]);
    let mut toctou_def = base_def.clone();
    toctou_def.title = "Instance Space TOCTOU".into();
    let toctou_created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 241).await,
                input: CreateSchedule {
                    id: toctou_sched_id.clone(),
                    definition: toctou_def.clone(),
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    // `claim_schedule`: `None -> Some(I1)` mid-pin.
    fixture.observer.execute(deactivate_inst_sql).await;
    fixture
        .catalog
        .pin_schedule_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let (claim_none_to_some, ()) = tokio::join!(
        service.claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: toctou_sched_id.clone(),
                slot: exp_slot,
                current_role: role.clone(),
                expected: toctou_created.revision,
            },
        ),
        async {
            fixture
                .catalog
                .pin_schedule_gate
                .entered
                .acquire()
                .await
                .unwrap()
                .forget();
            fixture.observer.execute(reactivate_inst_sql).await;
            fixture.catalog.pin_schedule_gate.release.add_permits(1);
        }
    );
    assert!(
        matches!(
            claim_none_to_some,
            Err(PortError::Domain(
                DomainError::ControlRevisionConflict { .. }
            ))
        ),
        "pg={pg}: claim_schedule None->Some(I1) mid-pin drift must fail ControlRevisionConflict, got {claim_none_to_some:?}"
    );
    // `claim_schedule`: `Some(I1) -> None` mid-pin.
    fixture
        .catalog
        .pin_schedule_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let (claim_some_to_none, ()) = tokio::join!(
        service.claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: toctou_sched_id.clone(),
                slot: exp_slot,
                current_role: role.clone(),
                expected: toctou_created.revision,
            },
        ),
        async {
            fixture
                .catalog
                .pin_schedule_gate
                .entered
                .acquire()
                .await
                .unwrap()
                .forget();
            fixture.observer.execute(deactivate_inst_sql).await;
            fixture.catalog.pin_schedule_gate.release.add_permits(1);
        }
    );
    assert!(
        matches!(
            claim_some_to_none,
            Err(PortError::Domain(
                DomainError::ControlRevisionConflict { .. }
            ))
        ),
        "pg={pg}: claim_schedule Some(I1)->None mid-pin drift must fail ControlRevisionConflict, got {claim_some_to_none:?}"
    );
    // `create_schedule`: `None -> Some(I1)` ABA mid-pin (caller session holds `Some(I1)`).
    fixture
        .catalog
        .pin_schedule_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let create_toctou_id = identity(&service, &ctx, 242).await;
    let (create_none_to_some, ()) = tokio::join!(
        service.create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: create_toctou_id,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0x82; 16]),
                    definition: toctou_def,
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        ),
        async {
            fixture
                .catalog
                .pin_schedule_gate
                .entered
                .acquire()
                .await
                .unwrap()
                .forget();
            fixture.observer.execute(reactivate_inst_sql).await;
            fixture.catalog.pin_schedule_gate.release.add_permits(1);
        }
    );
    assert!(
        matches!(
            create_none_to_some,
            Err(PortError::Domain(
                DomainError::ControlRevisionConflict { .. }
            ))
        ),
        "pg={pg}: create_schedule None->Some(I1) mid-pin drift must fail ControlRevisionConflict, got {create_none_to_some:?}"
    );
    // `schedule_ability_candidate`: `Some(I1) -> None` mid-pin.
    fixture
        .catalog
        .pin_schedule_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let (candidate_some_to_none, ()) = tokio::join!(
        service.schedule_ability_candidate(
            ctx.clone(),
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: None,
                role: role.identity.clone(),
            },
        ),
        async {
            fixture
                .catalog
                .pin_schedule_gate
                .entered
                .acquire()
                .await
                .unwrap()
                .forget();
            fixture.observer.execute(deactivate_inst_sql).await;
            fixture.catalog.pin_schedule_gate.release.add_permits(1);
        }
    );
    assert!(
        matches!(
            candidate_some_to_none,
            Err(PortError::Domain(
                DomainError::ControlRevisionConflict { .. }
            ))
        ),
        "pg={pg}: schedule_ability_candidate Some(I1)->None mid-pin drift must fail ControlRevisionConflict, got {candidate_some_to_none:?}"
    );
    fixture.observer.execute(reactivate_inst_sql).await;

    // `schedule_ability_candidate` must enforce `ScheduleScope::check_mint`:
    // callers that narrowed the active Instance Space out of `auth.spaces()`
    // via `restrict_to_spaces` or `restrict_read_classes` must fail `AccessDenied`
    // rather than silently omitting Instance skills from shadowing resolution.
    let cand_no_inst_spaces = AccountContext::new(
        ctx.auth()
            .restrict_to_spaces(&BTreeSet::from([personal.space.id.clone()])),
        budget(),
    );
    let cand_no_inst_spaces_err = service
        .schedule_ability_candidate(
            cand_no_inst_spaces,
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: None,
                role: role.identity.clone(),
            },
        )
        .await;
    assert!(
        matches!(
            cand_no_inst_spaces_err,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "pg={pg}: schedule_ability_candidate with Instance Space narrowed out via restrict_to_spaces must fail AccessDenied, got {cand_no_inst_spaces_err:?}"
    );
    let cand_no_inst_classes = AccountContext::new(
        ctx.auth()
            .restrict_read_classes(&inst_id, &BTreeSet::new())
            .unwrap(),
        budget(),
    );
    let cand_no_inst_classes_err = service
        .schedule_ability_candidate(
            cand_no_inst_classes,
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: None,
                role: role.identity.clone(),
            },
        )
        .await;
    assert!(
        matches!(
            cand_no_inst_classes_err,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "pg={pg}: schedule_ability_candidate with Instance Space Skill read cleared must fail AccessDenied, got {cand_no_inst_classes_err:?}"
    );

    // Create an extra disposable schedule before flipping `instance_space` to
    // `pending` so we can verify `delete_schedule` and `pause_only` `update_schedule`
    // remain permitted while `schedule_ability_candidate`, `create_schedule`,
    // non-`pause_only` `update_schedule`, and `claim_schedule` all fail retryably (`NotReady`).
    let pending_del_sched_id = ScheduleId::from_bytes([0x91; 16]);
    let mut pending_del_def = base_def.clone();
    pending_del_def.title = "Pending Deletable Schedule".into();
    let pending_del_created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 150).await,
                input: CreateSchedule {
                    id: pending_del_sched_id.clone(),
                    definition: pending_del_def,
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;

    // `claim_schedule`, `schedule_ability_candidate`, `create_schedule`, and
    // non-`pause_only` `update_schedule` while singleton `instance_space` is `pending`
    // (mid-provisioning) must fail retryably (`NotReady`) without burning the schedule
    // slot, while `pause_only` `update_schedule` and `delete_schedule` succeed.
    let pending_inst_sql = if pg {
        "UPDATE v1_control.space_admission SET state = 'pending' WHERE space_id IN (SELECT space_id FROM v1_control.instance_space WHERE singleton = 1)"
    } else {
        "UPDATE space_admission SET state = 'pending' WHERE space_id IN (SELECT space_id FROM instance_space WHERE singleton = 1)"
    };
    fixture.observer.execute(pending_inst_sql).await;
    assert!(matches!(
        service
            .claim_schedule(scheduler(), existing_claim)
            .await
            .unwrap(),
        ScheduleClaim::AlreadyClaimed(_)
    ));
    let pending_cand_err = service
        .schedule_ability_candidate(
            ctx.clone(),
            ScheduleAbilitySelection {
                space: personal.space.id.clone(),
                project: None,
                role: role.identity.clone(),
            },
        )
        .await;
    assert!(
        matches!(
            pending_cand_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::NotReady
        ),
        "pg={pg}: schedule_ability_candidate during pending Instance Space must fail NotReady, got {pending_cand_err:?}"
    );
    let pending_create_err = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 151).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([0x92; 16]),
                    definition: base_def.clone(),
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            pending_create_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::NotReady
        ),
        "pg={pg}: create_schedule during pending Instance Space must fail NotReady, got {pending_create_err:?}"
    );
    let mut pending_non_pause_def = toctou_created.definition.clone();
    pending_non_pause_def.title = "Blocked While Pending".into();
    let pending_update_err = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 152).await,
                input: UpdateSchedule {
                    schedule: toctou_sched_id.clone(),
                    expected: toctou_created.revision,
                    definition: pending_non_pause_def,
                    approved_skills: None,
                    next_slot: toctou_created.next_slot,
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            pending_update_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::NotReady
        ),
        "pg={pg}: non-pause_only update_schedule during pending Instance Space must fail NotReady, got {pending_update_err:?}"
    );
    // `pause_only` update (`paused: true`) and `delete_schedule` MUST remain permitted
    // while `Pending`, whereas unpausing (`paused: false`) must fail `NotReady`.
    let paused_pending = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 153).await,
                input: UpdateSchedule {
                    schedule: pending_del_sched_id.clone(),
                    expected: pending_del_created.revision,
                    definition: pending_del_created.definition.clone(),
                    approved_skills: None,
                    next_slot: pending_del_created.next_slot,
                    paused: true,
                },
            },
        )
        .await
        .expect("pause_only update_schedule must succeed while Instance Space is Pending")
        .value;
    let unpause_pending_err = service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 154).await,
                input: UpdateSchedule {
                    schedule: pending_del_sched_id.clone(),
                    expected: paused_pending.revision,
                    definition: paused_pending.definition.clone(),
                    approved_skills: None,
                    next_slot: paused_pending.next_slot,
                    paused: false,
                },
            },
        )
        .await;
    assert!(
        matches!(
            unpause_pending_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::NotReady
        ),
        "pg={pg}: unpause update_schedule during pending Instance Space must fail NotReady, got {unpause_pending_err:?}"
    );
    service
        .delete_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 155).await,
                input: DeleteSchedule {
                    schedule: pending_del_sched_id,
                    expected: paused_pending.revision,
                },
            },
        )
        .await
        .expect("delete_schedule must succeed while Instance Space is Pending");
    let pending_claim_err = service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: toctou_sched_id.clone(),
                slot: exp_slot,
                current_role: role.clone(),
                expected: toctou_created.revision,
            },
        )
        .await;
    assert!(
        matches!(
            pending_claim_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::NotReady
        ),
        "pg={pg}: claim_schedule during pending Instance Space provisioning must fail NotReady without burning slot, got {pending_claim_err:?}"
    );
    fixture.observer.execute(reactivate_inst_sql).await;
    let post_activate_claim = service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: toctou_sched_id,
                slot: exp_slot,
                current_role: role.clone(),
                expected: toctou_created.revision,
            },
        )
        .await
        .unwrap();
    match post_activate_claim {
        ScheduleClaim::Claimed { context, .. } => {
            assert_eq!(
                context.auth().instance_space(),
                Some(&inst_id),
                "pg={pg}: retried claim after Instance Space activation must pin instance_space"
            );
        }
        other => panic!("pg={pg}: expected Claimed after Instance Space activation, got {other:?}"),
    }

    // 0c. Project-scoped `schedule_history_checked` on `sibling_proj_ref` with rotated
    //     `history.incarnation` must fail `HistoryIncarnationMismatch` BEFORE calling `Catalog::project`.
    let rotated_proj_sched_id = ScheduleId::from_bytes([0x7E; 16]);
    let mut rotated_proj_def = base_def.clone();
    rotated_proj_def.title = "Project History Checked".into();
    rotated_proj_def.project = Some(sibling_proj_ref.clone());
    let rotated_proj_created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 238).await,
                input: CreateSchedule {
                    id: rotated_proj_sched_id.clone(),
                    definition: rotated_proj_def,
                    approved_skills: Vec::new(),
                    next_slot: exp_slot,
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let proj_keeper_ctx = match service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: rotated_proj_sched_id,
                slot: exp_slot,
                current_role: role.clone(),
                expected: rotated_proj_created.revision,
            },
        )
        .await
        .unwrap()
    {
        ScheduleClaim::Claimed { context, .. } => context,
        other => panic!("pg={pg}: expected Claimed for project-scoped schedule, got {other:?}"),
    };
    let proj_keeper_acct = AccountContext::new(proj_keeper_ctx.auth().clone(), budget());
    let orig_proj_history = {
        let mut entries = fixture.catalog.entries.lock().unwrap();
        let entry = entries.get_mut(&personal.space.id).unwrap();
        let old = entry.2.history.clone();
        entry.2.history.incarnation = HistoryIncarnation::from_bytes([0xFC; 16]);
        old
    };
    let project_calls_before = fixture.catalog.project_calls.load(Ordering::SeqCst);
    let stale_proj_whoami = service.whoami(proj_keeper_acct.clone()).await;
    assert!(
        matches!(
            stale_proj_whoami,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
        ),
        "pg={pg}: project-scoped Keeper with rotated Space incarnation must fail HistoryIncarnationMismatch, got {stale_proj_whoami:?}"
    );
    assert_eq!(
        fixture.catalog.project_calls.load(Ordering::SeqCst),
        project_calls_before,
        "pg={pg}: rotated history incarnation must fail closed BEFORE calling Catalog::project"
    );
    // Paired control: restore history incarnation and remove `sibling_proj_ref` -> calls Catalog::project once and returns ResourceNotFound.
    fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get_mut(&personal.space.id)
        .unwrap()
        .2
        .history = orig_proj_history;
    fixture.catalog.project_entries.lock().unwrap().remove(&(
        sibling_proj_ref.space_id.clone(),
        sibling_proj_ref.folder_id.clone(),
    ));
    let restored_missing_proj = service.whoami(proj_keeper_acct).await;
    assert!(
        matches!(
            restored_missing_proj,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "pg={pg}: restored history with missing project must reach Catalog::project and fail ResourceNotFound, got {restored_missing_proj:?}"
    );
    assert_eq!(
        fixture.catalog.project_calls.load(Ordering::SeqCst),
        project_calls_before + 1,
        "pg={pg}: restored history control must invoke Catalog::project exactly once"
    );
    // Drift the approved role's revision in the catalog so `probe_schedule_approval`
    // would return `RoleModifiedReconsent` if reached.
    let orig_role_rev = {
        let mut entries = fixture.catalog.ability_entries.lock().unwrap();
        let entry = entries
            .iter_mut()
            .find(|a| a.reference.identity == role.identity)
            .expect("approved role must exist in catalog");
        let old = entry.reference.revision.clone();
        entry.reference.revision = RevisionId::from_bytes([0xFE; 16]);
        old
    };
    // Paired live control: active, unmuted, matching history -> RoleModifiedReconsent.
    let live_drift = service.whoami(keeper_acct.clone()).await;
    assert!(
        matches!(
            live_drift,
            Err(PortError::Domain(DomainError::RoleModifiedReconsent { .. }))
        ),
        "pg={pg}: live Keeper with drifted role revision must fail RoleModifiedReconsent, got {live_drift:?}"
    );
    // 1. Mute the approved role -> must fail AuthenticationFailed BEFORE Canonical probe.
    service
        .set_ability_mute(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 254).await,
                input: SetAbilityMute {
                    ability: role.identity.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let muted_err = service.whoami(keeper_acct.clone()).await;
    assert!(
        matches!(
            muted_err,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: muted Keeper must fail AuthenticationFailed (not RoleModifiedReconsent), got {muted_err:?}"
    );
    service
        .set_ability_mute(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 255).await,
                input: SetAbilityMute {
                    ability: role.identity.clone(),
                    muted: false,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    // 2. Rotate Space incarnation -> must fail HistoryIncarnationMismatch BEFORE probe_schedule_approval.
    let orig_history = {
        let mut entries = fixture.catalog.entries.lock().unwrap();
        let entry = entries.get_mut(&personal.space.id).unwrap();
        let old = entry.2.history.clone();
        entry.2.history.incarnation = HistoryIncarnation::from_bytes([0xFD; 16]);
        old
    };
    let hist_err = service.whoami(keeper_acct.clone()).await;
    assert!(
        matches!(
            hist_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
        ),
        "pg={pg}: Keeper with rotated history incarnation must fail HistoryIncarnationMismatch (not RoleModifiedReconsent), got {hist_err:?}"
    );
    fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get_mut(&personal.space.id)
        .unwrap()
        .2
        .history = orig_history;
    // 3. Pause the schedule -> must fail AuthenticationFailed BEFORE Canonical probe.
    service
        .update_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 240).await,
                input: UpdateSchedule {
                    schedule: precheck_sched_id,
                    expected: claimed_sched.revision,
                    definition: precheck_def,
                    approved_skills: None,
                    next_slot: claimed_sched.next_slot,
                    paused: true,
                },
            },
        )
        .await
        .unwrap();
    let paused_err = service.whoami(keeper_acct).await;
    assert!(
        matches!(
            paused_err,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "pg={pg}: paused Keeper must fail AuthenticationFailed (not RoleModifiedReconsent), got {paused_err:?}"
    );
    // Restore original role revision cleanly before shutdown.
    if let Some(entry) = fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .iter_mut()
        .find(|a| a.reference.identity == role.identity)
    {
        entry.reference.revision = orig_role_rev;
    }

    drop(service);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_schedule_instance_mint_and_empty_read_hiding() {
    schedule_instance_mint_and_empty_read_hiding(false).await;
}

#[tokio::test]
async fn postgres_schedule_instance_mint_and_empty_read_hiding() {
    schedule_instance_mint_and_empty_read_hiding(true).await;
}

async fn delete_schedule_replay_survives_short_compact_retention(pg: bool) {
    let mut fixture = Fixture::new(pg, "delete_schedule_short_compact_retention").await;
    let mode = AuthenticationMode::TrustedNone {
        owner: PrincipalId::from_bytes([181; 16]),
    };
    let service = fixture.service(mode).await.unwrap();
    service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: None,
            },
        )
        .await
        .unwrap();
    let ctx = AccountContext::new(
        service
            .trusted_none(
                PerimeterAttestation::attest_checked().with_human_management(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let space = service
        .list_spaces(ctx.clone(), ControlPageRequest::new(10, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap()
        .space
        .id;
    let role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "short-retention-role".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([182; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: role.clone(),
            kind: AbilityKind::Role,
            name: "short-retention-role".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
    let cur_settings = service.telemetry_settings(ctx.clone()).await.unwrap();
    service
        .update_telemetry_settings(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 1).await,
                input: TelemetrySettings {
                    compact_retention_days: 1,
                    detailed_retention_days: 1,
                    ..cur_settings
                },
            },
        )
        .await
        .unwrap();
    let created = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 2).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([183; 16]),
                    definition: ScheduleDefinition {
                        space,
                        project: None,
                        title: "Short retention schedule".into(),
                        init_prompt: "Review space".into(),
                        cron: "0 0 12 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: role,
                        limits: RunLimits::default(),
                    },
                    approved_skills: vec![],
                    next_slot: Timestamp::parse("2023-11-15T12:00:00Z").unwrap(),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    // Update at T1, then step wall clock backward by 5 days to T2 before deleting.
    // Monotonic `deleted_at = row.updated_at.max(now)` must keep the tombstone alive
    // through T1 + 30d so `update_schedule` replay within its unexpired 30d receipt
    // window still succeeds.
    let update = AccountMutation {
        identity: identity(&service, &ctx, 3).await,
        input: UpdateSchedule {
            schedule: created.id.clone(),
            expected: created.revision,
            definition: ScheduleDefinition {
                title: "Updated before backward clock step".into(),
                ..created.definition.clone()
            },
            approved_skills: Some(vec![]),
            next_slot: Some(Timestamp::parse("2023-11-15T12:00:00Z").unwrap()),
            paused: false,
        },
    };
    let updated = service
        .update_schedule(ctx.clone(), update.clone())
        .await
        .unwrap()
        .value;

    // Replaying the original request must also validate the stored result.
    // Keep the command fingerprint and all other receipt fields intact.
    let original = fixture
        .observer
        .text("SELECT safe_result FROM control_commands WHERE target='update-schedule'")
        .await;
    let other_owner = PrincipalId::from_bytes([185; 16]);
    let other_id = ScheduleId::from_bytes([186; 16]);
    assert!(original.contains(updated.owner.as_str()) && original.contains(updated.id.as_str()));
    for saved in [
        original.replace(updated.owner.as_str(), other_owner.as_str()),
        original.replace(updated.id.as_str(), other_id.as_str()),
        original.clone(),
    ] {
        let sql = "UPDATE control_commands SET safe_result=$1 WHERE target='update-schedule'";
        let affected = match &mut fixture.observer {
            Observer::Sqlite(conn) => sqlx::query(sql)
                .bind(&saved)
                .execute(conn)
                .await
                .unwrap()
                .rows_affected(),
            Observer::Postgres(conn) => sqlx::query(sql)
                .bind(&saved)
                .execute(conn)
                .await
                .unwrap()
                .rows_affected(),
        };
        assert_eq!(affected, 1);
        let replay = service.update_schedule(ctx.clone(), update.clone()).await;
        if saved == original {
            let replayed = replay.unwrap().value;
            assert_eq!(replayed.id, updated.id);
            assert_eq!(replayed.owner, updated.owner);
        } else {
            assert!(matches!(
                replay,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidState
            ));
        }
    }

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;
    fixture.clock.0.fetch_sub(5 * DAY_MS, Ordering::SeqCst);

    let delete = AccountMutation {
        identity: identity(&service, &ctx, 4).await,
        input: DeleteSchedule {
            schedule: updated.id.clone(),
            expected: updated.revision,
        },
    };
    service
        .delete_schedule(ctx.clone(), delete.clone())
        .await
        .unwrap();

    // Advance to T2 + 2d (> compact_retention_days = 1, < 30-day receipt TTL):
    // tombstone survives and delete_schedule replay succeeds.
    fixture.clock.0.fetch_add(2 * DAY_MS, Ordering::SeqCst);
    let maintenance = || MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
        budget: budget(),
    };
    service.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_schedules")
            .await,
        1,
        "pg={pg}: deleted schedule tombstone must survive short compact_retention_days while 30d receipt lives"
    );
    service
        .delete_schedule(ctx.clone(), delete.clone())
        .await
        .expect("pg={pg}: idempotent delete_schedule replay within 30d window must succeed");

    // Advance +29d more (now = T2 + 31d = T1 + 26d): past T2 + 30d, still < T1 + 30d!
    // Monotonic `deleted_at >= T1` must preserve the tombstone so `update_schedule`
    // replay still succeeds while its 30d receipt is unexpired.
    fixture.clock.0.fetch_add(29 * DAY_MS, Ordering::SeqCst);
    service.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_schedules")
            .await,
        1,
        "pg={pg}: monotonic deleted_at must preserve tombstone through earlier update_schedule 30d window"
    );
    service
        .update_schedule(ctx.clone(), update)
        .await
        .expect("pg={pg}: update_schedule replay within unexpired 30d receipt must succeed after backward-clock delete");

    // Advance +5d more (now = T1 + 31d): with no pending revocations, the expired
    // receipts and childless tombstone for schedule 1 prune cleanly.
    fixture.clock.0.fetch_add(5 * DAY_MS, Ordering::SeqCst);
    service.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_schedules")
            .await,
        0,
        "pg={pg}: childless deleted schedule tombstone must prune once all 30d receipts expire"
    );

    // Now verify undelivered revocation_events past 30 days: create and delete a
    // second schedule, simulate its Schedule revocation remaining undelivered, and
    // advance +35d (> 30d). Both the expired `delete-schedule` receipt and the
    // childless tombstone must survive so replay succeeds and flushes the revocation.
    let created2 = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 5).await,
                input: CreateSchedule {
                    id: ScheduleId::from_bytes([184; 16]),
                    definition: created.definition.clone(),
                    approved_skills: vec![],
                    next_slot: Timestamp::parse("2023-11-15T12:00:00Z").unwrap(),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    let delete2 = AccountMutation {
        identity: identity(&service, &ctx, 6).await,
        input: DeleteSchedule {
            schedule: created2.id.clone(),
            expected: created2.revision,
        },
    };
    service
        .delete_schedule(ctx.clone(), delete2.clone())
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE revocation_events SET delivered_at = NULL")
        .await;
    fixture.clock.0.fetch_add(35 * DAY_MS, Ordering::SeqCst);
    service.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_schedules")
            .await,
        1,
        "pg={pg}: deleted schedule tombstone must survive past 30d while revocation_events are undelivered"
    );
    service.delete_schedule(ctx.clone(), delete2).await.expect(
        "pg={pg}: delete_schedule replay must succeed while revocation is undelivered past 30d",
    );

    // Once revocations are delivered (by the replay above), cleanup prunes the expired
    // receipt and childless tombstone cleanly.
    service.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_schedules")
            .await,
        0,
        "pg={pg}: childless deleted schedule tombstone must prune once 30d receipt and revocations clear"
    );

    // The registry has not restarted. Its old deletion notice must not
    // cancel a Keeper for a new schedule that reuses the released ID.
    let recreated = service
        .create_schedule(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 7).await,
                input: CreateSchedule {
                    id: created.id,
                    definition: created.definition,
                    approved_skills: vec![],
                    next_slot: created.next_slot.unwrap(),
                    paused: false,
                },
            },
        )
        .await
        .unwrap()
        .value;
    assert!(recreated.config_revision.get() > updated.config_revision.get() + 1);
    assert_eq!(recreated.revision, recreated.config_revision);
    let ScheduleClaim::Claimed { context, .. } = service
        .claim_schedule(
            scheduler(),
            ClaimSchedule {
                schedule: recreated.id,
                slot: recreated.next_slot.unwrap(),
                current_role: recreated.definition.approved_role,
                expected: recreated.revision,
            },
        )
        .await
        .unwrap()
    else {
        panic!("recreated schedule did not issue its first slot");
    };
    let selectors = context
        .auth()
        .selectors_for_revocation([&context.scope().space_id])
        .unwrap();
    let _registration = fixture
        .revoker
        .register(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                budget: budget(),
            },
            selectors,
            Cancellation::default(),
        )
        .await
        .unwrap();

    drop(service);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_delete_schedule_replay_survives_short_compact_retention() {
    delete_schedule_replay_survives_short_compact_retention(false).await;
}

#[tokio::test]
async fn postgres_delete_schedule_replay_survives_short_compact_retention() {
    delete_schedule_replay_survives_short_compact_retention(true).await;
}

async fn filtered_revalidation_enforces_max_auth_spaces_budget(postgres: bool) {
    let mut fixture = Fixture::new(postgres, "filtered_revalidation_budget").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new("budget overflow fixture".into())),
            },
        )
        .await
        .unwrap();
    let token = bootstrap.session.unwrap().token;
    let auth = service
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    let ctx = AccountContext::new(auth, budget());
    let personal = service
        .list_spaces(ctx.clone(), ControlPageRequest::new(200, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap();
    let shared_space = SpaceId::from_bytes([0xD1; 16]);
    service
        .create_space(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 1).await,
                input: CreateSpace {
                    id: shared_space.clone(),
                    kind: SpaceKind::Shared,
                    name: "budget-overflow-shared".into(),
                },
            },
        )
        .await
        .unwrap();

    // Reopen ControlService with max_auth_spaces = 1 while the user has 2 active spaces.
    let bounded = Arc::new(
        ControlService::open(
            fixture.store.clone(),
            fixture.catalog.clone(),
            fixture.revoker.clone(),
            fixture.clock.clone(),
            notarium_control::service::ControlConfig {
                authentication: AuthenticationMode::Password,
                resource_uri: "https://resource.example/".into(),
                max_auth_spaces: 1,
                schedule_limits: RunLimits::HARD_CEILING,
            },
            budget(),
        )
        .await
        .unwrap(),
    );

    // PrimaryOnly filtered revalidation (`lookup_mcp_dedup`) must return BudgetExceeded,
    // not a backend column-decode Unavailable error on PostgreSQL.
    let dedup_err = bounded
        .lookup_mcp_dedup(
            ctx.clone(),
            McpDedupKey {
                actor: ctx.auth().principal().to_string(),
                request_key: CommandKey::from_bytes([0xD2; 16]),
                request_hash: ContentDigest::from_bytes([0xD3; 32]),
                operation: "probe".into(),
                caller: None,
            },
        )
        .await
        .expect_err("filtered PrimaryOnly revalidation over max_auth_spaces must fail");
    assert!(
        matches!(
            dedup_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "expected BudgetExceeded from PrimaryOnly filtered revalidation, got {dedup_err:?}"
    );

    // Spaces(&[target]) filtered revalidation (`select_provider`) must also return BudgetExceeded.
    let providers = ProviderService::new(
        bounded.clone(),
        provider::keyring(&mut fixture).await,
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        Arc::new(NoEgress),
        ProviderConfig::default(),
    )
    .unwrap();
    let select_err = providers
        .select_provider(
            SpaceContext::new(ctx.auth().clone(), personal.history.clone(), budget()).unwrap(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: None,
                model: None,
                project: None,
            },
        )
        .await
        .expect_err("filtered Spaces revalidation over max_auth_spaces must fail");
    assert!(
        matches!(
            select_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ),
        "expected BudgetExceeded from Spaces filtered revalidation, got {select_err:?}"
    );

    drop(providers);
    drop(bounded);
    drop(service);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_filtered_revalidation_enforces_max_auth_spaces_budget() {
    filtered_revalidation_enforces_max_auth_spaces_budget(false).await;
}

#[tokio::test]
async fn postgres_filtered_revalidation_enforces_max_auth_spaces_budget() {
    filtered_revalidation_enforces_max_auth_spaces_budget(true).await;
}
