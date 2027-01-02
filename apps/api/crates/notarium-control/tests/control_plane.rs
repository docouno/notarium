#[allow(dead_code)]
#[path = "support/provider.rs"]
mod provider;
#[allow(dead_code)]
mod support;

use notarium_control::{
    outbound::{NetworkPolicy, OutboundTransport},
    service::{
        AuthenticationMode, ControlPlane, ControlService,
        provider::{ProviderConfig, ProviderService},
    },
};
use notarium_core::{
    auth::*,
    classes::{AbilityKind, DocClass},
    error::{PortError, ValidationReason},
    ids::*,
    model::*,
    ports::{control::*, *},
    receipt::AccountCommandIdentity,
};
use provider::*;
use std::sync::{Arc, atomic::Ordering};
use support::*;

async fn next_identity(
    control: &ControlService,
    ctx: &AccountContext,
    key: u8,
) -> AccountCommandIdentity {
    let owner = ctx.auth().principal();
    let revision = control
        .account(ctx.clone(), owner.clone())
        .await
        .unwrap()
        .revision;
    command(owner, owner, key, revision)
}

async fn project_pages_and_memory(
    fixture: &Fixture,
    control: &ControlService,
    ctx: &AccountContext,
    space: &SpaceId,
) {
    use ProjectVisibility::*;
    use notarium_core::DomainError;

    let project = |id| FolderRef {
        space_id: space.clone(),
        folder_id: FolderId::from_bytes([id; 16]),
    };
    let root = project(80);
    let child = project(81);
    {
        let mut entries = fixture.catalog.project_entries.lock().unwrap();
        entries.insert(
            (space.clone(), root.folder_id.clone()),
            ProjectInfo {
                is_root: true,
                parent_folder_id: None,
                path: String::new(),
                archived: true,
                ..project_info(root.clone(), "Root project", "main")
            },
        );
        entries.insert(
            (space.clone(), child.folder_id.clone()),
            ProjectInfo {
                parent_folder_id: Some(root.folder_id.clone()),
                ..project_info(child.clone(), "Child", "child")
            },
        );
    }

    let wide = AccountContext::new(ctx.auth().restrict_to_space(space).unwrap(), budget());
    let pinned = AccountContext::new(ctx.auth().restrict_to_project(&root).unwrap(), budget());
    let list = |ctx, visibility, token| {
        control.list_projects(ctx, visibility, ControlPageRequest::new(1, token).unwrap())
    };
    let page = list(wide.clone(), IncludeArchived, None).await.unwrap();
    assert_eq!(page.items[0].folder, root);
    let token = page.continuation.unwrap();
    for (actor, visibility) in [
        (wide.clone(), ActiveOnly),
        (pinned.clone(), IncludeArchived),
    ] {
        assert!(matches!(
            list(actor, visibility, Some(token.clone())).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::CursorStale
        ));
    }
    let second = list(wide.clone(), IncludeArchived, Some(token))
        .await
        .unwrap();
    assert_eq!(second.items[0].folder, child);
    assert!(second.continuation.is_none());
    for (visibility, expected) in [(ActiveOnly, &child), (ArchivedOnly, &root)] {
        let page = list(wide.clone(), visibility, None).await.unwrap();
        assert_eq!(&page.items[0].folder, expected);
        assert!(page.continuation.is_none());
    }
    let page = list(pinned.clone(), IncludeArchived, None).await.unwrap();
    assert_eq!(page.items[0].folder, root);
    assert!(page.continuation.is_none());
    assert!(
        list(pinned.clone(), ActiveOnly, None)
            .await
            .unwrap()
            .items
            .is_empty()
    );

    // Archive changes discovery only. A root project and personal memory
    // share a physical parent, but a project pin grants only the former.
    let inspect = |ctx, target| control.inspect_memory_target(ctx, target, "notes".into());
    let user = MemoryTarget::User {
        owner: ctx.auth().principal().clone(),
    };
    let target = MemoryTarget::Project { folder: root };
    let slot = inspect(pinned.clone(), target.clone()).await.unwrap();
    let personal = inspect(wide.clone(), user.clone()).await.unwrap();
    assert_ne!(slot.resolved.note, personal.resolved.note);
    assert!(matches!(
        inspect(pinned.clone(), user).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    assert!(matches!(
        inspect(pinned, MemoryTarget::Project { folder: child }).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    // An ordinary descendant folder within the same project cannot own its slot.
    *fixture.catalog.memory_parent_override.lock().unwrap() = Some(FolderId::from_bytes([82; 16]));
    assert!(matches!(
        inspect(wide, target).await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidState
    ));
}

async fn run_concurrent_load_pool_isolation_and_untainted_metadata(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "control_plane_concurrency").await;
    let keys = keyring(&mut fixture).await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let boot = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: Some("owner@example.test".into()),
                display_name: "Owner".into(),
                password: Some(SecretString::new("concurrency fixture password".into())),
            },
        )
        .await
        .unwrap();
    let owner = boot.account.id.clone();
    let personal_id = boot.account.personal_space.clone().unwrap();
    let token = boot.session.unwrap().token;
    let auth = control
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    let ctx = AccountContext::new(auth, budget());

    let shared = control
        .create_space(
            ctx.clone(),
            AccountMutation {
                identity: next_identity(&control, &ctx, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([11; 16]),
                    kind: SpaceKind::Shared,
                    name: "Team space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;

    let ctx = AccountContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
            .await
            .unwrap(),
        budget(),
    );

    let project = FolderRef {
        space_id: shared.space.id.clone(),
        folder_id: FolderId::from_bytes([12; 16]),
    };
    fixture.catalog.project_entries.lock().unwrap().insert(
        (project.space_id.clone(), project.folder_id.clone()),
        project_info(project.clone(), "Shared project", "project"),
    );

    let shared_note = NoteRef {
        space_id: shared.space.id.clone(),
        note_id: NoteId::from_bytes([13; 16]),
    };
    fixture.catalog.note_entries.lock().unwrap().insert(
        (shared.space.id.clone(), shared_note.note_id.clone()),
        CatalogNote {
            reference: shared_note.clone(),
            lifecycle: Lifecycle::Active,
            facts: ResourceFacts {
                space: shared.space.clone(),
                class: DocClass::UserDoc,
                project: Some(project.folder_id.clone()),
                ancestor_folders: vec![project.folder_id.clone()],
                space_ability: false,
                folder_write_locked: false,
                note: None,
            },
            fixed_memory: false,
        },
    );

    let personal_space = fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get(&personal_id)
        .unwrap()
        .2
        .space
        .clone();
    let personal_note = NoteRef {
        space_id: personal_id.clone(),
        note_id: NoteId::from_bytes([14; 16]),
    };
    fixture.catalog.note_entries.lock().unwrap().insert(
        (personal_id, personal_note.note_id.clone()),
        CatalogNote {
            reference: personal_note,
            lifecycle: Lifecycle::Active,
            facts: ResourceFacts {
                space: personal_space.clone(),
                class: DocClass::UserDoc,
                project: None,
                ancestor_folders: vec![],
                space_ability: false,
                folder_write_locked: false,
                note: None,
            },
            fixed_memory: false,
        },
    );

    let shared_scope = ContextScope::Space(shared.space.id.clone());
    let scope_rev = control
        .context_scope(ctx.clone(), shared_scope.clone())
        .await
        .unwrap()
        .revision;
    control
        .set_context_pin(
            ctx.clone(),
            AccountMutation {
                identity: next_identity(&control, &ctx, 2).await,
                input: SetContextPin {
                    scope: shared_scope,
                    expected: scope_rev,
                    note: shared_note.clone(),
                    pinned: true,
                },
            },
        )
        .await
        .unwrap();

    let ability_note = NoteRef {
        space_id: shared.space.id.clone(),
        note_id: NoteId::from_bytes([16; 16]),
    };
    let ability_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: ability_note.clone(),
        },
        scope: AbilityScope::Space(shared.space.id.clone()),
        revision: RevisionId::from_bytes([1; 16]),
    };
    let skill_note = NoteRef {
        space_id: shared.space.id.clone(),
        note_id: NoteId::from_bytes([19; 16]),
    };
    let skill_ref = AbilityRef {
        identity: AbilityIdentity::Note {
            note: skill_note.clone(),
        },
        scope: AbilityScope::Space(shared.space.id.clone()),
        revision: RevisionId::from_bytes([2; 16]),
    };
    {
        let mut abilities = fixture.catalog.ability_entries.lock().unwrap();
        abilities.push(AbilitySummary {
            reference: ability_ref.clone(),
            kind: AbilityKind::Role,
            name: "shared-role".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![AbilitySkillLink::Slug("shared-skill".into())],
            metadata: None,
        });
        abilities.push(AbilitySummary {
            reference: skill_ref,
            kind: AbilityKind::Skill,
            name: "shared-skill".into(),
            description: None,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
    }
    fixture.catalog.note_entries.lock().unwrap().insert(
        (shared.space.id.clone(), ability_note.note_id.clone()),
        CatalogNote {
            reference: ability_note.clone(),
            lifecycle: Lifecycle::Active,
            facts: ResourceFacts {
                space: shared.space.clone(),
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

    let episode_id = EpisodeId::from_bytes([17; 16]);
    control
        .start_or_resume_episode(
            ctx.clone(),
            AccountMutation {
                identity: next_identity(&control, &ctx, 3).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: episode_id.clone(),
                        name: Some("concurrency-ep".into()),
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();

    let provider = ProviderService::new(
        control.clone(),
        keys,
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        Arc::new(NoEgress),
        ProviderConfig::default(),
    )
    .unwrap();
    let plane = Arc::new(ControlPlane::new(provider));

    // Personal-pinned AgentRun enumerating Shared metadata never taints its branch.
    let agent_auth = ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([18; 16]),
            personal_space.id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    let agent_ctx = AccountContext::new(agent_auth.clone(), budget());
    let spaces_page = plane
        .list_spaces(
            agent_ctx.clone(),
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(spaces_page.items.len(), 3);
    // Each Space contributes one catalog page in this fixture. Either Space can sort first.
    let mut projects = Vec::new();
    let mut continuation = None;
    for _ in &spaces_page.items {
        let page = plane
            .list_projects(
                agent_ctx.clone(),
                ProjectVisibility::ActiveOnly,
                ControlPageRequest::new(20, continuation.take()).unwrap(),
            )
            .await
            .unwrap();
        projects.extend(page.items.into_iter().map(|item| item.folder));
        continuation = page.continuation;
        if continuation.is_none() {
            break;
        }
    }
    assert!(continuation.is_none());
    assert_eq!(projects.as_slice(), std::slice::from_ref(&project));
    assert!(
        plane
            .list_ability_mutes(agent_ctx.clone())
            .await
            .unwrap()
            .is_empty()
    );

    // InAppProvider and ProposalHumanAccess::ReadOnly contexts must be rejected from
    // `revalidate_chat_viewer` and from non-agent `fence_canonical_effect` calls.
    use notarium_core::DomainError;
    use std::collections::{BTreeMap, BTreeSet};
    let mut consented = BTreeMap::new();
    for (sid, grant) in ctx.auth().spaces() {
        if ctx.auth().instance_space() != Some(sid) {
            consented.insert(
                sid.clone(),
                ProviderSpaceGrant {
                    read_classes: grant.read_classes.clone(),
                    project_root: None,
                },
            );
        }
    }
    let iap_scope = InAppProviderScope {
        provider: ProviderResourceId::from_bytes([0xC1; 16]),
        model: ModelProfileId::from_bytes([0xC2; 16]),
        primary_space: personal_space.id.clone(),
        primary_project: None,
        primary_classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
    };
    assert!(matches!(
        ctx.auth()
            .for_in_app_provider(iap_scope.clone(), consented.clone()),
        Err(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == notarium_core::error::ValidationReason::InvalidAuthority
    ));
    let iap_auth = ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xC0; 16]),
            personal_space.id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap()
        .for_in_app_provider(iap_scope, consented)
        .unwrap();
    let iap_ctx = AccountContext::new(iap_auth.clone(), budget());
    let proposal_ro_auth = EngineAuthContext::for_proposal_human(
        ctx.auth(),
        VerifiedHuman::attest(
            ctx.auth().principal().clone(),
            ctx.auth().grant().clone(),
            ctx.auth().spaces().clone(),
            false,
        )
        .with_human_management(true)
        .with_credential(ctx.auth().credential().cloned().expect("credential")),
        ProposalHumanAccess::ReadOnly,
    )
    .unwrap();
    let proposal_ro_ctx = AccountContext::new(proposal_ro_auth.clone(), budget());

    assert!(matches!(
        plane.revalidate_chat_viewer(iap_ctx).await,
        Err(PortError::Domain(DomainError::AuthenticationFailed))
    ));
    assert!(matches!(
        plane.revalidate_chat_viewer(proposal_ro_ctx).await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    let effect_scope = HistoryScope {
        space_id: personal_space.id.clone(),
        incarnation: HistoryIncarnation::from_bytes([0xC9; 16]),
    };
    let claim_run_auth = ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xC3; 16]),
            personal_space.id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    for effect in [
        CanonicalEffect::ExternalCorpusWrite,
        CanonicalEffect::ChatStop,
        CanonicalEffect::ChatInput,
        CanonicalEffect::ChatInputWithSpaces(vec![personal_space.id.clone()]),
        CanonicalEffect::ChatRedaction,
    ] {
        let iap_space =
            SpaceContext::new(iap_auth.clone(), effect_scope.clone(), budget()).unwrap();
        assert!(
            matches!(
                plane
                    .fence_canonical_effect(iap_auth.clone(), iap_space, effect.clone())
                    .await,
                Err(PortError::Domain(DomainError::AccessDenied))
            ),
            "fence_canonical_effect({effect:?}) must reject InAppProvider"
        );
        let ro_space =
            SpaceContext::new(proposal_ro_auth.clone(), effect_scope.clone(), budget()).unwrap();
        assert!(
            matches!(
                plane
                    .fence_canonical_effect(proposal_ro_auth.clone(), ro_space, effect.clone())
                    .await,
                Err(PortError::Domain(DomainError::AccessDenied))
            ),
            "fence_canonical_effect({effect:?}) must reject ProposalRead"
        );
    }
    let claim_space =
        SpaceContext::new(claim_run_auth.clone(), effect_scope.clone(), budget()).unwrap();
    // Positive control: interactive human initiating ChatClaim for an unbound AgentRun succeeds.
    plane
        .fence_canonical_effect(
            ctx.auth().clone(),
            claim_space.clone(),
            CanonicalEffect::ChatClaim,
        )
        .await
        .expect("interactive human must be allowed to fence ChatClaim for unbound AgentRun");
    // Binding the SAME AgentRun to an InAppProvider must be rejected for ChatClaim even with a
    // valid interactive human initiator.
    let provider_bound_claim_auth = claim_run_auth
        .for_in_app_provider(
            InAppProviderScope {
                provider: ProviderResourceId::from_bytes([0xC5; 16]),
                model: ModelProfileId::from_bytes([0xC6; 16]),
                primary_space: personal_space.id.clone(),
                primary_project: None,
                primary_classes: BTreeSet::from([DocClass::UserDoc]),
            },
            BTreeMap::from([(
                personal_space.id.clone(),
                ProviderSpaceGrant {
                    read_classes: BTreeSet::from([DocClass::UserDoc]),
                    project_root: None,
                },
            )]),
        )
        .unwrap();
    let provider_bound_claim_space =
        SpaceContext::new(provider_bound_claim_auth.clone(), effect_scope, budget()).unwrap();
    assert!(matches!(
        plane
            .fence_canonical_effect(
                ctx.auth().clone(),
                provider_bound_claim_space.clone(),
                CanonicalEffect::ChatClaim,
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    // Asymmetric InAppProvider pairing between authority and ctx on AgentRuntimeWrite must fail closed.
    assert!(matches!(
        plane
            .fence_canonical_effect(
                claim_run_auth.clone(),
                provider_bound_claim_space,
                CanonicalEffect::AgentRuntimeWrite,
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        plane
            .fence_canonical_effect(
                provider_bound_claim_auth,
                claim_space.clone(),
                CanonicalEffect::AgentRuntimeWrite,
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        plane
            .fence_canonical_effect(iap_auth, claim_space.clone(), CanonicalEffect::ChatClaim)
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        plane
            .fence_canonical_effect(proposal_ro_auth, claim_space, CanonicalEffect::ChatClaim)
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    let boot_ctx = plane
        .bootstrap_context(
            agent_ctx,
            episode_id.clone(),
            Some(shared.space.id.clone()),
            ControlPageRequest::new(20, None).unwrap(),
        )
        .await
        .unwrap();
    assert!(boot_ctx.selection.pinned.contains(&shared_note));
    assert!(
        !agent_auth.taint().is_tainted(),
        "metadata visibility checks must never taint an AgentRun branch"
    );
    let personal_facts = ResourceFacts {
        space: personal_space.clone(),
        class: DocClass::UserDoc,
        project: None,
        ancestor_folders: vec![],
        space_ability: false,
        folder_write_locked: false,
        note: None,
    };
    agent_auth
        .authorize_direct_write(&personal_facts, &personal_facts)
        .unwrap();

    // 50 concurrent read/auth operations + 12 concurrent writes through ControlPlane complete without starvation.
    let mut set = tokio::task::JoinSet::new();
    let token_str = token.expose().to_owned();
    for i in 0..50usize {
        let plane = plane.clone();
        let ctx = ctx.clone();
        let token_str = token_str.clone();
        let episode_id = episode_id.clone();
        set.spawn(async move {
            match i % 5 {
                0 => {
                    plane
                        .resolve_auth(evidence(AuthEvidenceKind::Session, &token_str))
                        .await?;
                }
                1 => {
                    plane.whoami(ctx).await?;
                }
                2 => {
                    plane
                        .list_spaces(ctx, ControlPageRequest::new(20, None).unwrap())
                        .await?;
                }
                3 => {
                    plane.list_ability_mutes(ctx).await?;
                }
                _ => {
                    plane
                        .bootstrap_context(
                            ctx,
                            episode_id,
                            None,
                            ControlPageRequest::new(20, None).unwrap(),
                        )
                        .await?;
                }
            }
            Ok::<_, PortError>(())
        });
    }
    for i in 0..12u8 {
        let plane = plane.clone();
        let control = control.clone();
        let ctx = ctx.clone();
        let episode_id = episode_id.clone();
        set.spawn(async move {
            if i < 2 {
                let owner = ctx.auth().principal().clone();
                plane
                    .start_or_resume_episode(
                        ctx,
                        AccountMutation {
                            identity: command(&owner, &owner, 90 + i, ControlRevision::ZERO),
                            input: StartEpisode {
                                selector: EpisodeSelector::Id(episode_id),
                                project_hint: None,
                                active_role: None,
                                expected_project_hint: Default::default(),
                            },
                        },
                    )
                    .await?;
            } else if i < 7 {
                plane
                    .record_mcp_dedup(
                        ctx.clone(),
                        McpDedupRecord {
                            key: McpDedupKey {
                                actor: ctx.auth().grant().to_string(),
                                request_key: CommandKey::from_bytes([100 + i; 16]),
                                request_hash: ContentDigest::from_bytes([100 + i; 32]),
                                operation: "create_note".into(),
                                caller: None,
                            },
                            safe_result: r#"{"kind":"invocation","plan":true}"#.into(),
                            effect: AgentEffect::Write,
                            ttl_ms: 60_000,
                            tentative: false,
                        },
                    )
                    .await?;
            } else {
                let call_id = RequestId::from_bytes([150 + i; 16]);
                control
                    .begin_agent_call(
                        ctx,
                        BeginAgentCall {
                            call: call_id.clone(),
                            request: call_id.clone(),
                            episode: Some(episode_id),
                            operation: AgentOperation::Search,
                            transport: AgentTransport::Mcp,
                            effect: AgentEffect::Read,
                            input_bytes: 64,
                        },
                    )
                    .await?;
                control
                    .finish_agent_call(
                        MaintenanceContext {
                            authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                            budget: budget(),
                        },
                        FinishAgentCall {
                            call: call_id,
                            outcome: AgentOutcome::Succeeded,
                            failure: None,
                            output_bytes: 128,
                            detail: None,
                        },
                    )
                    .await?;
            }
            Ok::<_, PortError>(())
        });
    }
    while let Some(res) = set.join_next().await {
        res.unwrap().unwrap();
    }

    let hit = plane
        .lookup_mcp_dedup(
            ctx.clone(),
            McpDedupKey {
                actor: ctx.auth().grant().to_string(),
                request_key: CommandKey::from_bytes([102; 16]),
                request_hash: ContentDigest::from_bytes([102; 32]),
                operation: "create_note".into(),
                caller: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        hit,
        Some(McpDedupHit {
            operation: "create_note".into(),
            safe_result: r#"{"kind":"invocation","plan":true}"#.into(),
            effect: AgentEffect::Write,
            replayed: true,
        })
    );

    // TrustedNone concurrent read-only auth resolution.
    let trusted = fixture
        .service(AuthenticationMode::TrustedNone {
            owner: owner.clone(),
        })
        .await
        .unwrap();
    let mut trusted_tasks = tokio::task::JoinSet::new();
    for _ in 0..20 {
        let trusted = trusted.clone();
        trusted_tasks.spawn(async move {
            trusted
                .trusted_none(
                    PerimeterAttestation::attest_checked().with_human_management(),
                    budget(),
                )
                .await
        });
    }
    while let Some(res) = trusted_tasks.join_next().await {
        let auth = res.unwrap().unwrap();
        assert_eq!(auth.principal(), &owner);
        assert!(auth.human_management());
        assert!(!auth.has_cap(Cap::AbilityWrite));
    }

    // 20 concurrent slow catalog reads (> 16 read-pool slots) release ReadTransaction before entering
    // the catalog and never starve concurrent writers.
    fixture
        .catalog
        .abilities_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let mut reader_handles = Vec::with_capacity(20);
    for _ in 0..20 {
        let svc = control.clone();
        let rctx = ctx.clone();
        let proj = project.clone();
        let role_id = ability_ref.identity.clone();
        reader_handles.push(tokio::spawn(async move {
            svc.schedule_ability_candidate(
                rctx,
                ScheduleAbilitySelection {
                    space: proj.space_id.clone(),
                    project: Some(proj),
                    role: role_id,
                },
            )
            .await
        }));
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        fixture.catalog.abilities_gate.entered.acquire_many(20),
    )
    .await
    .expect("all 20 readers must enter catalog without holding 16-slot ReadTransaction")
    .unwrap()
    .forget();

    control
        .begin_agent_call(
            ctx.clone(),
            BeginAgentCall {
                call: RequestId::from_bytes([80; 16]),
                request: RequestId::from_bytes([81; 16]),
                episode: Some(episode_id),
                operation: AgentOperation::Search,
                transport: AgentTransport::Mcp,
                effect: AgentEffect::Read,
                input_bytes: 32,
            },
        )
        .await
        .expect("writer must not starve behind 20 slow catalog reads");

    fixture
        .catalog
        .abilities_gate
        .enabled
        .store(false, Ordering::SeqCst);
    fixture.catalog.abilities_gate.release.add_permits(20);
    for handle in reader_handles {
        let candidate = handle.await.unwrap().unwrap();
        assert_eq!(candidate.approved_skills.len(), 1);
    }

    // 10-way concurrent identical client-ID inserts succeed idempotently on both backends.
    let race_call = RequestId::from_bytes([85; 16]);
    let race_retrieval = RequestId::from_bytes([86; 16]);
    let mut race_tasks = Vec::new();
    for _ in 0..10 {
        let svc = control.clone();
        let c = ctx.clone();
        let call_id = race_call.clone();
        race_tasks.push(tokio::spawn(async move {
            svc.begin_agent_call(
                c,
                BeginAgentCall {
                    call: call_id,
                    request: RequestId::from_bytes([87; 16]),
                    episode: None,
                    operation: AgentOperation::Read,
                    transport: AgentTransport::Mcp,
                    effect: AgentEffect::Read,
                    input_bytes: 16,
                },
            )
            .await
        }));
        let svc = control.clone();
        let c = ctx.clone();
        let ret_id = race_retrieval.clone();
        race_tasks.push(tokio::spawn(async move {
            svc.record_agent_retrieval(
                c,
                AgentRetrieval {
                    id: ret_id,
                    call: None,
                    kind: RetrievalKind::FullText,
                    hits: vec![],
                    result_count: 0,
                    top_score: None,
                },
            )
            .await
        }));
        let svc = control.clone();
        let c = ctx.clone();
        race_tasks.push(tokio::spawn(async move {
            let actor = c.auth().grant().to_string();
            svc.record_mcp_dedup(
                c,
                McpDedupRecord {
                    key: McpDedupKey {
                        actor,
                        request_key: CommandKey::from_bytes([88; 16]),
                        request_hash: ContentDigest::from_bytes([89; 32]),
                        operation: "create_note".into(),
                        caller: None,
                    },
                    safe_result: r#"{"kind":"invocation","plan":true}"#.into(),
                    effect: AgentEffect::Write,
                    ttl_ms: 60_000,
                    tentative: false,
                },
            )
            .await
            .map(|_| ())
        }));
    }
    for task in race_tasks {
        task.await.unwrap().expect(
            "concurrent identical client-ID inserts must be idempotent without transaction abort",
        );
    }

    let proposal_reader = plane
        .revalidate_proposal_human(ctx.clone(), ProposalHumanAccess::ReadOnly)
        .await
        .unwrap();
    proposal_reader.authorize_proposal_read().unwrap();
    assert!(
        plane
            .revalidate_auth(AccountContext::new(proposal_reader, budget()))
            .await
            .is_err()
    );

    // Tainted caller on `lookup_mcp_dedup` MUST fail with `CrossSpaceTainted` BEFORE
    // promoting a sibling call's `tentative` row to `shared`, so the original owner call
    // can still abort its tentative plan cleanly.
    let taint_dedup_key = CommandKey::from_bytes([0xC8; 16]);
    let owner_call_id = RequestId::from_bytes([0xC9; 16]);
    let taint_run_id = AgentRunId::from_bytes([0xCA; 16]);
    let dedup_actor = taint_run_id.to_string();
    let clean_run_auth = ctx
        .auth()
        .for_agent_run(
            taint_run_id.clone(),
            personal_space.id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    plane
        .record_mcp_dedup(
            AccountContext::new(clean_run_auth.clone(), budget()),
            McpDedupRecord {
                key: McpDedupKey {
                    actor: dedup_actor.clone(),
                    request_key: taint_dedup_key.clone(),
                    request_hash: ContentDigest::from_bytes([0xC8; 32]),
                    operation: "edit_note".into(),
                    caller: Some(owner_call_id.clone()),
                },
                safe_result: r#"{"kind":"invocation","plan":true}"#.into(),
                effect: AgentEffect::Write,
                ttl_ms: 60_000,
                tentative: true,
            },
        )
        .await
        .unwrap();
    let tainted_lookup_auth = ctx
        .auth()
        .for_agent_run(
            taint_run_id,
            personal_space.id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    tainted_lookup_auth.taint().mark_external_read();
    let tainted_lookup = plane
        .lookup_mcp_dedup(
            AccountContext::new(tainted_lookup_auth, budget()),
            McpDedupKey {
                actor: dedup_actor.clone(),
                request_key: taint_dedup_key.clone(),
                request_hash: ContentDigest::from_bytes([0xC8; 32]),
                operation: "edit_note".into(),
                caller: Some(RequestId::from_bytes([0xCB; 16])),
            },
        )
        .await;
    assert!(
        matches!(
            tainted_lookup,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ),
        "tainted lookup_mcp_dedup must fail CrossSpaceTainted without promoting tentative row, got {tainted_lookup:?}"
    );
    // Because the tainted lookup did NOT promote `tentative -> shared`, aborting by
    // `owner_call_id` MUST delete the tentative row completely.
    plane
        .abort_tentative_mcp_dedup(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                budget: budget(),
            },
            owner.clone(),
            dedup_actor.clone(),
            vec![taint_dedup_key.clone()],
            owner_call_id,
        )
        .await
        .unwrap();
    assert!(
        plane
            .lookup_mcp_dedup(
                AccountContext::new(clean_run_auth, budget()),
                McpDedupKey {
                    actor: dedup_actor,
                    request_key: taint_dedup_key,
                    request_hash: ContentDigest::from_bytes([0xC8; 32]),
                    operation: "edit_note".into(),
                    caller: None,
                },
            )
            .await
            .unwrap()
            .is_none(),
        "tentative row must remain abortable (not promoted to shared) after rejected tainted lookup"
    );
    // `ControlService::memory_authority` ordering parity with `authorize_space_write`:
    // Narrow `shared.space.id`'s `project_root` to `project` while probing `other_project`
    // so the `project_root` mismatch check is genuinely active behind `authorize_space_write`.
    // 1. Tainted foreign-pinned run targeting `other_project` -> `CrossSpaceTainted`
    //    (before `SpaceReadOnly` and before `project_root` mismatch).
    // 2. Untainted foreign-pinned run targeting `other_project` -> `SpaceReadOnly`
    //    (before `project_root` mismatch).
    // 3. Untainted project-pinned member targeting `other_project` on an `Archived` Space
    //    -> `SpaceReadOnly` (not `ResourceNotFound`).
    let other_project = FolderRef {
        space_id: shared.space.id.clone(),
        folder_id: FolderId::from_bytes([19; 16]),
    };
    let mut shared_pinned_spaces = ctx.auth().spaces().clone();
    shared_pinned_spaces
        .get_mut(&shared.space.id)
        .expect("shared Space grant")
        .project_root = Some(project.folder_id.clone());
    let tainted_foreign_mem_auth = ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xCC; 16]),
            personal_space.id.clone(),
            ChatAudience::Personal,
            shared_pinned_spaces.clone(),
        )
        .unwrap();
    tainted_foreign_mem_auth.taint().mark_external_read();
    let tainted_mem_err = plane
        .inspect_memory_target(
            AccountContext::new(tainted_foreign_mem_auth, budget()),
            MemoryTarget::Project {
                folder: other_project.clone(),
            },
            "notes".into(),
        )
        .await;
    assert!(
        matches!(
            tainted_mem_err,
            Err(PortError::Domain(DomainError::CrossSpaceTainted))
        ),
        "tainted foreign-pinned inspect_memory_target must fail CrossSpaceTainted before SpaceReadOnly/project_root, got {tainted_mem_err:?}"
    );
    let untainted_foreign_mem_auth = ctx
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([0xCD; 16]),
            personal_space.id.clone(),
            ChatAudience::Personal,
            shared_pinned_spaces,
        )
        .unwrap();
    let untainted_foreign_mem_err = plane
        .inspect_memory_target(
            AccountContext::new(untainted_foreign_mem_auth, budget()),
            MemoryTarget::Project {
                folder: other_project.clone(),
            },
            "notes".into(),
        )
        .await;
    assert!(
        matches!(
            untainted_foreign_mem_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "untainted foreign-pinned inspect_memory_target must fail SpaceReadOnly before project_root, got {untainted_foreign_mem_err:?}"
    );
    {
        let mut entries = fixture.catalog.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(&shared.space.id) {
            entry.2.space.lifecycle = SpaceLifecycle::Archived;
        }
    }
    let archived_pinned_ctx =
        AccountContext::new(ctx.auth().restrict_to_project(&project).unwrap(), budget());
    let archived_mem_err = plane
        .inspect_memory_target(
            archived_pinned_ctx,
            MemoryTarget::Project {
                folder: other_project,
            },
            "notes".into(),
        )
        .await;
    assert!(
        matches!(
            archived_mem_err,
            Err(PortError::Domain(DomainError::SpaceReadOnly))
        ),
        "inspect_memory_target on Archived Space must fail SpaceReadOnly before project_root, got {archived_mem_err:?}"
    );

    project_pages_and_memory(&fixture, &control, &ctx, &personal_space.id).await;
    control
        .logout(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    for access in [ProposalHumanAccess::ReadOnly, ProposalHumanAccess::Write] {
        let error = plane
            .revalidate_proposal_human(ctx.clone(), access)
            .await
            .unwrap_err();
        assert_eq!(error.code(), "authentication_failed");
    }

    drop(trusted);
    drop(plane);
    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_concurrent_load_pool_isolation_and_untainted_metadata() {
    run_concurrent_load_pool_isolation_and_untainted_metadata(false).await;
}
#[tokio::test]
async fn postgres_concurrent_load_pool_isolation_and_untainted_metadata() {
    run_concurrent_load_pool_isolation_and_untainted_metadata(true).await;
}
