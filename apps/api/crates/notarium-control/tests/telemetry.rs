#[allow(dead_code)]
#[path = "support/provider.rs"]
mod provider;
#[allow(dead_code)]
mod support;
use notarium_control::{
    service::{AuthenticationMode, ControlService},
    store::{TargetPage, TargetRecord, TargetTable},
};
use notarium_core::{
    DomainError,
    auth::*,
    error::{PortError, ValidationReason},
    ids::*,
    model::HistoryScope,
    ports::{control::*, *},
    receipt::AccountCommandIdentity,
};
use provider::keyring;
use std::{collections::BTreeMap, sync::atomic::Ordering};
use support::*;
fn maintenance() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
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
fn start(id: u8) -> BeginAgentCall {
    BeginAgentCall {
        call: RequestId::from_bytes([id; 16]),
        request: RequestId::from_bytes([id; 16]),
        episode: None,
        operation: AgentOperation::Search,
        transport: AgentTransport::Mcp,
        effect: AgentEffect::Read,
        input_bytes: 128,
    }
}
fn finish(id: u8, detail: AgentCallDetail) -> FinishAgentCall {
    FinishAgentCall {
        call: RequestId::from_bytes([id; 16]),
        outcome: AgentOutcome::Succeeded,
        failure: None,
        output_bytes: 256,
        detail: Some(detail),
    }
}
async fn exercise(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "telemetry").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let boot = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new("telemetry fixture password".into())),
            },
        )
        .await
        .unwrap();
    let token = boot.session.unwrap().token;
    let ctx = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let settings = service.telemetry_settings(ctx.clone()).await.unwrap();
    assert!(!settings.detailed_enabled);
    assert_eq!(
        (
            settings.compact_retention_days,
            settings.detailed_retention_days
        ),
        (90, 30)
    );
    let payload = AgentCallDetail {
        resources: vec![
            TelemetryResource::Space(boot.account.personal_space.clone().unwrap()),
            TelemetryResource::Space(SpaceId::from_bytes([99; 16])),
        ],
        counters: vec![CounterSample {
            counter: AgentCounter::CacheHits,
            value: 3,
        }],
        steps: vec![AgentStepSummary {
            operation: AgentOperation::Search,
            outcome: AgentOutcome::Succeeded,
            duration_ms: 12,
        }],
    };
    let mut forbidden = serde_json::to_value(&payload).unwrap();
    forbidden["prompt"] = "must not persist".into();
    assert!(serde_json::from_value::<AgentCallDetail>(forbidden).is_err());
    service
        .begin_agent_call(ctx.clone(), start(1))
        .await
        .unwrap();
    service
        .begin_agent_call(ctx.clone(), start(1))
        .await
        .unwrap();
    let mut reused = start(1);
    reused.input_bytes = 129;
    assert!(service.begin_agent_call(ctx.clone(), reused).await.is_err());
    service
        .finish_agent_call(maintenance(), finish(1, payload.clone()))
        .await
        .unwrap();
    assert!(
        service
            .get_agent_call(ctx.clone(), RequestId::from_bytes([1; 16]))
            .await
            .unwrap()
            .detail
            .is_none()
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_call_details")
            .await,
        0
    );
    let delegated = AccountContext::new(ctx.auth().for_pat(BTreeMap::new()).unwrap(), budget());
    assert!(service.telemetry_settings(delegated.clone()).await.is_err());
    // Bump the admin's user revision independently of `agent_telemetry_config.version`
    // so live `update_telemetry_settings` and replay exercise diverging counters.
    let _ep = service
        .start_or_resume_episode(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 90).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: EpisodeId::from_bytes([0x90; 16]),
                        name: Some("bump-owner-rev".into()),
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: ExpectedEpisodeProject::Any,
                },
            },
        )
        .await
        .unwrap();
    let enable = AccountMutation {
        identity: identity(&service, &ctx, 1).await,
        input: TelemetrySettings {
            detailed_enabled: true,
            ..settings
        },
    };
    assert_ne!(
        enable.identity.expected, enable.input.revision,
        "owner.revision must diverge from agent_telemetry_config.version before update"
    );
    let enabled = service
        .update_telemetry_settings(ctx.clone(), enable.clone())
        .await
        .unwrap();
    assert!(enabled.value.detailed_enabled);
    assert_eq!(enabled.value.revision.get(), 1);
    let replayed = service
        .update_telemetry_settings(ctx.clone(), enable)
        .await
        .unwrap();
    assert!(replayed.replayed);
    assert_eq!(replayed.value.revision, enabled.value.revision);
    service
        .begin_agent_call(ctx.clone(), start(2))
        .await
        .unwrap();
    service
        .finish_agent_call(maintenance(), finish(2, payload.clone()))
        .await
        .unwrap();
    let full = service
        .get_agent_call(ctx.clone(), RequestId::from_bytes([2; 16]))
        .await
        .unwrap();
    assert_eq!(full.detail.unwrap().resources.len(), 1);
    // An external caller whose Space membership narrowed mid-call must be
    // rejected by `record_agent_retrieval` (`check_external_read_not_narrowed`)
    // without committing any `agent_retrievals` row.
    let revoked_space_id = SpaceId::from_bytes([0xE9; 16]);
    let mut stale_spaces = ctx.auth().spaces().clone();
    stale_spaces.insert(
        revoked_space_id.clone(),
        SpaceGrant {
            role: SpaceRole::Viewer,
            read_classes: notarium_core::classes::DocClass::all(),
            write_classes: std::collections::BTreeSet::new(),
            project_root: None,
        },
    );
    let mut stale_human = VerifiedHuman::attest(
        ctx.auth().principal().clone(),
        ctx.auth().grant().clone(),
        stale_spaces,
        false,
    )
    .with_human_management(ctx.auth().human_management())
    .with_instance_space(ctx.auth().instance_space().cloned());
    if let Some(cred) = ctx.auth().credential().cloned() {
        stale_human = stale_human.with_credential(cred);
    }
    let stale_ext_ctx = AccountContext::new(EngineAuthContext::for_human(stale_human), budget());
    let stale_retrieval_id = RequestId::from_bytes([0xE9; 16]);
    let ret_err = service
        .record_agent_retrieval(
            stale_ext_ctx,
            AgentRetrieval {
                id: stale_retrieval_id.clone(),
                call: Some(RequestId::from_bytes([2; 16])),
                kind: RetrievalKind::FullText,
                result_count: 1,
                hits: vec![notarium_core::model::NoteRef {
                    space_id: revoked_space_id,
                    note_id: NoteId::from_bytes([0xE9; 16]),
                }],
                top_score: Some(0.9),
            },
        )
        .await;
    assert!(
        matches!(
            ret_err,
            Err(notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ResourceNotFound
            ))
        ),
        "narrowed external caller must be rejected from record_agent_retrieval, got {:?}",
        ret_err
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_retrievals")
            .await,
        0,
        "rejected record_agent_retrieval must leave 0 rows in agent_retrievals"
    );
    // Space-narrowed PATs cannot inspect account-wide agent call logs.
    assert!(matches!(
        service
            .get_agent_call(delegated.clone(), RequestId::from_bytes([2; 16]))
            .await,
        Err(notarium_core::error::PortError::Domain(
            notarium_core::DomainError::AccessDenied
        ))
    ));
    assert!(matches!(
        service
            .list_agent_calls(
                delegated.clone(),
                ControlPageRequest::new(10, None).unwrap()
            )
            .await,
        Err(notarium_core::error::PortError::Domain(
            notarium_core::DomainError::AccessDenied
        ))
    ));
    // A PAT whose Space grants all lack read_classes drops those Spaces,
    // marks spaces_narrowed, and is rejected from account-wide call inspection.
    let mut no_read_grants = ctx.auth().spaces().clone();
    for grant in no_read_grants.values_mut() {
        grant.read_classes.clear();
    }
    let unreadable_auth = ctx.auth().for_pat(no_read_grants).unwrap();
    assert!(unreadable_auth.spaces().is_empty() && unreadable_auth.is_space_narrowed());
    let unreadable = AccountContext::new(unreadable_auth, budget());
    assert!(matches!(
        service
            .get_agent_call(unreadable, RequestId::from_bytes([2; 16]))
            .await,
        Err(notarium_core::error::PortError::Domain(
            notarium_core::DomainError::AccessDenied
        ))
    ));

    // Verify keyset pagination across calls with limit=1 (exercises tuple cursor `(started_at, call_id)`).
    let mut seen_calls = Vec::new();
    let mut call_cursor = None;
    loop {
        let page = service
            .list_agent_calls(
                ctx.clone(),
                ControlPageRequest::new(1, call_cursor).unwrap(),
            )
            .await
            .unwrap();
        seen_calls.extend(page.items.into_iter().map(|c| c.start.call));
        if page.continuation.is_none() {
            break;
        }
        call_cursor = page.continuation;
    }
    assert_eq!(seen_calls.len(), 2);

    // Tainted, ProposalRead, and un-narrowed InAppProvider contexts must be rejected from telemetry reads.
    let tainted_auth = ctx.auth().with_staged_taint();
    tainted_auth.taint().mark_external_read();
    let tainted_ctx = AccountContext::new(tainted_auth, budget());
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
    let proposal_ro = AccountContext::new(
        EngineAuthContext::for_proposal_human(
            ctx.auth(),
            verified_prop,
            ProposalHumanAccess::ReadOnly,
        )
        .unwrap(),
        budget(),
    );
    let personal_space = boot.account.personal_space.clone().unwrap();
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
            AgentRunId::from_bytes([0x54; 16]),
            personal_space.clone(),
            notarium_core::auth::ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            InAppProviderScope {
                provider: ProviderResourceId::from_bytes([0x55; 16]),
                model: ModelProfileId::from_bytes([0x56; 16]),
                primary_space: personal_space,
                primary_project: None,
                primary_classes: std::collections::BTreeSet::from([
                    notarium_core::classes::DocClass::UserDoc,
                    notarium_core::classes::DocClass::Skill,
                ]),
            },
            all_consented,
        )
        .unwrap();
    assert!(!iap_auth.is_space_narrowed());
    let iap_ctx = AccountContext::new(iap_auth, budget());
    for restricted in [&tainted_ctx, &proposal_ro, &iap_ctx] {
        assert!(matches!(
            service
                .get_agent_call(restricted.clone(), RequestId::from_bytes([2; 16]))
                .await,
            Err(notarium_core::error::PortError::Domain(
                notarium_core::DomainError::AccessDenied
            ))
        ));
        assert!(matches!(
            service
                .list_agent_calls(
                    restricted.clone(),
                    ControlPageRequest::new(10, None).unwrap()
                )
                .await,
            Err(notarium_core::error::PortError::Domain(
                notarium_core::DomainError::AccessDenied
            ))
        ));
    }
    service
        .finish_agent_call(maintenance(), finish(2, payload.clone()))
        .await
        .unwrap();
    let mut reused = finish(2, payload.clone());
    reused.output_bytes = 257;
    assert!(
        service
            .finish_agent_call(maintenance(), reused)
            .await
            .is_err()
    );
    assert!(
        service
            .finish_agent_call(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
                    budget: budget()
                },
                finish(2, payload.clone())
            )
            .await
            .is_err()
    );
    let mut too_big = payload.clone();
    too_big.steps = vec![too_big.steps[0].clone(); 201];
    assert!(
        service
            .finish_agent_call(maintenance(), finish(2, too_big))
            .await
            .is_err()
    );
    // An orphaned crashed call (> 24h old) is eligible for GC, while an active
    // recent call (< 24h old) and its child retrieval must be preserved.
    service
        .begin_agent_call(ctx.clone(), start(99))
        .await
        .unwrap();
    let retrieval = AgentRetrieval {
        id: RequestId::from_bytes([4; 16]),
        call: Some(RequestId::from_bytes([2; 16])),
        kind: RetrievalKind::Hybrid,
        hits: vec![],
        result_count: 2,
        top_score: Some(0.5),
    };
    service
        .record_agent_retrieval(ctx.clone(), retrieval.clone())
        .await
        .unwrap();
    service
        .record_agent_retrieval(ctx.clone(), retrieval.clone())
        .await
        .unwrap();
    let mut reused = retrieval.clone();
    reused.result_count = 3;
    assert!(
        service
            .record_agent_retrieval(ctx.clone(), reused)
            .await
            .is_err()
    );
    let first = service
        .list_agent_calls(ctx.clone(), ControlPageRequest::new(1, None).unwrap())
        .await
        .unwrap();
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].start.call, RequestId::from_bytes([1; 16]));
    let second = service
        .list_agent_calls(
            ctx.clone(),
            ControlPageRequest::new(1, first.continuation).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.items[0].start.call, RequestId::from_bytes([2; 16]));
    assert!(second.items[0].detail.is_none());
    fixture.observer.execute("INSERT INTO control_commands(owner,actor,command_key,request_hash,target,expected,state,expires_at) SELECT owner,actor,'cmd_ffffffffffffffffffffffffffffffff',request_hash,'pending-fixture',0,'pending',0 FROM control_commands LIMIT 1").await;
    fixture.clock.0.fetch_add(29 * 86_400_000, Ordering::SeqCst);
    // Touch session within its 30d window so we can open an active in-flight call right before retention GC.
    let ctx_mid = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    fixture.clock.0.fetch_add(29 * 86_400_000, Ordering::SeqCst);
    let _ = service
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    fixture.clock.0.fetch_add(29 * 86_400_000, Ordering::SeqCst);
    let ctx_recent = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    fixture.clock.0.fetch_add(4 * 86_400_000, Ordering::SeqCst); // Total +91d; session still valid for 26d.
    let _ = ctx_mid;
    service
        .begin_agent_call(ctx_recent.clone(), start(3))
        .await
        .unwrap();
    let mut pending = retrieval;
    pending.id = RequestId::from_bytes([5; 16]);
    pending.call = Some(RequestId::from_bytes([3; 16]));
    service
        .record_agent_retrieval(ctx_recent.clone(), pending)
        .await
        .unwrap();
    let mut removed = (0, 0, 0, 0);
    let mut ended = false;
    for _ in 0..20 {
        let result = service.cleanup_telemetry(maintenance(), 1).await.unwrap();
        assert!(result.details + result.retrievals + result.calls + result.commands <= 1);
        removed.0 += result.details;
        removed.1 += result.retrievals;
        removed.2 += result.calls;
        removed.3 += result.commands;
        if !result.has_more {
            ended = true;
            break;
        }
    }
    assert!(ended);
    assert_eq!((removed.0, removed.1, removed.2), (1, 1, 3));
    assert!(removed.3 > 0);
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_calls WHERE finished_at IS NULL")
            .await,
        1
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_retrievals")
            .await,
        1
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM control_commands WHERE state='pending'")
            .await,
        1
    );
    // Simulate a backward NTP clock step before finishing call 3: duration clamps to 0.
    fixture.clock.0.fetch_sub(50, Ordering::SeqCst);
    service
        .finish_agent_call(maintenance(), finish(3, AgentCallDetail::default()))
        .await
        .unwrap();
    fixture
        .clock
        .0
        .fetch_add(31 * 86_400_000 + 50, Ordering::SeqCst);
    assert!(service.whoami(ctx).await.is_err()); // Old session expired.
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_calls WHERE finished_at IS NULL")
            .await,
        0
    );
    assert!(service.cleanup_telemetry(maintenance(), 201).await.is_err());
    drop(service);
    fixture.close().await;
}
#[tokio::test]
async fn sqlite_content_free_telemetry() {
    exercise(false).await;
}
#[tokio::test]
async fn postgres_content_free_telemetry() {
    exercise(true).await;
}

fn restore_ctx() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Restore),
        budget: budget(),
    }
}

fn assert_invalid_state(error: PortError) {
    assert!(
        matches!(
            error,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == ValidationReason::InvalidState
        ),
        "expected InvalidState, got {error:?}"
    );
}

async fn schedule_receipt_retention(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "schedule_receipt_retention").await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let db = &mut fixture.observer;

    // Owner A has a pending Space operation from day 0. Owner B deleted a
    // schedule on day 1. Both receipts expired long ago, and the childless
    // tombstone is older than the 90-day compact retention period.
    db.execute(
        "INSERT INTO users(user_id,username,display_name,created_at)
         VALUES ('a','owner-a','A',0),('b','owner-b','B',0)",
    )
    .await;
    const INSERT_OPERATION: &str =
        "INSERT INTO control_operations(operation_id,command_key,kind,target_space,state,payload_hash,payload,next_action,updated_at)
         VALUES ('op','space','create-space','space-a','pending',$1,'{}','create',0)";
    match db {
        Observer::Sqlite(c) => {
            sqlx::query(INSERT_OPERATION)
                .bind(&[1u8; 32][..])
                .execute(c)
                .await
                .unwrap();
        }
        Observer::Postgres(c) => {
            sqlx::query(INSERT_OPERATION)
                .bind(&[1u8; 32][..])
                .execute(c)
                .await
                .unwrap();
        }
    }
    db.execute(
        "INSERT INTO control_commands(owner,actor,command_key,request_hash,target,expected,result_revision,state,safe_result,operation_id,expires_at)
         SELECT 'a','a','space',payload_hash,'create-space',0,1,'committed','{}',operation_id,2592000000 FROM control_operations
         UNION ALL
         SELECT 'b','b','schedule',payload_hash,'create-schedule',0,1,'committed','{}',NULL,2678400000 FROM control_operations",
    )
    .await;
    db.execute(
        "INSERT INTO agent_schedules(schedule_id,owner_id,space_id,title,init_prompt,cron_expr,timezone,approved_role,write_class_mask,budgets,misfire_policy,deleted_at,config_revision,revision,created_at,updated_at)
         VALUES ('schedule','b','space-b','','','0 * * * * *','UTC','{}',1,'{}','coalesce_latest',86400000,1,1,86400000,86400000)",
    )
    .await;
    if !pg {
        db.execute(
            "INSERT INTO revocation_events(event_id,selector,reason,authority_version,committed_at)
             VALUES ('delayed','{}','space-closed',1,2678400000)",
        )
        .await;
    }

    // Exercise each target in isolation. PostgreSQL skips the locked receipt
    // when deleting commands but must still see it when pruning tombstones.
    for set_target in [
        "UPDATE control_commands SET target='create-schedule' WHERE owner='b'",
        "UPDATE control_commands SET target='update-schedule' WHERE owner='b'",
        "UPDATE control_commands SET target='delete-schedule' WHERE owner='b'",
    ] {
        db.execute(set_target).await;
        if pg {
            db.execute("BEGIN").await;
            db.execute("SELECT command_key FROM control_commands WHERE owner='b' FOR UPDATE")
                .await;
        }
        let result = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
        if pg {
            db.execute("ROLLBACK").await;
        }
        assert_eq!(result.commands, 0, "pg={pg}: {set_target}");
        assert_eq!(
            db.count("SELECT COUNT(*) FROM agent_schedules").await,
            1,
            "pg={pg}: retained schedule receipt must preserve replay: {set_target}"
        );
    }

    // Release B's receipt. A's pending operation still needs its own receipt.
    if !pg {
        db.execute("UPDATE revocation_events SET delivered_at=2678400001")
            .await;
    }
    let result = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(result.commands, 1);
    assert_eq!(
        db.count("SELECT COUNT(*) FROM control_commands WHERE owner='a'")
            .await,
        1
    );
    assert_eq!(
        db.count("SELECT COUNT(*) FROM agent_schedules").await,
        0,
        "pg={pg}: unrelated pending Space operation must not hold schedule tombstones"
    );
    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_only_schedule_receipts_hold_schedule_tombstones() {
    schedule_receipt_retention(false).await;
}

#[tokio::test]
async fn postgres_only_schedule_receipts_hold_schedule_tombstones() {
    schedule_receipt_retention(true).await;
}

async fn cleanup_operational_tables(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "telemetry_retention").await;
    let _keys = keyring(&mut fixture).await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let boot = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: Some("owner@example.test".into()),
                display_name: "Owner".into(),
                password: Some(SecretString::new("retention fixture password".into())),
            },
        )
        .await
        .unwrap();
    let owner = boot.account.id.clone();
    let personal_id = boot.account.personal_space.clone().unwrap();
    let token = boot.session.unwrap().token;
    let ctx = AccountContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
            .await
            .unwrap(),
        budget(),
    );

    let now = fixture.clock.0.load(Ordering::SeqCst);
    let old = now - 100 * 86_400_000;
    let key_id = fixture
        .observer
        .text("SELECT key_id FROM secret_keyring LIMIT 1")
        .await;

    // Backdate an in-flight call beyond 24h so cleanup treats it as orphaned.
    control
        .begin_agent_call(
            ctx.clone(),
            BeginAgentCall {
                call: RequestId::from_bytes([61; 16]),
                request: RequestId::from_bytes([61; 16]),
                episode: None,
                operation: AgentOperation::Search,
                transport: AgentTransport::Mcp,
                effect: AgentEffect::Read,
                input_bytes: 10,
            },
        )
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE agent_calls SET started_at = 1000")
        .await;

    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture
        .store
        .import_target_batch(
            restore_ctx(),
            &[
                TargetRecord::ControlCommands {
                    owner: owner.to_string(),
                    actor: owner.to_string(),
                    command_key: CommandKey::from_bytes([62; 16]).to_string(),
                    request_hash: vec![7; 32],
                    target: "telemetry-settings".into(),
                    expected: 0,
                    result_revision: Some(1),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": {
                                "detailed_enabled": false,
                                "compact_retention_days": 90,
                                "detailed_retention_days": 30,
                                "revision": 1,
                            },
                            "events": [],
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: now - 60_000,
                },
                TargetRecord::RevocationEvents {
                    event_id: RequestId::from_bytes([63; 16]).to_string(),
                    selector: format!(
                        r#"{{"version":1,"selector":{}}}"#,
                        serde_json::to_string(&RevocationSelector::ProviderCall(
                            RequestId::from_bytes([63; 16]),
                        ))
                        .unwrap()
                    ),
                    reason: "permission_changed".into(),
                    authority_version: 1,
                    committed_at: now,
                    delivered_at: None,
                    attempts: 0,
                },
                TargetRecord::RevocationEvents {
                    event_id: RequestId::from_bytes([64; 16]).to_string(),
                    selector: format!(
                        r#"{{"version":1,"selector":{}}}"#,
                        serde_json::to_string(&RevocationSelector::ProviderCall(
                            RequestId::from_bytes([64; 16]),
                        ))
                        .unwrap()
                    ),
                    reason: "permission_changed".into(),
                    authority_version: 1,
                    committed_at: old,
                    delivered_at: Some(old),
                    attempts: 1,
                },
                TargetRecord::Sessions {
                    session_id: AuthSessionId::from_bytes([66; 16]).to_string(),
                    token_hash: vec![66; 32],
                    user_id: owner.to_string(),
                    created_at: old,
                    expires_at: old + 1000,
                    last_used_at: old,
                    revoked_at: None,
                    auth_version: 0,
                },
                TargetRecord::OneTimeTokens {
                    token_hash: vec![67; 32],
                    user_id: owner.to_string(),
                    purpose: "reset".into(),
                    expires_at: old + 1000,
                    used_at: None,
                    created_at: old,
                },
                TargetRecord::OauthClients {
                    client_id: "client_gc_fixture".into(),
                    kind: "dcr".into(),
                    redirect_uris: "[\"http://127.0.0.1/cb\"]".into(),
                    client_name: "GC Client".into(),
                    metadata_uri: None,
                    metadata_digest: None,
                    cache_expires_at: None,
                    activated_at: Some(old),
                    created_at: old,
                    last_seen_at: Some(old),
                },
                TargetRecord::OauthGrants {
                    ability_write: 0,
                    grant_id: OAuthGrantId::from_bytes([68; 16]).to_string(),
                    user_id: owner.to_string(),
                    client_id: "client_gc_fixture".into(),
                    resource_uri: "https://resource.example/".into(),
                    scope: "read".into(),
                    selected_spaces: None,
                    revoked_at: None,
                    revision: 0,
                    created_at: old,
                },
                TargetRecord::OauthAuthCodes {
                    code_hash: vec![68; 32],
                    grant_id: OAuthGrantId::from_bytes([68; 16]).to_string(),
                    client_id: "client_gc_fixture".into(),
                    redirect_uri: "http://127.0.0.1/cb".into(),
                    resource_uri: "https://resource.example/".into(),
                    code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
                    method: "S256".into(),
                    offline_access: 0,
                    expires_at: old + 1000,
                    used_at: None,
                    created_at: old,
                },
                TargetRecord::OauthRefreshFamilies {
                    family_id: OAuthFamilyId::from_bytes([69; 16]).to_string(),
                    grant_id: OAuthGrantId::from_bytes([68; 16]).to_string(),
                    revoked_at: Some(old),
                    reason_code: Some("logout".into()),
                    created_at: old,
                },
                TargetRecord::OauthRefreshTokens {
                    token_id: "696969696969".into(),
                    token_hash: vec![69; 32],
                    family_id: OAuthFamilyId::from_bytes([69; 16]).to_string(),
                    client_id: "client_gc_fixture".into(),
                    issued_at: old,
                    expires_at: old + 1000,
                    used_at: None,
                    revoked_at: Some(old),
                    rotated_to: None,
                },
                TargetRecord::OauthAccessTokens {
                    ability_write: 0,
                    token_id: "707070707070".into(),
                    token_hash: vec![70; 32],
                    grant_id: OAuthGrantId::from_bytes([68; 16]).to_string(),
                    family_id: Some(OAuthFamilyId::from_bytes([69; 16]).to_string()),
                    refresh_id: Some("696969696969".into()),
                    resource_uri: "https://resource.example/".into(),
                    scope: "read".into(),
                    selected_spaces: None,
                    issued_at: old,
                    expires_at: old + 1000,
                    revoked_at: None,
                    last_used_at: None,
                },
                TargetRecord::OidcTransactions {
                    transaction_id: RequestId::from_bytes([71; 16]).to_string(),
                    state_hash: vec![71; 32],
                    nonce_hash: vec![71; 32],
                    flow_context_hash: vec![71; 32],
                    key_id,
                    issuer: "https://idp.example/".into(),
                    client_id: "notarium-web".into(),
                    redirect_uri: "https://app.example/callback".into(),
                    purpose: "login".into(),
                    bound_user: None,
                    browser_binding_hash: vec![71; 32],
                    expires_at: old + 1000,
                    consumed_at: None,
                    created_at: old,
                },
                TargetRecord::McpDedup {
                    owner: owner.to_string(),
                    actor: owner.to_string(),
                    request_key: CommandKey::from_bytes([72; 16]).to_string(),
                    request_hash: vec![72; 32],
                    operation: "search".into(),
                    safe_result: r#"{"kind":"invocation","plan":true}"#.into(),
                    effect: "read".into(),
                    expires_at: old + 1000,
                    state: "committed".into(),
                    owner_call: None,
                },
                TargetRecord::ProviderBudgetBuckets {
                    budget_kind: "space".into(),
                    budget_owner: personal_id.to_string(),
                    window_start_ms: old - (old % 60_000),
                    window_end_ms: old - (old % 60_000) + 60_000,
                    rpm_used: 1,
                    tpm_reserved: 10,
                    tpm_exact: 10,
                },
            ],
        )
        .await
        .unwrap();
    let terminal_rows = |settled_at, finished_at| {
        let call_res = ProviderResourceId::from_bytes([73; 16]).to_string();
        let win_start = old - (old % 60_000);
        let win_end = win_start + 60_000;
        [
            TargetRecord::ProviderCallLog {
                call_id: RequestId::from_bytes([73; 16]).to_string(),
                owner_id: owner.to_string(),
                principal: owner.to_string(),
                run_id: None,
                scope_id: "account".into(),
                intent_key: CommandKey::from_bytes([73; 16]).to_string(),
                request_hash: vec![73; 32],
                resource_id: call_res.clone(),
                credential_id: None,
                policy_epochs: "[2,1,1,null,[],null]".into(),
                participating_spaces: "[]".into(),
                model_id: None,
                reserved_tokens: 0,
                bucket_keys: serde_json::json!([
                    { "kind": "resource", "owner": call_res, "start": win_start, "end": win_end }
                ])
                .to_string(),
                delivery_state: "settled".into(),
                outcome: Some("completed".into()),
                usage_source: "unknown".into(),
                input_tokens: None,
                output_tokens: None,
                diagnostic: None,
                dispatch_owner: None,
                created_at: old,
                settled_at,
            },
            TargetRecord::AgentSchedules {
                schedule_id: ScheduleId::from_bytes([74; 16]).to_string(),
                owner_id: owner.to_string(),
                space_id: personal_id.to_string(),
                project_folder_id: None,
                title: String::new(),
                init_prompt: String::new(),
                cron_expr: "0 * * * * *".into(),
                timezone: "UTC".into(),
                approved_role: serde_json::to_string(&AbilityRef {
                    identity: AbilityIdentity::System {
                        name: "deleted-role".into(),
                    },
                    scope: AbilityScope::System,
                    revision: RevisionId::from_bytes([1; 16]),
                })
                .unwrap(),
                paused_reason: None,
                write_class_mask: 1,
                budgets: serde_json::to_string(&RunLimits::default()).unwrap(),
                misfire_policy: "coalesce_latest".into(),
                approved_skills: "[]".into(),
                next_slot_utc_ms: Some(old - (old % 60_000)),
                deleted_at: Some(old),
                revision: 1,
                config_revision: 1,
                created_at: old,
                updated_at: old,
            },
            TargetRecord::AgentScheduleRuns {
                run_id: AgentRunId::from_bytes([75; 16]).to_string(),
                schedule_id: ScheduleId::from_bytes([74; 16]).to_string(),
                slot_utc_ms: old - (old % 60_000),
                lease_epoch: 1,
                claim_request_hash: vec![75; 32],
                claimed_schedule_revision: 0,
                approved_skills: "[]".into(),
                keeper_log_id: notarium_control::service::schedule_log_id(
                    &ScheduleId::from_bytes([74; 16]),
                    owner.as_str(),
                    &personal_id,
                    None,
                )
                .to_string(),
                keeper_project_folder_id: None,
                reserved_next_slot: Some(old - (old % 60_000) + 60_000),
                status: "succeeded".into(),
                started_at: old,
                finished_at,
                safe_result: None,
                owner_auth_version: 0,
                config_revision: 0,
                admission_epoch: 0,
                history_scope: serde_json::to_string(&HistoryScope {
                    space_id: personal_id.clone(),
                    incarnation: HistoryIncarnation::from_bytes([1; 16]),
                })
                .unwrap(),
                expires_at: old + 60_000,
            },
        ]
    };
    for rows in [
        terminal_rows(None, Some(old + 1000)),
        terminal_rows(Some(old), None),
    ] {
        let mut import = fixture
            .store
            .begin_target_import(restore_ctx())
            .await
            .unwrap();
        assert_invalid_state(import.append(&rows).await.unwrap_err());
    }
    fixture
        .store
        .import_target_batch(restore_ctx(), &terminal_rows(Some(old), Some(old + 1000)))
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;

    // Bootstrap left two genuine committed operations without command receipts.
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM control_operations")
            .await,
        2
    );
    fixture
        .observer
        .execute("UPDATE control_operations SET updated_at=1000")
        .await;
    let cleanup = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(cleanup.calls, 1, "orphaned >24h agent_call must be pruned");
    assert!(
        cleanup.commands >= 1,
        "expired committed command must be pruned despite unrelated fresh revocation_event"
    );

    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        1
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM sessions")
            .await,
        1
    );

    for sql in [
        "SELECT COUNT(*) FROM agent_calls",
        "SELECT COUNT(*) FROM one_time_tokens",
        "SELECT COUNT(*) FROM oauth_auth_codes",
        "SELECT COUNT(*) FROM oauth_access_tokens",
        "SELECT COUNT(*) FROM oauth_refresh_tokens",
        "SELECT COUNT(*) FROM oauth_refresh_families",
        "SELECT COUNT(*) FROM oidc_transactions",
        "SELECT COUNT(*) FROM mcp_dedup",
        "SELECT COUNT(*) FROM provider_budget_buckets",
        "SELECT COUNT(*) FROM provider_call_log",
        "SELECT COUNT(*) FROM agent_schedule_runs",
        "SELECT COUNT(*) FROM agent_schedules",
        "SELECT COUNT(*) FROM revocation_events WHERE delivered_at IS NOT NULL",
        "SELECT COUNT(*) FROM control_operations",
    ] {
        assert_eq!(
            fixture.observer.count(sql).await,
            0,
            "unpruned row in: {sql}"
        );
    }

    // Orphaned pending calls (>24h) must not be starved when `>= limit` expired
    // terminal calls exist in the same cleanup batch.
    for seed in 81u8..=84u8 {
        let id = RequestId::from_bytes([seed; 16]);
        control
            .begin_agent_call(
                ctx.clone(),
                BeginAgentCall {
                    call: id.clone(),
                    request: id.clone(),
                    episode: None,
                    operation: AgentOperation::Search,
                    transport: AgentTransport::Mcp,
                    effect: AgentEffect::Read,
                    input_bytes: 10,
                },
            )
            .await
            .unwrap();
        control
            .finish_agent_call(
                maintenance(),
                FinishAgentCall {
                    call: id,
                    outcome: AgentOutcome::Succeeded,
                    failure: None,
                    output_bytes: 10,
                    detail: None,
                },
            )
            .await
            .unwrap();
    }
    for seed in 85u8..=86u8 {
        let id = RequestId::from_bytes([seed; 16]);
        control
            .begin_agent_call(
                ctx.clone(),
                BeginAgentCall {
                    call: id.clone(),
                    request: id,
                    episode: None,
                    operation: AgentOperation::Search,
                    transport: AgentTransport::Mcp,
                    effect: AgentEffect::Read,
                    input_bytes: 10,
                },
            )
            .await
            .unwrap();
    }
    fixture
        .observer
        .execute(
            "UPDATE agent_calls SET started_at = 1000, finished_at = CASE WHEN finished_at IS NOT NULL THEN 1000 ELSE NULL END",
        )
        .await;
    let fair_batch = control.cleanup_telemetry(maintenance(), 4).await.unwrap();
    assert_eq!(fair_batch.calls, 4);
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_calls WHERE finished_at IS NULL")
            .await,
        0,
        "orphaned pending calls must be pruned instead of starved by terminal calls"
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_calls WHERE finished_at IS NOT NULL")
            .await,
        2,
        "remaining half of batch budget must prune terminal calls in the same cycle"
    );

    // At `limit = 1`, steady orphaned pending calls must NOT starve finished calls
    // across consecutive cleanup passes (round-robin fairness between buckets).
    for seed in 87u8..=88u8 {
        let id = RequestId::from_bytes([seed; 16]);
        control
            .begin_agent_call(
                ctx.clone(),
                BeginAgentCall {
                    call: id.clone(),
                    request: id,
                    episode: None,
                    operation: AgentOperation::Search,
                    transport: AgentTransport::Mcp,
                    effect: AgentEffect::Read,
                    input_bytes: 10,
                },
            )
            .await
            .unwrap();
    }
    fixture
        .observer
        .execute(
            "UPDATE agent_calls SET started_at = 1000, finished_at = CASE WHEN finished_at IS NOT NULL THEN 1000 ELSE NULL END",
        )
        .await;
    // Two `limit = 1` passes with 2 pending + 2 finished must delete 1 from each bucket.
    for _ in 0..2 {
        let step = control.cleanup_telemetry(maintenance(), 1).await.unwrap();
        assert_eq!(step.calls, 1);
    }
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_calls WHERE finished_at IS NULL")
            .await,
        1,
        "limit=1 round-robin must delete 1 pending call over two passes"
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_calls WHERE finished_at IS NOT NULL")
            .await,
        1,
        "limit=1 round-robin must also delete 1 finished call instead of starving it"
    );

    // Child-before-parent unlock parity: even when the rotated cursor starts at
    // bucket `3` (`finished_calls`, iterating `[3, 4, 0, 1, 2]` so parent
    // `finished_calls` runs BEFORE child `details`), deleting expired
    // `agent_call_details` in the same call must unlock and prune their parent
    // expired `agent_calls` instead of returning `has_more = false` with
    // eligible parent rows left behind.
    let _ = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    let cur_settings = control.telemetry_settings(ctx.clone()).await.unwrap();
    control
        .update_telemetry_settings(
            ctx.clone(),
            AccountMutation {
                identity: identity(&control, &ctx, 90).await,
                input: TelemetrySettings {
                    detailed_enabled: true,
                    ..cur_settings
                },
            },
        )
        .await
        .unwrap();
    // Prune a single expired pending call (bucket 2) so `last_active = Some(2)`
    // advances `telemetry_cleanup_cursor` to `(2 + 1) % 5 = 3` (parent-before-child).
    let advance_id = RequestId::from_bytes([88; 16]);
    control
        .begin_agent_call(
            ctx.clone(),
            BeginAgentCall {
                call: advance_id.clone(),
                request: advance_id,
                episode: None,
                operation: AgentOperation::Search,
                transport: AgentTransport::Mcp,
                effect: AgentEffect::Read,
                input_bytes: 10,
            },
        )
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE agent_calls SET started_at = 1000 WHERE finished_at IS NULL")
        .await;
    let advanced = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(advanced.calls, 1);
    let unlocked_id = RequestId::from_bytes([89; 16]);
    control
        .begin_agent_call(
            ctx.clone(),
            BeginAgentCall {
                call: unlocked_id.clone(),
                request: unlocked_id.clone(),
                episode: None,
                operation: AgentOperation::Search,
                transport: AgentTransport::Mcp,
                effect: AgentEffect::Read,
                input_bytes: 10,
            },
        )
        .await
        .unwrap();
    control
        .finish_agent_call(
            maintenance(),
            FinishAgentCall {
                call: unlocked_id,
                outcome: AgentOutcome::Succeeded,
                failure: None,
                output_bytes: 10,
                detail: Some(AgentCallDetail {
                    counters: Default::default(),
                    resources: vec![],
                    steps: vec![],
                }),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_call_details")
            .await,
        1,
        "setup must persist an agent_call_details row locking its parent agent_call"
    );
    fixture
        .observer
        .execute("UPDATE agent_calls SET started_at = 1000, finished_at = 1000")
        .await;
    fixture
        .observer
        .execute("UPDATE agent_call_details SET created_at = 1000")
        .await;
    let drained = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert!(!drained.has_more);
    assert_eq!(drained.details, 1, "expired detail row must be pruned");
    assert_eq!(
        drained.calls, 1,
        "newly unlocked parent agent_call must be pruned in the same rotated pass"
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_call_details")
            .await,
        0
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM agent_calls")
            .await,
        0,
        "newly unlocked parent agent_call must be pruned in the same cleanup pass"
    );

    // Verify `control_commands.operation_id` retention guards on BOTH SQLite and
    // PostgreSQL (including real `create_account`):
    // 1. `create_account` persists `control_commands.operation_id` linked to its
    //    staged personal-space `control_operations` row.
    // 2. A committed `control_operations` row older than 30d is held while its
    //    referencing `control_commands` receipt still exists.
    // 3. An expired `control_commands` receipt is held past 30d while its linked
    //    `control_operations` row is pending/canonical, and both prune cleanly once
    //    committed and past 30d.
    let admin_rev = control
        .account(ctx.clone(), owner.clone())
        .await
        .unwrap()
        .revision;
    let created_user = control
        .create_account(
            ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 91, admin_rev),
                input: NewAccount {
                    username: "bob".into(),
                    email: Some("bob@example.test".into()),
                    display_name: "Bob".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let bob_space = created_user.personal_space.expect("personal space");
    let bob_op_id: String = match &mut fixture.observer {
        Observer::Sqlite(c) => {
            sqlx::query_scalar("SELECT operation_id FROM control_operations WHERE target_space = ?")
                .bind(bob_space.as_str())
                .fetch_one(c)
                .await
                .unwrap()
        }
        Observer::Postgres(c) => sqlx::query_scalar(
            "SELECT operation_id FROM v1_control.control_operations WHERE target_space = $1",
        )
        .bind(bob_space.as_str())
        .fetch_one(c)
        .await
        .unwrap(),
    };
    async fn count_with_op(
        obs: &mut Observer,
        sqlite_sql: &'static str,
        pg_sql: &'static str,
        op: &str,
    ) -> i64 {
        match obs {
            Observer::Sqlite(c) => sqlx::query_scalar(sqlite_sql)
                .bind(op)
                .fetch_one(c)
                .await
                .unwrap(),
            Observer::Postgres(c) => sqlx::query_scalar(pg_sql)
                .bind(op)
                .fetch_one(c)
                .await
                .unwrap(),
        }
    }
    async fn exec_with_op(
        obs: &mut Observer,
        sqlite_sql: &'static str,
        pg_sql: &'static str,
        op: &str,
    ) {
        match obs {
            Observer::Sqlite(c) => {
                sqlx::query(sqlite_sql).bind(op).execute(c).await.unwrap();
            }
            Observer::Postgres(c) => {
                sqlx::query(pg_sql).bind(op).execute(c).await.unwrap();
            }
        }
    }
    assert_eq!(
        count_with_op(
            &mut fixture.observer,
            "SELECT COUNT(*) FROM control_commands WHERE target = 'create-account' AND operation_id = ?",
            "SELECT COUNT(*) FROM v1_control.control_commands WHERE target = 'create-account' AND operation_id = $1",
            &bob_op_id,
        )
        .await,
        1,
        "pg={pg}: create_account must link control_commands.operation_id to its personal-space operation"
    );
    // Backdate ONLY the committed `control_operations` row (>30d old) while the
    // `create-account` command receipt is still unexpired: operation must survive.
    exec_with_op(
        &mut fixture.observer,
        "UPDATE control_operations SET updated_at = 1000 WHERE operation_id = ?",
        "UPDATE v1_control.control_operations SET updated_at = 1000 WHERE operation_id = $1",
        &bob_op_id,
    )
    .await;
    let _ = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(
        count_with_op(
            &mut fixture.observer,
            "SELECT COUNT(*) FROM control_operations WHERE operation_id = ?",
            "SELECT COUNT(*) FROM v1_control.control_operations WHERE operation_id = $1",
            &bob_op_id,
        )
        .await,
        1,
        "pg={pg}: committed control_operations older than 30d must survive while its control_commands receipt exists"
    );
    // Mark operation pending and expire the command receipt (>30d): receipt must survive.
    exec_with_op(
        &mut fixture.observer,
        "UPDATE control_operations SET state = 'pending' WHERE operation_id = ?",
        "UPDATE v1_control.control_operations SET state = 'pending' WHERE operation_id = $1",
        &bob_op_id,
    )
    .await;
    exec_with_op(
        &mut fixture.observer,
        "UPDATE control_commands SET expires_at = 1000 WHERE operation_id = ?",
        "UPDATE v1_control.control_commands SET expires_at = 1000 WHERE operation_id = $1",
        &bob_op_id,
    )
    .await;
    let _ = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(
        count_with_op(
            &mut fixture.observer,
            "SELECT COUNT(*) FROM control_commands WHERE operation_id = ?",
            "SELECT COUNT(*) FROM v1_control.control_commands WHERE operation_id = $1",
            &bob_op_id,
        )
        .await,
        1,
        "pg={pg}: expired create-account command receipt must survive while its operation is pending"
    );
    // Commit operation (still >30d old) and run cleanup: both receipt and operation prune.
    exec_with_op(
        &mut fixture.observer,
        "UPDATE control_operations SET state = 'committed', updated_at = 1000 WHERE operation_id = ?",
        "UPDATE v1_control.control_operations SET state = 'committed', updated_at = 1000 WHERE operation_id = $1",
        &bob_op_id,
    )
    .await;
    let _ = control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    assert_eq!(
        count_with_op(
            &mut fixture.observer,
            "SELECT COUNT(*) FROM control_commands WHERE operation_id = ?",
            "SELECT COUNT(*) FROM v1_control.control_commands WHERE operation_id = $1",
            &bob_op_id,
        )
        .await,
        0,
        "pg={pg}: expired create-account command receipt must prune once its operation commits"
    );
    assert_eq!(
        count_with_op(
            &mut fixture.observer,
            "SELECT COUNT(*) FROM control_operations WHERE operation_id = ?",
            "SELECT COUNT(*) FROM v1_control.control_operations WHERE operation_id = $1",
            &bob_op_id,
        )
        .await,
        0,
        "pg={pg}: committed control_operations older than 30d must prune once its receipt is gone"
    );

    check_operation_imports(&mut fixture, &control, ctx, token.expose(), pg).await;
    drop(control);
    fixture.close().await;
}

async fn reject_broken_operations(
    fixture: &Fixture,
    receipt: &TargetRecord,
    operation: &TargetRecord,
    target: &str,
) {
    for case in [
        "kind",
        "hash",
        "version",
        "payload",
        "missing",
        "malformed",
        "space",
        "history",
        "space kind",
    ] {
        let mut bad = operation.clone();
        let TargetRecord::ControlOperations {
            kind,
            payload,
            payload_hash,
            canonical_receipt,
            ..
        } = &mut bad
        else {
            unreachable!()
        };
        let mut result: serde_json::Value =
            serde_json::from_str(canonical_receipt.as_deref().unwrap()).unwrap();
        match case {
            "kind" => {
                *kind = if kind == "lifecycle" {
                    "create-space"
                } else {
                    "lifecycle"
                }
                .into()
            }
            "hash" => payload_hash[0] ^= 1,
            "version" | "payload" => {
                let mut value: serde_json::Value = serde_json::from_str(payload).unwrap();
                if case == "version" {
                    value["version"] = serde_json::json!(2);
                } else {
                    value.as_object_mut().unwrap().remove("owner");
                }
                *payload = value.to_string();
                *payload_hash = blake3::hash(payload.as_bytes()).as_bytes().to_vec();
            }
            "missing" => *canonical_receipt = None,
            "malformed" => *canonical_receipt = Some("{}".into()),
            "space kind" => {
                result[0]["kind"] = serde_json::json!(SpaceKind::Instance);
                *canonical_receipt = Some(result.to_string());
            }
            "space" | "history" => {
                let other = serde_json::json!(SpaceId::from_bytes([99; 16]));
                if case == "space" {
                    result[0]["id"] = other;
                } else if kind == "lifecycle" {
                    result[1]["incarnation"] =
                        serde_json::json!(HistoryIncarnation::from_bytes([99; 16]));
                } else {
                    result[1]["space_id"] = other;
                }
                *canonical_receipt = Some(result.to_string());
            }
            _ => unreachable!(),
        }
        let mut import = fixture
            .store
            .begin_target_import(restore_ctx())
            .await
            .unwrap();
        import.append(std::slice::from_ref(receipt)).await.unwrap();
        assert_invalid_state(import.append(&[bad]).await.unwrap_err());
    }

    let mut stale = receipt.clone();
    let TargetRecord::ControlCommands {
        expected,
        result_revision,
        ..
    } = &mut stale
    else {
        unreachable!()
    };
    *result_revision = Some(*expected);
    let mut import = fixture
        .store
        .begin_target_import(restore_ctx())
        .await
        .unwrap();
    assert_invalid_state(import.append(&[stale]).await.unwrap_err());

    // Both rows are valid on their own. Verify the cross-page binding as well.
    let mut mismatch = receipt.clone();
    let TargetRecord::ControlCommands {
        command_key,
        expected,
        result_revision,
        safe_result: Some(raw),
        ..
    } = &mut mismatch
    else {
        unreachable!()
    };
    match target {
        "create-space" => {
            let mut saved: serde_json::Value = serde_json::from_str(raw).unwrap();
            saved["value"]["space"] = serde_json::json!(SpaceId::from_bytes([99; 16]));
            *raw = saved.to_string();
        }
        "change-space-lifecycle" => {
            // Changing command_key without updating the bound revocation event ID
            // is caught immediately at row validation during append.
            let mut bad_key = receipt.clone();
            if let TargetRecord::ControlCommands { command_key, .. } = &mut bad_key {
                *command_key = CommandKey::from_bytes([99; 16]).to_string();
            }
            let mut bad_import = fixture
                .store
                .begin_target_import(restore_ctx())
                .await
                .unwrap();
            assert_invalid_state(bad_import.append(&[bad_key]).await.unwrap_err());
            // Shifting both expected and result_revision keeps the row
            // self-consistent so cross-page finish() binding catches the
            // mismatch against control_operations.
            let _ = command_key;
            *expected += 1;
            *result_revision = result_revision.map(|r| r + 1);
        }
        "create-account" => return,
        _ => unreachable!(),
    }
    let mut import = fixture
        .store
        .begin_target_import(restore_ctx())
        .await
        .unwrap();
    import
        .append(std::slice::from_ref(operation))
        .await
        .unwrap();
    import.append(&[mismatch]).await.unwrap();
    assert_invalid_state(import.finish().await.unwrap_err());
}

async fn operation_cut(fixture: &Fixture, pg: bool) -> (TargetPage, TargetPage) {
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
    let commands = export
        .page(TargetTable::ControlCommands, None, 200)
        .await
        .unwrap();
    let operations = export
        .page(TargetTable::ControlOperations, None, 200)
        .await
        .unwrap();
    export.close().await.unwrap();
    (commands, operations)
}

async fn check_operation_imports(
    fixture: &mut Fixture,
    control: &ControlService,
    ctx: AccountContext,
    token: &str,
    pg: bool,
) {
    let owner = ctx.auth().principal();
    let account = AccountMutation {
        identity: identity(control, &ctx, 92).await,
        input: NewAccount {
            username: "restored".into(),
            email: None,
            display_name: "Restored".into(),
        },
    };
    let created = control
        .create_account(ctx.clone(), account.clone())
        .await
        .unwrap();
    let space = AccountMutation {
        identity: command(owner, owner, 93, created.revision),
        input: CreateSpace {
            id: SpaceId::from_bytes([93; 16]),
            kind: SpaceKind::Shared,
            name: "Shared".into(),
        },
    };
    let shared = control
        .create_space(ctx.clone(), space.clone())
        .await
        .unwrap();
    let auth = control
        .resolve(evidence(AuthEvidenceKind::Session, token))
        .await
        .unwrap();
    let management = SpaceContext::new(auth, shared.value.history.clone(), budget()).unwrap();
    let archive = SpaceLifecycleChange {
        command: CommandKey::from_bytes([94; 16]),
        lifecycle: SpaceLifecycle::Archived,
        expected: ControlRevision::ZERO,
    };
    control
        .change_space_lifecycle(management.clone(), archive.clone())
        .await
        .unwrap();

    let (commands, operations) = operation_cut(fixture, pg).await;

    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture.observer.execute("DELETE FROM control_operations WHERE operation_id IN (SELECT operation_id FROM control_commands WHERE operation_id IS NOT NULL)").await;
    fixture
        .observer
        .execute("DELETE FROM control_commands WHERE operation_id IS NOT NULL")
        .await;
    for target in ["create-space", "change-space-lifecycle", "create-account"] {
        let receipt = commands
            .records
            .iter()
            .find(|row| {
                matches!(row,
                    TargetRecord::ControlCommands { target: name, .. } if name == target
                )
            })
            .unwrap();
        let TargetRecord::ControlCommands {
            command_key,
            safe_result: Some(safe_result),
            operation_id: Some(op),
            expires_at,
            ..
        } = receipt
        else {
            panic!("missing operation receipt for {target}")
        };
        let operation = operations
            .records
            .iter()
            .find(|row| {
                matches!(row,
                    TargetRecord::ControlOperations { operation_id, .. } if operation_id == op
                )
            })
            .unwrap();
        let mut malformed: serde_json::Value = serde_json::from_str(safe_result).unwrap();
        let mut no_events = malformed.clone();
        no_events.as_object_mut().unwrap().remove("events");
        let mut extra = malformed.clone();
        extra["value"]["unexpected"] = serde_json::json!(true);
        let required = match target {
            "create-space" => "space",
            "change-space-lifecycle" => "operation",
            _ => "personal_space",
        };
        malformed["value"].as_object_mut().unwrap().remove(required);
        // Reject malformed receipts at append, before checking their operation at finish.
        for (reference, result) in [
            (None, safe_result.clone()),
            (
                Some(RequestId::from_bytes([96; 16]).to_string()),
                safe_result.clone(),
            ),
            (Some(op.clone()), no_events.to_string()),
            (Some(op.clone()), malformed.to_string()),
            (Some(op.clone()), extra.to_string()),
        ] {
            let mut bad = receipt.clone();
            let TargetRecord::ControlCommands {
                operation_id,
                safe_result,
                ..
            } = &mut bad
            else {
                unreachable!()
            };
            *operation_id = reference;
            *safe_result = Some(result);
            let mut import = fixture
                .store
                .begin_target_import(restore_ctx())
                .await
                .unwrap();
            assert_invalid_state(import.append(&[bad]).await.unwrap_err());
        }

        reject_broken_operations(fixture, receipt, operation, target).await;
        let mut orphan = fixture
            .store
            .begin_target_import(restore_ctx())
            .await
            .unwrap();
        orphan.append(std::slice::from_ref(receipt)).await.unwrap();
        assert_invalid_state(orphan.finish().await.unwrap_err());

        // Direct SQL INSERT bypassing import validation must still be rejected by DB CHECK.
        let sql_res = match &mut fixture.observer {
            Observer::Sqlite(c) => sqlx::query(
                "INSERT INTO control_commands(owner,actor,command_key,request_hash,target,expected,result_revision,state,safe_result,operation_id,expires_at) VALUES (?1,?1,?2,?3,?4,0,1,'committed',?5,NULL,?6)",
            )
            .bind(owner.as_str())
            .bind(command_key)
            .bind(&[9u8; 32][..])
            .bind(target)
            .bind(safe_result)
            .bind(*expires_at)
            .execute(c)
            .await
            .map(|_| ()),
            Observer::Postgres(c) => sqlx::query(
                "INSERT INTO v1_control.control_commands(owner,actor,command_key,request_hash,target,expected,result_revision,state,safe_result,operation_id,expires_at) VALUES ($1,$1,$2,$3,$4,0,1,'committed',$5,NULL,$6)",
            )
            .bind(owner.as_str())
            .bind(command_key)
            .bind(&[9u8; 32][..])
            .bind(target)
            .bind(safe_result)
            .bind(*expires_at)
            .execute(c)
            .await
            .map(|_| ()),
        };
        assert!(
            matches!(sql_res, Err(sqlx::Error::Database(ref err)) if err.is_check_violation()),
            "pg={pg}: DB CHECK constraint must reject NULL operation_id on {target}"
        );

        // The Space is already active or archived. A pending operation could
        // never complete its admission transition after restore.
        let mut unfinished = operation.clone();
        let TargetRecord::ControlOperations {
            state,
            canonical_receipt,
            next_action,
            ..
        } = &mut unfinished
        else {
            unreachable!()
        };
        *state = "pending".into();
        *canonical_receipt = None;
        *next_action = if target == "change-space-lifecycle" {
            "revoke-then-canonical"
        } else {
            "ensure-space"
        }
        .into();
        let mut import = fixture
            .store
            .begin_target_import(restore_ctx())
            .await
            .unwrap();
        import.append(&[unfinished]).await.unwrap();
        import.append(std::slice::from_ref(receipt)).await.unwrap();
        assert_invalid_state(import.finish().await.unwrap_err());

        // A truncated 3-tuple receipt without slug is rejected under clean-slate v1.
        if target == "create-space" {
            let mut truncated = operation.clone();
            let TargetRecord::ControlOperations {
                canonical_receipt: Some(raw),
                ..
            } = &mut truncated
            else {
                unreachable!()
            };
            let mut value: serde_json::Value = serde_json::from_str(raw).unwrap();
            assert!(value.as_array_mut().unwrap().pop().unwrap().is_string());
            *raw = value.to_string();
            let mut import = fixture
                .store
                .begin_target_import(restore_ctx())
                .await
                .unwrap();
            import.append(std::slice::from_ref(receipt)).await.unwrap();
            assert_invalid_state(import.append(&[truncated]).await.unwrap_err());
        }
        // Restore the committed cut in the opposite order.
        let mut import = fixture
            .store
            .begin_target_import(restore_ctx())
            .await
            .unwrap();
        import.append(std::slice::from_ref(receipt)).await.unwrap();
        import
            .append(std::slice::from_ref(operation))
            .await
            .unwrap();
        import.finish().await.unwrap();
    }
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;

    assert_eq!(
        control
            .create_account(ctx.clone(), account)
            .await
            .unwrap()
            .value
            .id,
        created.value.id
    );
    assert_eq!(
        control
            .create_space(ctx, space)
            .await
            .unwrap()
            .value
            .history,
        shared.value.history
    );
    assert_eq!(
        control
            .change_space_lifecycle(management, archive)
            .await
            .unwrap()
            .value
            .space
            .lifecycle,
        SpaceLifecycle::Archived
    );
}

async fn reject_transition(fixture: &Fixture, records: &[TargetRecord]) {
    let mut import = fixture
        .store
        .begin_target_import(restore_ctx())
        .await
        .unwrap();
    if !records.is_empty() {
        import.append(records).await.unwrap();
    }
    assert_invalid_state(import.finish().await.unwrap_err());
}

async fn reject_creation_payloads(fixture: &Fixture, operation: &TargetRecord) {
    for name in [String::new(), "a".repeat(257), "a\0b".into()] {
        let mut bad = operation.clone();
        let TargetRecord::ControlOperations {
            payload,
            payload_hash,
            ..
        } = &mut bad
        else {
            unreachable!()
        };
        let mut value: serde_json::Value = serde_json::from_str(payload).unwrap();
        value["name"] = serde_json::json!(name);
        *payload = value.to_string();
        *payload_hash = blake3::hash(payload.as_bytes()).as_bytes().to_vec();
        let mut import = fixture
            .store
            .begin_target_import(restore_ctx())
            .await
            .unwrap();
        assert_invalid_state(import.append(&[bad]).await.unwrap_err());
    }
}

async fn recover_pending_operations(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "recover_pending_operations").await;
    let owner = PrincipalId::from_bytes([1; 16]);
    let perimeter = || PerimeterAttestation::attest_checked().with_human_management();
    let mode = AuthenticationMode::TrustedNone {
        owner: owner.clone(),
    };
    let control = fixture.service(mode.clone()).await.unwrap();
    fixture
        .catalog
        .fail_after_create
        .store(true, Ordering::SeqCst);
    assert!(
        control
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
            .is_err()
    );
    drop(control);
    fixture
        .catalog
        .fail_after_create
        .store(false, Ordering::SeqCst);

    // A real interrupted bootstrap leaves both Personal and Instance creation
    // pending without command rows. Check both even when the join is empty.
    let (commands, operations) = operation_cut(&fixture, pg).await;
    assert!(commands.records.is_empty());
    assert_eq!(operations.records.len(), 2);
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture
        .observer
        .execute("DELETE FROM control_operations")
        .await;
    fixture
        .observer
        .execute("UPDATE space_admission SET state='active' WHERE space_id IN (SELECT space_id FROM instance_space)")
        .await;
    reject_transition(&fixture, &operations.records).await;
    fixture
        .observer
        .execute("UPDATE space_admission SET state='pending'")
        .await;

    // Omitting either operation used to leave a pending admission forever.
    // Malformed names must be rejected even with a recomputed payload hash.
    for operation in &operations.records {
        reject_transition(&fixture, std::slice::from_ref(operation)).await;
        reject_creation_payloads(&fixture, operation).await;
    }
    let instance = fixture
        .observer
        .text("SELECT space_id FROM instance_space WHERE singleton=1")
        .await;
    fixture.observer.execute("DELETE FROM instance_space").await;
    reject_transition(&fixture, &operations.records).await;
    let mut cut = operations.records;
    cut.push(TargetRecord::InstanceSpace {
        singleton: 1,
        space_id: instance.clone(),
    });
    fixture
        .observer
        .execute("UPDATE space_members SET role='viewer'")
        .await;
    reject_transition(&fixture, &cut).await;
    fixture.observer.execute("DELETE FROM space_members").await;
    reject_transition(&fixture, &cut).await;
    let personal = fixture
        .observer
        .text("SELECT personal_space_id FROM users WHERE is_admin=1")
        .await;
    let member = |space_id, admission: &str| TargetRecord::SpaceMembers {
        space_id,
        user_id: owner.to_string(),
        role: "owner".into(),
        admission: admission.into(),
        revision: 0,
        created_at: fixture.clock.0.load(Ordering::SeqCst),
    };
    let personal_owner = member(personal.clone(), "active");
    cut.push(member(personal, "pending"));
    cut.push(member(instance, "pending"));
    reject_transition(&fixture, &cut).await;
    cut.pop();
    fixture
        .store
        .import_target_batch(restore_ctx(), &cut)
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
    let control = fixture.service(mode.clone()).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM space_admission WHERE state='active'")
            .await,
        2
    );

    let auth = control.trusted_none(perimeter(), budget()).await.unwrap();
    let create = AccountMutation {
        identity: command(&owner, &owner, 1, ControlRevision::ZERO),
        input: CreateSpace {
            id: SpaceId::from_bytes([2; 16]),
            kind: SpaceKind::Shared,
            name: "Shared".into(),
        },
    };
    fixture
        .catalog
        .fail_after_create
        .store(true, Ordering::SeqCst);
    assert!(
        control
            .create_space(AccountContext::new(auth, budget()), create.clone())
            .await
            .is_err()
    );
    drop(control);
    fixture
        .catalog
        .fail_after_create
        .store(false, Ordering::SeqCst);
    let (_, operations) = operation_cut(&fixture, pg).await;
    let shared_operation = operations
        .records
        .iter()
        .find(|row| {
            matches!(row, TargetRecord::ControlOperations { state, .. } if state == "pending")
        })
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture
        .observer
        .execute("DELETE FROM control_operations WHERE state='pending'")
        .await;
    reject_creation_payloads(&fixture, shared_operation).await;
    fixture
        .observer
        .execute("UPDATE space_members SET admission='active' WHERE admission='pending'")
        .await;
    reject_transition(&fixture, std::slice::from_ref(shared_operation)).await;
    fixture
        .observer
        .execute("UPDATE space_members SET admission='pending' WHERE space_id IN (SELECT space_id FROM space_admission WHERE state='pending')")
        .await;
    fixture
        .store
        .import_target_batch(restore_ctx(), std::slice::from_ref(shared_operation))
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
    let control = fixture.service(mode.clone()).await.unwrap();
    let auth = control.trusted_none(perimeter(), budget()).await.unwrap();
    let shared = control
        .create_space(AccountContext::new(auth, budget()), create)
        .await
        .unwrap();
    let auth = control.trusted_none(perimeter(), budget()).await.unwrap();
    let management = SpaceContext::new(auth, shared.value.history, budget()).unwrap();
    let archive = SpaceLifecycleChange {
        command: CommandKey::from_bytes([3; 16]),
        lifecycle: SpaceLifecycle::Archived,
        expected: ControlRevision::ZERO,
    };
    fixture
        .catalog
        .fail_after_lifecycle
        .store(true, Ordering::SeqCst);
    assert!(
        control
            .change_space_lifecycle(management.clone(), archive.clone())
            .await
            .is_err()
    );
    drop(control);
    fixture
        .catalog
        .fail_after_lifecycle
        .store(false, Ordering::SeqCst);

    let (commands, mut operations) = operation_cut(&fixture, pg).await;
    assert_eq!(commands.records.len(), 2);
    let operation = operations
        .records
        .iter_mut()
        .find_map(|row| match row {
            TargetRecord::ControlOperations { kind, state, .. } if kind == "lifecycle" => {
                Some(state)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(operation.as_str(), "pending");
    *operation = "canonical".into();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture
        .observer
        .execute("DELETE FROM control_commands")
        .await;
    fixture
        .observer
        .execute("DELETE FROM control_operations")
        .await;
    // A closing admission cannot be recovered from committed creates alone.
    let creates: Vec<_> = operations
        .records
        .iter()
        .filter(|row| {
            matches!(row, TargetRecord::ControlOperations { kind, .. } if kind == "create-space")
        })
        .cloned()
        .collect();
    reject_transition(&fixture, &creates).await;
    for sql in [
        "UPDATE space_admission SET revision=2,admission_epoch=1 WHERE state='closing'",
        "UPDATE space_admission SET revision=1,admission_epoch=2 WHERE state='closing'",
    ] {
        fixture.observer.execute(sql).await;
        assert_invalid_state(
            fixture
                .store
                .import_target_batch(restore_ctx(), &operations.records)
                .await
                .unwrap_err(),
        );
    }
    fixture
        .observer
        .execute("UPDATE space_admission SET admission_epoch=1 WHERE state='closing'")
        .await;
    let mut import = fixture
        .store
        .begin_target_import(restore_ctx())
        .await
        .unwrap();
    import.append(&operations.records).await.unwrap();
    import.append(&commands.records).await.unwrap();
    import.finish().await.unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
    let recovered = fixture.service(mode).await.unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM control_operations WHERE state!='committed'")
            .await,
        0
    );
    let replay = recovered
        .change_space_lifecycle(management, archive.clone())
        .await
        .unwrap();
    assert_eq!(replay.value.space.lifecycle, SpaceLifecycle::Archived);
    assert_eq!(replay.revision.get(), 1);

    // Both Personal and Shared can report Active. Restore their actual
    // receipts, including the older archive of the same Shared Space.
    let auth = recovered.trusted_none(perimeter(), budget()).await.unwrap();
    let account = AccountContext::new(auth.clone(), budget());
    let (personal_ctx, request) =
        Box::pin(fixture.interrupt_personal_activation(&recovered, &account)).await;
    // Resuming activation changes admission only. A missing member would
    // leave the Personal Space active without its owner after recovery.
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture
        .observer
        .execute("DELETE FROM space_members WHERE space_id IN (SELECT space_id FROM space_admission WHERE state='closing')")
        .await;
    reject_transition(&fixture, &[]).await;
    fixture
        .store
        .import_target_batch(restore_ctx(), &[personal_owner])
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
    let personal = recovered
        .change_space_lifecycle(personal_ctx, request)
        .await
        .unwrap();
    let management = recovered
        .admit_space_management(AccountContext::new(auth, budget()), replay.value.history)
        .await
        .unwrap();
    let activate = SpaceLifecycleChange {
        command: CommandKey::from_bytes([4; 16]),
        lifecycle: SpaceLifecycle::Active,
        expected: replay.revision,
    };
    let active = recovered
        .change_space_lifecycle(management.clone(), activate.clone())
        .await
        .unwrap();
    assert_eq!(active.value.space.kind, SpaceKind::Shared);
    assert_eq!(active.value.space.lifecycle, SpaceLifecycle::Active);

    let (_, operations) = operation_cut(&fixture, pg).await;
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture
        .observer
        .execute("DELETE FROM control_operations")
        .await;
    for (space, wrong_kind) in [
        (&active.value.space, SpaceKind::Instance),
        (&active.value.space, SpaceKind::Personal),
        (&personal.value.space, SpaceKind::Shared),
    ] {
        let mut cut = operations.records.clone();
        let mut changed = 0;
        for row in &mut cut {
            if let TargetRecord::ControlOperations {
                kind,
                canonical_receipt: Some(raw),
                ..
            } = row
                && kind == "lifecycle"
            {
                let mut receipt: serde_json::Value = serde_json::from_str(raw).unwrap();
                if receipt[0] == serde_json::json!(space) {
                    receipt[0]["kind"] = serde_json::json!(wrong_kind);
                    *raw = receipt.to_string();
                    changed += 1;
                }
            }
        }
        assert_eq!(changed, 1);
        assert_invalid_state(
            fixture
                .store
                .import_target_batch(restore_ctx(), &cut)
                .await
                .expect_err("reactivation receipt changed the Space kind"),
        );
    }
    fixture
        .store
        .import_target_batch(restore_ctx(), &operations.records)
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
    let archived = recovered
        .change_space_lifecycle(management.clone(), archive)
        .await
        .unwrap();
    assert_eq!(archived.value.space.lifecycle, SpaceLifecycle::Archived);
    assert_eq!(archived.revision, replay.revision);
    let replay = recovered
        .change_space_lifecycle(management.clone(), activate.clone())
        .await
        .unwrap();
    assert_eq!(replay.revision, active.revision);
    assert_eq!(replay.value.space, active.value.space);

    // A row written before import validation was tightened must also be
    // checked against the live catalog before returning the saved result.
    fixture
        .observer
        .execute(
            r#"UPDATE control_operations
               SET canonical_receipt=replace(canonical_receipt,'"kind":"Shared"','"kind":"Personal"')
               WHERE kind='lifecycle' AND canonical_receipt LIKE '%"lifecycle":"Active"%'"#,
        )
        .await;
    assert!(matches!(
        recovered.change_space_lifecycle(management, activate).await,
        Err(PortError::Unavailable(failure))
            if failure.effect() == notarium_core::error::CommitEffect::Unknown
    ));
    drop(recovered);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_recover_pending_operations() {
    recover_pending_operations(false).await;
}

#[tokio::test]
async fn postgres_recover_pending_operations() {
    recover_pending_operations(true).await;
}

async fn restore_instance_space(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "restore_instance_space").await;
    let owner = PrincipalId::from_bytes([1; 16]);
    let mode = AuthenticationMode::TrustedNone {
        owner: owner.clone(),
    };
    let control = fixture.service(mode.clone()).await.unwrap();
    let perimeter = || PerimeterAttestation::attest_checked().with_human_management();
    let boot = control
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
    let auth = control.trusted_none(perimeter(), budget()).await.unwrap();
    let instance = auth.instance_space().unwrap().clone();
    let singleton = TargetRecord::InstanceSpace {
        singleton: 1,
        space_id: instance.to_string(),
    };
    let (_, operations) = operation_cut(&fixture, pg).await;
    assert_eq!(operations.records.len(), 2);
    drop(control);

    // A resumed import must also check operations from an earlier page.
    // A different active Space satisfies the FK but contradicts the receipt.
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture.observer.execute("DELETE FROM instance_space").await;
    let other = SpaceId::from_bytes([2; 16]).to_string();
    reject_transition(
        &fixture,
        &[
            TargetRecord::SpaceAdmission {
                space_id: other.clone(),
                state: "active".into(),
                revision: 0,
                admission_epoch: 0,
            },
            TargetRecord::InstanceSpace {
                singleton: 1,
                space_id: other,
            },
        ],
    )
    .await;
    fixture
        .observer
        .execute("DELETE FROM control_operations")
        .await;
    reject_transition(&fixture, &operations.records).await;
    let mut import = fixture
        .store
        .begin_target_import(restore_ctx())
        .await
        .unwrap();
    import.append(&operations.records).await.unwrap();
    import
        .append(std::slice::from_ref(&singleton))
        .await
        .unwrap();
    import.finish().await.unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
    let control = fixture.service(mode.clone()).await.unwrap();
    let auth = control.trusted_none(perimeter(), budget()).await.unwrap();
    assert_eq!(auth.instance_space(), Some(&instance));

    // Retention removes creation receipts. The singleton still has no
    // members, cannot be personal and must keep its initial admission.
    fixture.clock.0.fetch_add(31 * 86_400_000, Ordering::SeqCst);
    control.cleanup_telemetry(maintenance(), 200).await.unwrap();
    drop(control);
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM control_operations")
            .await,
        0
    );
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture.observer.execute("DELETE FROM instance_space").await;
    reject_transition(&fixture, &[]).await;
    let member = |space_id| TargetRecord::SpaceMembers {
        space_id,
        user_id: owner.to_string(),
        role: "owner".into(),
        admission: "active".into(),
        revision: 0,
        created_at: fixture.clock.0.load(Ordering::SeqCst),
    };
    reject_transition(&fixture, &[singleton.clone(), member(instance.to_string())]).await;
    let personal = boot.account.personal_space.unwrap().to_string();
    fixture.observer.execute("DELETE FROM space_members").await;
    reject_transition(
        &fixture,
        &[TargetRecord::InstanceSpace {
            singleton: 1,
            space_id: personal.clone(),
        }],
    )
    .await;
    fixture
        .observer
        .execute("UPDATE space_admission SET state='archived'")
        .await;
    reject_transition(&fixture, std::slice::from_ref(&singleton)).await;
    fixture
        .observer
        .execute("UPDATE space_admission SET state='active'")
        .await;
    fixture
        .store
        .import_target_batch(restore_ctx(), &[member(personal), singleton])
        .await
        .unwrap();
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_restore_instance_space() {
    restore_instance_space(false).await;
}

#[tokio::test]
async fn postgres_restore_instance_space() {
    restore_instance_space(true).await;
}

#[tokio::test]
async fn sqlite_cleanup_prunes_expired_operational_rows_across_all_tables() {
    cleanup_operational_tables(false).await;
}
#[tokio::test]
async fn postgres_cleanup_prunes_expired_operational_rows_across_all_tables() {
    cleanup_operational_tables(true).await;
}
