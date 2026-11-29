#[allow(dead_code)]
mod support;
use notarium_control::service::{AuthenticationMode, ControlService};
use notarium_core::{
    DomainError,
    auth::*,
    classes::AbilityKind,
    error::{PortError, ValidationReason},
    ids::*,
    model::*,
    ports::{control::*, *},
    receipt::AccountCommandIdentity,
};
use std::{collections::BTreeSet, sync::atomic::Ordering};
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
        ProjectInfo {
            project_slug: "project".into(),
            folder: project.clone(),
            name: "Project".into(),
        },
    );
    let request = AccountMutation {
        identity: identity(&service, &ctx, 1).await,
        input: StartEpisode {
            selector: EpisodeSelector::New {
                requested: EpisodeId::parse("ses_A0b1C2d3E4_-").unwrap(),
                name: Some("working".into()),
            },
            project_hint: Some(project.clone()),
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

    // An owned episode does not broaden a narrowed credential's read authority.
    let mut zero_read_grants = auth.spaces().clone();
    zero_read_grants.get_mut(&personal).unwrap().read_classes = BTreeSet::new();
    let zero_read = auth
        .for_agent_run(
            AgentRunId::from_bytes([8; 16]),
            personal.clone(),
            ChatAudience::Personal,
            zero_read_grants,
        )
        .unwrap();
    assert!(matches!(
        service
            .get_episode(
                AccountContext::new(zero_read, budget()),
                original.id.clone()
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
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
        ProjectInfo {
            project_slug: "amb-proj".into(),
            folder: amb_proj.clone(),
            name: "Ambiguous Project".into(),
        },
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
    not_found(
        service
            .get_episode_by_name(personal_only_ctx.clone(), "shared-only-name".into())
            .await,
    );
    not_found(
        service
            .start_or_resume_episode(
                personal_only_ctx.clone(),
                AccountMutation {
                    identity: identity(&service, &amb_ctx, 47).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::Name("shared-only-name".into()),
                        project_hint: None,
                    },
                },
            )
            .await,
    );
    not_found(
        service
            .start_or_resume_episode(
                personal_only_ctx,
                AccountMutation {
                    identity: identity(&service, &amb_ctx, 48).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::New {
                            requested: EpisodeId::parse("ses_AmbPers00001").unwrap(),
                            name: Some("shared-only-name".into()),
                        },
                        project_hint: None,
                    },
                },
            )
            .await,
    );

    Box::pin(exercise_shared_isolation_and_revoked_space(
        &service,
        &amb_ctx,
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
    service: &ControlService,
    amb_ctx: &AccountContext,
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
}
#[tokio::test]
async fn sqlite_episode_state_and_authority() {
    Box::pin(exercise(false)).await;
}
#[tokio::test]
async fn postgres_episode_state_and_authority() {
    Box::pin(exercise(true)).await;
}
