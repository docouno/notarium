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
};
use provider::*;
use std::{
    collections::BTreeSet,
    sync::{Arc, atomic::Ordering},
};
use support::*;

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
fn result(value: EpisodeStartResult) -> AgentEpisode {
    match value {
        EpisodeStartResult::New(value) | EpisodeStartResult::Resumed(value) => value,
    }
}
fn not_found<T: std::fmt::Debug>(result: Result<T, PortError>) {
    assert!(
        matches!(
            result,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "{result:?}"
    );
}
async fn update(
    service: &ControlService,
    ctx: &AccountContext,
    episode: &AgentEpisode,
    key: u8,
) -> AgentEpisode {
    service
        .update_episode(
            ctx.clone(),
            AccountMutation {
                identity: identity(service, ctx, key).await,
                input: EpisodeMutation::Full(EpisodeUpdate {
                    episode: episode.id.clone(),
                    name: episode.name.clone(),
                    active_role: episode.active_role.clone(),
                    project_hint: episode.project_hint.clone(),
                }),
            },
        )
        .await
        .unwrap_or_else(|error| panic!("episode update {key}: {error:?}"))
        .value
}
async fn exercise(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "episodes").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new("episode test password".into())),
            },
        )
        .await
        .unwrap();
    let token = bootstrap.session.unwrap().token;
    let auth = service
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    let ctx = AccountContext::new(auth.clone(), budget());
    let personal = bootstrap.account.personal_space.unwrap();
    let project = FolderRef {
        space_id: personal.clone(),
        folder_id: FolderId::from_bytes([3; 16]),
    };
    fixture.catalog.project_entries.lock().unwrap().insert(
        (personal.clone(), project.folder_id.clone()),
        project_info(project.clone(), "Project", "project"),
    );
    let request = AccountMutation {
        identity: identity(&service, &ctx, 1).await,
        input: StartEpisode {
            selector: EpisodeSelector::New {
                requested: EpisodeId::parse("ses_A0b1C2d3E4_-").unwrap(),
                name: Some("working".into()),
            },
            project_hint: Some(project.clone()),
            active_role: None,
            expected_project_hint: Default::default(),
        },
    };
    let (one, replay) = tokio::join!(
        service.start_or_resume_episode(ctx.clone(), request.clone()),
        service.start_or_resume_episode(ctx.clone(), request.clone())
    );
    let one = one.unwrap();
    let replay = replay.unwrap();
    assert_eq!(one.revision, replay.revision);
    let mut original = result(one.value);
    assert_eq!(original.id.as_str(), "ses_A0b1C2d3E4_-");
    assert_eq!(original.id, result(replay.value).id);
    assert_eq!(original.project_hint, Some(project.clone()));
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM agent_sessions")
            .await,
        1
    );
    let mut changed = request.clone();
    changed.input.project_hint = None;
    assert!(matches!(
        service.start_or_resume_episode(ctx.clone(), changed).await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));

    // Starting by existing ID or Name always resumes in place without forking, advancing updated_at_ms.
    fixture.clock.0.fetch_add(1500, Ordering::SeqCst);
    let resumed_id = service
        .start_or_resume_episode(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 20).await,
                input: StartEpisode {
                    selector: EpisodeSelector::Id(original.id.clone()),
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    assert!(matches!(resumed_id.value, EpisodeStartResult::Resumed(_)));
    let resumed_ep = result(resumed_id.value);
    assert_eq!(resumed_ep.id, original.id);
    assert!(resumed_ep.updated_at_ms > original.updated_at_ms);

    fixture.clock.0.fetch_add(1500, Ordering::SeqCst);
    let resumed_name = service
        .start_or_resume_episode(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 24).await,
                input: StartEpisode {
                    selector: EpisodeSelector::Name("working".into()),
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    assert!(matches!(resumed_name.value, EpisodeStartResult::Resumed(_)));
    assert_eq!(result(resumed_name.value).id, original.id);

    // Duplicate explicit name creation for the same owner is rejected cleanly.
    let dup_err = service
        .start_or_resume_episode(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 25).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: EpisodeId::parse("ses_DupName00001").unwrap(),
                        name: Some("working".into()),
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await;
    assert!(matches!(
        dup_err,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::DuplicateKey
    ));

    // O(1) lookup by name returns the session when present and None when absent.
    let by_name = service
        .get_episode_by_name(ctx.clone(), "working".into())
        .await
        .unwrap()
        .expect("named session must resolve");
    assert_eq!(by_name.id, original.id);
    assert!(
        service
            .get_episode_by_name(ctx.clone(), "no-such-session".into())
            .await
            .unwrap()
            .is_none()
    );

    // Saved role metadata must remain pinned to its current revision.
    let role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "fixture-role".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([5; 16]),
    };
    let summary = AbilitySummary {
        reference: role.clone(),
        kind: AbilityKind::Role,
        name: "fixture-role".into(),
        description: None,
        lifecycle: Lifecycle::Active,
        healthy: true,
        skill_links: vec![],
        metadata: None,
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(summary.clone());
    original.active_role = Some(role.clone());
    original = update(&service, &ctx, &original, 30).await;
    assert_eq!(original.active_role, Some(role.clone()));
    let mut tip = summary.clone();
    tip.reference.revision = RevisionId::from_bytes([7; 16]);
    fixture.catalog.ability_entries.lock().unwrap().push(tip);
    let projected = service
        .get_episode(ctx.clone(), original.id.clone())
        .await
        .unwrap();
    assert!(projected.active_role.is_none());
    assert_eq!(
        projected.diagnostics,
        vec![EpisodeDiagnostic::RoleUnavailable]
    );
    fixture.catalog.project_entries.lock().unwrap().clear();
    let projected = result(
        service
            .start_or_resume_episode(ctx.clone(), request)
            .await
            .unwrap()
            .value,
    );
    assert!(projected.project_hint.is_none());
    assert!(
        projected
            .diagnostics
            .contains(&EpisodeDiagnostic::ProjectUnavailable)
    );
    assert!(projected.active_role.is_none());

    // An owned episode does not broaden a narrowed credential's read authority,
    // and empty `read_classes` on the thread Space is rejected at auth construction.
    let mut zero_read_grants = auth.spaces().clone();
    zero_read_grants.get_mut(&personal).unwrap().read_classes = BTreeSet::new();
    assert!(matches!(
        auth.for_agent_run(
            AgentRunId::from_bytes([8; 16]),
            personal.clone(),
            ChatAudience::Personal,
            zero_read_grants,
        ),
        Err(DomainError::ResourceNotFound)
    ));
    let mut narrow_grants = auth.spaces().clone();
    narrow_grants.get_mut(&personal).unwrap().read_classes =
        BTreeSet::from([notarium_core::classes::DocClass::UserDoc]);
    let narrowed = auth
        .for_agent_run(
            AgentRunId::from_bytes([9; 16]),
            personal.clone(),
            ChatAudience::Personal,
            narrow_grants,
        )
        .unwrap();
    let projected = service
        .get_episode(AccountContext::new(narrowed, budget()), original.id.clone())
        .await
        .unwrap();
    assert!(projected.project_hint.is_none());
    assert!(projected.active_role.is_none());

    let other = service
        .create_account(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 40).await,
                input: NewAccount {
                    username: "other".into(),
                    email: None,
                    display_name: "Other".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    service
        .change_password(
            ctx.clone(),
            ChangePassword {
                account: other.id.clone(),
                current: None,
                replacement: SecretString::new("other episode password".into()),
                expected: other.revision,
            },
        )
        .await
        .unwrap();
    let other_session = service
        .login(
            budget(),
            PasswordLogin {
                identifier: other.username,
                password: SecretString::new("other episode password".into()),
            },
        )
        .await
        .unwrap();
    let other_ctx = AccountContext::new(
        service
            .resolve(evidence(
                AuthEvidenceKind::Session,
                other_session.token.expose(),
            ))
            .await
            .unwrap(),
        budget(),
    );
    not_found(service.get_episode(other_ctx, original.id.clone()).await);

    // Space-narrowed callers must never see or collide with hidden excluded-Space sessions.
    let amb_space_commit = service
        .create_space(
            ctx.clone(),
            AccountMutation {
                identity: identity(&service, &ctx, 44).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([0x7A; 16]),
                    kind: SpaceKind::Shared,
                    name: "Ambiguous Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let amb_space = amb_space_commit.value;
    let amb_ctx = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let amb_proj = FolderRef {
        space_id: amb_space.space.id.clone(),
        folder_id: FolderId::from_bytes([0x7B; 16]),
    };
    fixture.catalog.project_entries.lock().unwrap().insert(
        (amb_space.space.id.clone(), amb_proj.folder_id.clone()),
        project_info(amb_proj.clone(), "Ambiguous Project", "amb-proj"),
    );
    let e_shared_a = result(
        service
            .start_or_resume_episode(
                amb_ctx.clone(),
                AccountMutation {
                    identity: identity(&service, &amb_ctx, 46).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::New {
                            requested: EpisodeId::parse("ses_AmbShar00002").unwrap(),
                            name: Some("shared-only-name".into()),
                        },
                        project_hint: Some(amb_proj.clone()),
                        active_role: None,
                        expected_project_hint: Default::default(),
                    },
                },
            )
            .await
            .unwrap()
            .value,
    );
    let personal_only_ctx = AccountContext::new(
        amb_ctx.auth().restrict_to_space(&personal).unwrap(),
        budget(),
    );
    // Named episode operations share an account-wide unique `(owner_id, name)` namespace
    // and therefore fail uniformly with `ResourceNotFound` for narrowed credentials
    // regardless of whether the probed name exists in another Space/project or is free.
    for probe_name in ["shared-only-name", "absent-narrowed-probe"] {
        not_found(
            service
                .get_episode_by_name(personal_only_ctx.clone(), probe_name.into())
                .await,
        );
        not_found(
            service
                .start_or_resume_episode(
                    personal_only_ctx.clone(),
                    AccountMutation {
                        identity: identity(
                            &service,
                            &amb_ctx,
                            if probe_name == "shared-only-name" {
                                147
                            } else {
                                148
                            },
                        )
                        .await,
                        input: StartEpisode {
                            selector: EpisodeSelector::Name(probe_name.into()),
                            project_hint: None,
                            active_role: None,
                            expected_project_hint: Default::default(),
                        },
                    },
                )
                .await,
        );
        not_found(
            service
                .start_or_resume_episode(
                    personal_only_ctx.clone(),
                    AccountMutation {
                        identity: identity(
                            &service,
                            &amb_ctx,
                            if probe_name == "shared-only-name" {
                                149
                            } else {
                                150
                            },
                        )
                        .await,
                        input: StartEpisode {
                            selector: EpisodeSelector::New {
                                requested: EpisodeId::from_bytes(
                                    [if probe_name == "shared-only-name" {
                                        0xE1
                                    } else {
                                        0xE2
                                    }; 16],
                                ),
                                name: Some(probe_name.into()),
                            },
                            project_hint: None,
                            active_role: None,
                            expected_project_hint: Default::default(),
                        },
                    },
                )
                .await,
        );
    }
    // Unnamed creation and explicit ID resumption remain available to narrowed credentials.
    let unnamed_narrowed = service
        .start_or_resume_episode(
            personal_only_ctx.clone(),
            AccountMutation {
                identity: identity(&service, &amb_ctx, 47).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: EpisodeId::parse("ses_AmbPers00001").unwrap(),
                        name: None,
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .expect("narrowed credential must still open unnamed sessions")
        .value;
    let unnamed_id = match unnamed_narrowed {
        EpisodeStartResult::New(ep) => ep.id,
        EpisodeStartResult::Resumed(_) => panic!("expected New unnamed session"),
    };
    let resumed_narrowed = service
        .start_or_resume_episode(
            personal_only_ctx,
            AccountMutation {
                identity: identity(&service, &amb_ctx, 48).await,
                input: StartEpisode {
                    selector: EpisodeSelector::Id(unnamed_id.clone()),
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .expect("narrowed credential must still resume its own session by ID")
        .value;
    assert!(matches!(
        resumed_narrowed,
        EpisodeStartResult::Resumed(ep) if ep.id == unnamed_id
    ));

    Box::pin(exercise_shared_isolation_and_revoked_space(
        &mut fixture,
        &service,
        &amb_ctx,
        &personal,
        &amb_space.history,
        &amb_proj,
        &e_shared_a,
        &other.id,
        other_session.token.expose(),
    ))
    .await;

    drop(service);
    fixture.close().await;
}

#[allow(clippy::too_many_arguments)]
async fn exercise_shared_isolation_and_revoked_space(
    fixture: &mut Fixture,
    service: &Arc<ControlService>,
    amb_ctx: &AccountContext,
    personal_space: &SpaceId,
    amb_space_history: &HistoryScope,
    amb_proj: &FolderRef,
    e_shared_a: &AgentEpisode,
    other_id: &PrincipalId,
    other_session_token: &str,
) {
    let e_shared_b = result(
        service
            .start_or_resume_episode(
                amb_ctx.clone(),
                AccountMutation {
                    identity: identity(service, amb_ctx, 50).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::New {
                            requested: EpisodeId::parse("ses_AmbShar00003").unwrap(),
                            name: Some("sibling-shared".into()),
                        },
                        project_hint: Some(amb_proj.clone()),
                        active_role: None,
                        expected_project_hint: Default::default(),
                    },
                },
            )
            .await
            .unwrap()
            .value,
    );
    let mut shared_grants = std::collections::BTreeMap::new();
    let mut g = amb_ctx.auth().spaces()[&amb_space_history.space_id].clone();
    g.project_root = Some(amb_proj.folder_id.clone());
    shared_grants.insert(amb_space_history.space_id.clone(), g);
    let unbound_shared_run = amb_ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x91; 16]),
            amb_space_history.space_id.clone(),
            ChatAudience::Shared,
            shared_grants.clone(),
        )
        .unwrap();
    not_found(
        service
            .get_episode(
                AccountContext::new(unbound_shared_run.clone(), budget()),
                e_shared_a.id.clone(),
            )
            .await,
    );
    not_found(
        service
            .get_episode(
                AccountContext::new(unbound_shared_run, budget()),
                e_shared_b.id.clone(),
            )
            .await,
    );
    let bound_shared_run = amb_ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x92; 16]),
            amb_space_history.space_id.clone(),
            ChatAudience::Shared,
            shared_grants,
        )
        .unwrap()
        .with_chat_episode(e_shared_a.id.clone());
    let bound_ctx = AccountContext::new(bound_shared_run, budget());
    assert_eq!(
        service
            .get_episode(bound_ctx.clone(), e_shared_a.id.clone())
            .await
            .unwrap()
            .id,
        e_shared_a.id
    );
    not_found(
        service
            .get_episode(bound_ctx.clone(), e_shared_b.id.clone())
            .await,
    );
    not_found(
        service
            .bootstrap_context(
                bound_ctx.clone(),
                e_shared_b.id.clone(),
                None,
                ControlPageRequest::new(5, None).unwrap(),
            )
            .await,
    );
    assert!(matches!(
        service
            .update_episode(
                bound_ctx,
                AccountMutation {
                    identity: identity(service, amb_ctx, 51).await,
                    input: EpisodeMutation::Full(EpisodeUpdate {
                        episode: e_shared_b.id.clone(),
                        name: Some("hijack".into()),
                        active_role: None,
                        project_hint: Some(amb_proj.clone()),
                    }),
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    // Unnarrowed, unpinned owner whose membership in the hinted Space is later
    // revoked must still be able to inspect (`ProjectUnavailable`) and clear `project_hint`.
    let amb_space_ctx =
        SpaceContext::new(amb_ctx.auth().clone(), amb_space_history.clone(), budget()).unwrap();
    let added_rev = service
        .change_membership(
            amb_space_ctx.clone(),
            MembershipChange {
                command: CommandKey::from_bytes([52; 16]),
                member: other_id.clone(),
                role: Some(SpaceRole::Editor),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap()
        .revision;
    let other_member_ctx = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, other_session_token))
            .await
            .unwrap(),
        budget(),
    );
    let other_ep = result(
        service
            .start_or_resume_episode(
                other_member_ctx.clone(),
                AccountMutation {
                    identity: identity(service, &other_member_ctx, 53).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::New {
                            requested: EpisodeId::parse("ses_OthRev000001").unwrap(),
                            name: Some("revoked-space-ep".into()),
                        },
                        project_hint: Some(amb_proj.clone()),
                        active_role: None,
                        expected_project_hint: Default::default(),
                    },
                },
            )
            .await
            .unwrap()
            .value,
    );
    service
        .change_membership(
            amb_space_ctx,
            MembershipChange {
                command: CommandKey::from_bytes([54; 16]),
                member: other_id.clone(),
                role: None,
                expected: added_rev,
            },
        )
        .await
        .unwrap();
    let other_after_ctx = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, other_session_token))
            .await
            .unwrap(),
        budget(),
    );
    let inspected = service
        .get_episode(other_after_ctx.clone(), other_ep.id.clone())
        .await
        .expect("unnarrowed owner must inspect episode after Space removal");
    assert!(inspected.project_hint.is_none());
    assert!(
        inspected
            .diagnostics
            .contains(&EpisodeDiagnostic::ProjectUnavailable)
    );
    let cleared_after_leave = service
        .update_episode(
            other_after_ctx.clone(),
            AccountMutation {
                identity: identity(service, &other_after_ctx, 55).await,
                input: EpisodeMutation::Full(EpisodeUpdate {
                    episode: inspected.id.clone(),
                    name: inspected.name.clone(),
                    active_role: inspected.active_role.clone(),
                    project_hint: None,
                }),
            },
        )
        .await
        .expect("unnarrowed owner must clear project_hint after Space removal")
        .value;
    assert!(cleared_after_leave.project_hint.is_none());

    // Monotone `AgentRun` episode visibility:
    // (a) A project-pinned `AgentRun(Shared)` bound to an unpinned episode (project_hint: None)
    //     or sibling-project episode MUST NOT read it (ResourceNotFound).
    // (b) A Space-wide `AgentRun(Personal)` running in a Shared Space (without Personal Space
    //     in `spaces`) CAN still read its own unnamed `chat_episode`.
    let unnamed_ep = result(
        service
            .start_or_resume_episode(
                amb_ctx.clone(),
                AccountMutation {
                    identity: identity(service, amb_ctx, 56).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::New {
                            requested: EpisodeId::parse("ses_UnpinRun0001").unwrap(),
                            name: None,
                        },
                        project_hint: None,
                        active_role: None,
                        expected_project_hint: Default::default(),
                    },
                },
            )
            .await
            .unwrap()
            .value,
    );
    let mut pinned_grants = std::collections::BTreeMap::new();
    let mut pinned_g = amb_ctx.auth().spaces()[&amb_space_history.space_id].clone();
    pinned_g.project_root = Some(amb_proj.folder_id.clone());
    pinned_grants.insert(amb_space_history.space_id.clone(), pinned_g);
    let pinned_shared_unpinned_ep = amb_ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x93; 16]),
            amb_space_history.space_id.clone(),
            ChatAudience::Shared,
            pinned_grants,
        )
        .unwrap()
        .with_chat_episode(unnamed_ep.id.clone());
    not_found(
        service
            .get_episode(
                AccountContext::new(pinned_shared_unpinned_ep, budget()),
                unnamed_ep.id.clone(),
            )
            .await,
    );

    let mut space_wide_shared_only = std::collections::BTreeMap::new();
    let mut sw_g = amb_ctx.auth().spaces()[&amb_space_history.space_id].clone();
    sw_g.project_root = None;
    space_wide_shared_only.insert(amb_space_history.space_id.clone(), sw_g);
    let personal_run_in_shared = amb_ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x94; 16]),
            amb_space_history.space_id.clone(),
            ChatAudience::Personal,
            space_wide_shared_only,
        )
        .unwrap()
        .with_chat_episode(unnamed_ep.id.clone());
    assert_eq!(
        service
            .get_episode(
                AccountContext::new(personal_run_in_shared, budget()),
                unnamed_ep.id.clone(),
            )
            .await
            .expect("Space-wide Personal AgentRun in Shared Space must read its own unnamed chat_episode")
            .id,
        unnamed_ep.id
    );

    // Atomic `StartEpisode { active_role: Some(..) }`:
    // 1. Missing or muted role fails BEFORE inserting an episode row (no partial row).
    // 2. Active role persists atomically in one transaction.
    // 3. Replaying the same request after muting the role succeeds with `active_role: None`.
    // 4. `BearerScope::Read` PAT cannot persist `active_role` via `StartEpisode`.
    let missing_role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "no-such-atomic-role".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([0xA1; 16]),
    };
    let missing_ep_id = EpisodeId::parse("ses_AtomMiss0001").unwrap();
    let missing_res = service
        .start_or_resume_episode(
            amb_ctx.clone(),
            AccountMutation {
                identity: identity(service, amb_ctx, 57).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: missing_ep_id.clone(),
                        name: Some("atomic-missing-role".into()),
                    },
                    project_hint: None,
                    active_role: Some(missing_role),
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await;
    not_found(missing_res);
    not_found(service.get_episode(amb_ctx.clone(), missing_ep_id).await);

    let live_role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "fixture-role".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([7; 16]),
    };
    let atomic_req = AccountMutation {
        identity: identity(service, amb_ctx, 58).await,
        input: StartEpisode {
            selector: EpisodeSelector::New {
                requested: EpisodeId::parse("ses_AtomLive0001").unwrap(),
                name: Some("atomic-live-role".into()),
            },
            project_hint: None,
            active_role: Some(live_role.clone()),
            expected_project_hint: Default::default(),
        },
    };
    let atomic_created = result(
        service
            .start_or_resume_episode(amb_ctx.clone(), atomic_req.clone())
            .await
            .unwrap()
            .value,
    );
    assert_eq!(atomic_created.active_role, Some(live_role.clone()));
    // Mute the role and verify: (a) replaying `atomic_req` succeeds with `active_role: None`,
    // (b) a fresh StartEpisode with the muted role fails without inserting a partial row.
    service
        .set_ability_mute(
            amb_ctx.clone(),
            AccountMutation {
                identity: identity(service, amb_ctx, 59).await,
                input: SetAbilityMute {
                    ability: live_role.identity.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let atomic_replayed = result(
        service
            .start_or_resume_episode(amb_ctx.clone(), atomic_req)
            .await
            .expect("replaying committed StartEpisode(active_role) after mute must succeed")
            .value,
    );
    assert_eq!(atomic_replayed.id, atomic_created.id);
    assert!(atomic_replayed.active_role.is_none());
    let muted_ep_id = EpisodeId::parse("ses_AtomMute0001").unwrap();
    not_found(
        service
            .start_or_resume_episode(
                amb_ctx.clone(),
                AccountMutation {
                    identity: identity(service, amb_ctx, 60).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::New {
                            requested: muted_ep_id.clone(),
                            name: Some("atomic-muted-role".into()),
                        },
                        project_hint: None,
                        active_role: Some(live_role.clone()),
                        expected_project_hint: Default::default(),
                    },
                },
            )
            .await,
    );
    not_found(service.get_episode(amb_ctx.clone(), muted_ep_id).await);
    // Unmute, mint a `BearerScope::Read` PAT, and verify it cannot persist `active_role`.
    service
        .set_ability_mute(
            amb_ctx.clone(),
            AccountMutation {
                identity: identity(service, amb_ctx, 61).await,
                input: SetAbilityMute {
                    ability: live_role.identity.clone(),
                    muted: false,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let acct_rev = service
        .account(amb_ctx.clone(), amb_ctx.auth().principal().clone())
        .await
        .unwrap()
        .revision;
    let ro_pat = service
        .create_pat(
            amb_ctx.clone(),
            CreatePat {
                name: "ep-read-only-pat".into(),
                scope: BearerScope::Read,
                ability_write: false,
                selected_spaces: None,
                expires_at_ms: None,
                expected: acct_rev,
            },
        )
        .await
        .unwrap()
        .value;
    let ro_ctx = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Pat, ro_pat.token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let ro_ep_id = EpisodeId::parse("ses_AtomRead0001").unwrap();
    let ro_err = service
        .start_or_resume_episode(
            ro_ctx,
            AccountMutation {
                identity: identity(service, amb_ctx, 62).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: ro_ep_id.clone(),
                        name: Some("atomic-ro-pat".into()),
                    },
                    project_hint: None,
                    active_role: Some(live_role.clone()),
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await;
    assert!(
        matches!(ro_err, Err(PortError::Domain(DomainError::AccessDenied))),
        "BearerScope::Read PAT must not persist active_role in StartEpisode, got {ro_err:?}"
    );
    not_found(service.get_episode(amb_ctx.clone(), ro_ep_id).await);

    // Concurrent `start_or_resume_episode` with `EpisodeSelector::Name` + `project_hint` + `active_role`:
    // both callers must succeed (one `New`, one `Resumed`) rather than the second failing `ResourceNotFound`.
    let race_name = "concurrent-name-proj-role".to_owned();
    let req_a = AccountMutation {
        identity: identity(service, amb_ctx, 63).await,
        input: StartEpisode {
            selector: EpisodeSelector::Name(race_name.clone()),
            project_hint: Some(amb_proj.clone()),
            active_role: Some(live_role.clone()),
            expected_project_hint: ExpectedEpisodeProject::Any,
        },
    };
    let req_b = AccountMutation {
        identity: identity(service, amb_ctx, 64).await,
        input: StartEpisode {
            selector: EpisodeSelector::Name(race_name),
            project_hint: Some(amb_proj.clone()),
            active_role: Some(live_role.clone()),
            expected_project_hint: ExpectedEpisodeProject::Any,
        },
    };
    let (res_a, res_b) = tokio::join!(
        service.start_or_resume_episode(amb_ctx.clone(), req_a),
        service.start_or_resume_episode(amb_ctx.clone(), req_b),
    );
    let ep_a = result(
        res_a
            .expect("first concurrent named StartEpisode must succeed")
            .value,
    );
    let ep_b = result(
        res_b
            .expect("second concurrent named StartEpisode must succeed")
            .value,
    );
    assert_eq!(ep_a.id, ep_b.id);
    assert_eq!(ep_b.project_hint.as_ref(), Some(amb_proj));
    assert_eq!(ep_b.active_role.as_ref(), Some(&live_role));

    // `ExpectedEpisodeProject::Unavailable` must reject a session whose `project_hint` is live
    // with `ScopeMismatch` (preventing a space-override clear from clobbering a live project).
    let unavail_err = service
        .update_episode(
            amb_ctx.clone(),
            AccountMutation {
                identity: identity(service, amb_ctx, 65).await,
                input: EpisodeMutation::BindRole(BindEpisodeRole {
                    episode: ep_a.id.clone(),
                    active_role: live_role,
                    project_hint: None,
                    clear_project_hint: true,
                    expected_project_hint: ExpectedEpisodeProject::Unavailable,
                }),
            },
        )
        .await;
    assert!(
        matches!(
            unavail_err,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::ScopeMismatch
        ),
        "ExpectedEpisodeProject::Unavailable must reject a live project with ScopeMismatch, got {unavail_err:?}"
    );

    // `get_episode_by_name` pre-query guard: `InAppProvider` AgentRun, `Shared` AgentRun,
    // and zero-space narrowed callers must uniformly receive `ResourceNotFound` even for
    // an existing named episode (no `get_episode_by_name` name-existence oracle).
    let keys = keyring(fixture).await;
    let provider_svc = ProviderService::new(
        service.clone(),
        keys,
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        Arc::new(NoEgress),
        ProviderConfig::default(),
    )
    .unwrap();
    let live_res_id = ProviderResourceId::from_bytes([0x95; 16]);
    let live_model_id = ModelProfileId::from_bytes([0x95; 16]);
    let c_res = provider_svc
        .create_resource(
            amb_ctx.clone(),
            AccountMutation {
                identity: identity(service, amb_ctx, 66).await,
                input: ProviderResourceSpec {
                    id: live_res_id.clone(),
                    name: "ep-live-provider".into(),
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
            amb_ctx.clone(),
            AccountMutation {
                identity: identity(service, amb_ctx, 67).await,
                input: PutProviderModel {
                    resource: live_res_id.clone(),
                    expected: c_res.value.revision,
                    model: ProviderModelSpec {
                        id: live_model_id.clone(),
                        wire_name: "gpt-test".into(),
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
    let att = provider_svc
        .request_attachment(
            amb_ctx.clone(),
            AccountMutation {
                identity: identity(service, amb_ctx, 68).await,
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([0x95; 16]),
                    expected: None,
                    resource: live_res_id.clone(),
                    resource_consent_epoch: c_res.value.consent_epoch + 1,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: amb_ctx.auth().principal().clone(),
                        space: personal_space.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap()
        .value;
    if att.state != ProviderAttachmentState::Approved {
        provider_svc
            .approve_attachment(
                amb_ctx.clone(),
                AccountMutation {
                    identity: identity(service, amb_ctx, 69).await,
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
    let in_app_personal_run = amb_ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x95; 16]),
            personal_space.clone(),
            ChatAudience::Personal,
            amb_ctx.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(
            notarium_core::auth::InAppProviderScope {
                provider: live_res_id,
                model: live_model_id,
                primary_space: personal_space.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc]),
            },
            std::collections::BTreeMap::from([(
                personal_space.clone(),
                notarium_core::auth::ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
        )
        .unwrap()
        .with_chat_episode(ep_a.id.clone());
    for probe in ["concurrent-name-proj-role", "absent-episode-oracle-probe"] {
        not_found(
            service
                .get_episode_by_name(
                    AccountContext::new(in_app_personal_run.clone(), budget()),
                    probe.into(),
                )
                .await,
        );
    }
    let shared_audience_run = amb_ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0x96; 16]),
            amb_space_history.space_id.clone(),
            ChatAudience::Shared,
            amb_ctx.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(ep_a.id.clone());
    for probe in ["concurrent-name-proj-role", "absent-episode-oracle-probe"] {
        not_found(
            service
                .get_episode_by_name(
                    AccountContext::new(shared_audience_run.clone(), budget()),
                    probe.into(),
                )
                .await,
        );
    }
    let zero_space_auth = EngineAuthContext::for_human(
        VerifiedHuman::attest(
            amb_ctx.auth().principal().clone(),
            amb_ctx.auth().grant().clone(),
            std::collections::BTreeMap::new(),
            false,
        )
        .with_credential(amb_ctx.auth().credential().cloned().unwrap()),
    )
    .mark_spaces_narrowed();
    for probe in ["concurrent-name-proj-role", "absent-episode-oracle-probe"] {
        not_found(
            service
                .get_episode_by_name(
                    AccountContext::new(zero_space_auth.clone(), budget()),
                    probe.into(),
                )
                .await,
        );
    }

    // Narrowed write callers must never assign or rename an episode's global name via
    // `EpisodeMutation::Full` (both colliding hidden names owned by another episode in an
    // inaccessible Space and unused names fail closed uniformly with `ResourceNotFound`).
    let hidden_named = "hidden-other-space-episode".to_owned();
    let _hidden_ep = result(
        service
            .start_or_resume_episode(
                amb_ctx.clone(),
                AccountMutation {
                    identity: identity(service, amb_ctx, 0xA7).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::Name(hidden_named.clone()),
                        project_hint: None,
                        active_role: None,
                        expected_project_hint: ExpectedEpisodeProject::Any,
                    },
                },
            )
            .await
            .expect("seed distinct named episode for collision probe")
            .value,
    );
    let narrowed_write_auth = amb_ctx
        .auth()
        .restrict_to_spaces(&std::collections::BTreeSet::from([amb_space_history
            .space_id
            .clone()]));
    let narrowed_write_ctx = AccountContext::new(narrowed_write_auth, budget());
    for (idx, probe) in [
        hidden_named.as_str(),
        "concurrent-name-proj-role",
        "narrowed-fresh-global-name",
    ]
    .into_iter()
    .enumerate()
    {
        not_found(
            service
                .update_episode(
                    narrowed_write_ctx.clone(),
                    AccountMutation {
                        identity: identity(service, amb_ctx, 0xA8 + idx as u8).await,
                        input: EpisodeMutation::Full(EpisodeUpdate {
                            episode: ep_a.id.clone(),
                            name: Some(probe.into()),
                            active_role: None,
                            project_hint: Some(amb_proj.clone()),
                        }),
                    },
                )
                .await,
        );
    }
}
#[tokio::test]
async fn sqlite_episode_state_and_authority() {
    Box::pin(exercise(false)).await;
}
#[tokio::test]
async fn postgres_episode_state_and_authority() {
    Box::pin(exercise(true)).await;
}
