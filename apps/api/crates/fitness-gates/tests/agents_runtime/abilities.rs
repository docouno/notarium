use super::{
    runtime_ability_cases::{approve_disclosure, identity, loopback_provider},
    *,
};
use notarium_agents::mcp::runtime_abilities;
use notarium_canonical::CreateFolderSpec;
use notarium_core::{
    auth::{ChatAudience, SpaceKind, SpaceRole},
    classes::{DocClass, ProviderMessage},
    error::ValidationReason,
    model::{FolderRef, NoteRef},
    ports::{
        AbilityIdentity, AbilityScope, AccountMutation, ClaimSchedule, CreateSchedule, CreateSpace,
        MembershipChange, NewAccount, PreferenceModelKind, ProviderAttachmentTarget,
        ScheduleAbilitySelection, ScheduleClaim, ScheduleDefinition, SelectProvider,
    },
    value::Timestamp,
};
use tokio::net::TcpListener;

/// Verifies plain `.abilities/*.md` (`DocClass::Skill`) across all four scopes
/// (`System`, `Instance`, `Space`, `Project`), precedence (`Project > Space >
/// Instance > System`), many-to-many `Role -> [Skill]` attachment with
/// directional `can_attach`, `ability_mutes`, `budgetTokens` skill omission,
/// and deletion/system-protection rules.
pub(super) async fn overrides_and_promotion(fixture: &RuntimeFixture) {
    let shared = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: identity(fixture, &fixture.human, 180).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([180; 16]),
                    kind: SpaceKind::Shared,
                    name: "Abilities Scope Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let storage = fixture
        .canonical
        .read_space(&shared.history.space_id)
        .await
        .unwrap();
    let human = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let project = FolderRef {
        space_id: shared.history.space_id.clone(),
        folder_id: FolderId::from_bytes([181; 16]),
    };
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared.history.clone(),
            active_epoch: storage.active_epoch,
            folder_id: project.folder_id.clone(),
            parent: None,
            slug: "alpha".into(),
            display_name: "Alpha".into(),
            is_project: true,
            project_slug: Some("alpha".into()),
            actor: human.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let project_handle = format!("{}/alpha", shared.slug);

    // 1. Create a shared Instance skill and verify many-to-many attachment across two roles.
    let inst_skill = call(
        fixture,
        &human,
        181,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "engineering-culture",
            "description": "Shared culture across spaces",
            "instructions": "Verify invariants with tests before shipping.",
            "scope": { "kind": "instance" }
        }),
    )
    .await
    .unwrap();
    assert_eq!(inst_skill.structured_content["scope"]["kind"], "instance");
    let inst_skill_ref = inst_skill.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();

    let space_role = call(
        fixture,
        &human,
        182,
        "create_ability",
        json!({
            "kind": "role",
            "name": "rust-dev",
            "description": "Rust engineer",
            "instructions": "Write safe idiomatic Rust.",
            "scope": { "kind": "space", "space": shared.slug },
            "skills": [inst_skill_ref.clone(), "system:research-evidence"]
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        space_role.structured_content["skills"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let project_role = call(
        fixture,
        &human,
        183,
        "create_ability",
        json!({
            "kind": "role",
            "name": "python-dev",
            "description": "Python engineer",
            "instructions": "Write typed Python.",
            "scope": { "kind": "project", "project": project_handle },
            "skills": [inst_skill_ref.clone()]
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        project_role.structured_content["skills"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Both roles activate the shared Instance skill.
    let rust_act = call(
        fixture,
        &human,
        184,
        "use_role",
        json!({ "role": "rust-dev", "space": shared.slug }),
    )
    .await
    .unwrap();
    assert_eq!(
        rust_act.structured_content["skills"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let py_act = call(
        fixture,
        &human,
        185,
        "use_role",
        json!({ "role": "python-dev", "project": project_handle }),
    )
    .await
    .unwrap();
    assert_eq!(
        py_act.structured_content["skills"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        py_act.structured_content["skills"][0]["name"],
        "engineering-culture"
    );

    // 2. Directional `can_attach`: Instance role cannot attach Space/Project skill;
    //    Space role cannot attach Project skill; Skill cannot attach skills.
    let proj_skill = call(
        fixture,
        &human,
        186,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "alpha-only-skill",
            "description": "Local to alpha",
            "instructions": "Alpha secret recipe.",
            "scope": { "kind": "project", "project": project_handle }
        }),
    )
    .await
    .unwrap();
    let proj_skill_ref = proj_skill.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(matches!(
        call(
            fixture,
            &human,
            187,
            "create_ability",
            json!({
                "kind": "role",
                "name": "bad-instance-role",
                "instructions": "Must fail",
                "scope": { "kind": "instance" },
                "skills": [proj_skill_ref.clone()]
            })
        )
        .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::ScopeMismatch
    ));
    assert!(matches!(
        call(
            fixture,
            &human,
            188,
            "create_ability",
            json!({
                "kind": "role",
                "name": "bad-space-role",
                "instructions": "Must fail",
                "scope": { "kind": "space", "space": shared.slug },
                "skills": [proj_skill_ref.clone()]
            })
        )
        .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::ScopeMismatch
    ));
    assert!(matches!(
        call(
            fixture,
            &human,
            189,
            "create_ability",
            json!({
                "kind": "skill",
                "name": "nested-skill",
                "instructions": "Must fail",
                "scope": { "kind": "space", "space": shared.slug },
                "skills": [inst_skill_ref.clone()]
            })
        )
        .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidQuery
    ));

    // 3. Precedence: Project > Space > Instance.
    call(
        fixture,
        &human,
        190,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "layered-guide",
            "instructions": "INSTANCE_LAYER_BODY",
            "scope": { "kind": "instance" }
        }),
    )
    .await
    .unwrap();
    let space_layer = call(
        fixture,
        &human,
        191,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "layered-guide",
            "instructions": "SPACE_LAYER_BODY",
            "scope": { "kind": "space", "space": shared.slug }
        }),
    )
    .await
    .unwrap();
    let proj_layer = call(
        fixture,
        &human,
        192,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "layered-guide",
            "instructions": "PROJECT_LAYER_BODY",
            "scope": { "kind": "project", "project": project_handle }
        }),
    )
    .await
    .unwrap();
    let at_project = call(
        fixture,
        &human,
        193,
        "use_skill",
        json!({ "skill": "layered-guide", "project": project_handle }),
    )
    .await
    .unwrap();
    assert!(
        at_project.structured_content["instructions"]
            .as_str()
            .unwrap()
            .contains("PROJECT_LAYER_BODY")
    );
    let at_space = call(
        fixture,
        &human,
        194,
        "use_skill",
        json!({ "skill": "layered-guide", "space": shared.slug }),
    )
    .await
    .unwrap();
    assert!(
        at_space.structured_content["instructions"]
            .as_str()
            .unwrap()
            .contains("SPACE_LAYER_BODY")
    );
    let personal_slug = fixture
        .control
        .list_spaces(human.clone(), ControlPageRequest::new(50, None).unwrap())
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|s| s.space.kind == SpaceKind::Personal)
        .unwrap()
        .slug;
    let at_personal = call(
        fixture,
        &human,
        195,
        "use_skill",
        json!({ "skill": "layered-guide", "space": personal_slug }),
    )
    .await
    .unwrap();
    assert!(
        at_personal.structured_content["instructions"]
            .as_str()
            .unwrap()
            .contains("INSTANCE_LAYER_BODY")
    );

    // 4. Mute / unmute via edit_ability hides in runtime, preserves in authoring,
    //    and falls through precedence to the next unmuted layer.
    call(
        fixture,
        &human,
        196,
        "edit_ability",
        json!({ "ref": proj_layer.structured_content["ref"], "muted": true }),
    )
    .await
    .unwrap();
    let after_mute = call(
        fixture,
        &human,
        197,
        "use_skill",
        json!({ "skill": "layered-guide", "project": project_handle }),
    )
    .await
    .unwrap();
    assert!(
        after_mute.structured_content["instructions"]
            .as_str()
            .unwrap()
            .contains("SPACE_LAYER_BODY"),
        "muting Project layer must fall through to Space layer"
    );
    let authoring_list = call(
        fixture,
        &human,
        198,
        "list_abilities",
        json!({ "view": "authoring", "q": "layered-guide", "project": project_handle }),
    )
    .await
    .unwrap();
    assert_eq!(
        authoring_list.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    call(
        fixture,
        &human,
        199,
        "edit_ability",
        json!({ "ref": proj_layer.structured_content["ref"], "muted": false }),
    )
    .await
    .unwrap();

    // 5. System abilities can be muted/unmuted, but cannot be edited or deleted.
    assert!(matches!(
        call(
            fixture,
            &human,
            200,
            "edit_ability",
            json!({ "ref": "system:research", "instructions": "tamper" })
        )
        .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));
    assert!(matches!(
        call(
            fixture,
            &human,
            201,
            "delete_ability",
            json!({ "ref": "system:research" })
        )
        .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));
    let muted_sys = call(
        fixture,
        &human,
        202,
        "edit_ability",
        json!({ "ref": "system:grooming", "muted": true }),
    )
    .await
    .unwrap();
    assert_eq!(muted_sys.structured_content["muted"], true);
    assert!(matches!(
        call(
            fixture,
            &human,
            203,
            "use_role",
            json!({ "role": "grooming" })
        )
        .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    call(
        fixture,
        &human,
        204,
        "edit_ability",
        json!({ "ref": "system:grooming", "muted": false }),
    )
    .await
    .unwrap();

    // 6. Budget omission: an oversized attached skill lands in `omittedSkills`.
    let big_body = "Detailed checklist item. ".repeat(120);
    let big_skill = call(
        fixture,
        &human,
        205,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "big-checklist",
            "description": "Large skill",
            "instructions": big_body,
            "scope": { "kind": "space", "space": shared.slug }
        }),
    )
    .await
    .unwrap();
    call(
        fixture,
        &human,
        206,
        "create_ability",
        json!({
            "kind": "role",
            "name": "compact-role",
            "instructions": "Short role prompt.",
            "scope": { "kind": "space", "space": shared.slug },
            "skills": [big_skill.structured_content["ref"]]
        }),
    )
    .await
    .unwrap();
    let tight = call(
        fixture,
        &human,
        207,
        "use_role",
        json!({ "role": "compact-role", "space": shared.slug, "budgetTokens": 120 }),
    )
    .await
    .unwrap();
    assert!(
        tight.structured_content["skills"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        tight.structured_content["omittedSkills"][0]["name"],
        "big-checklist"
    );

    // 7. Deleting a Space-layer ability note removes it from runtime discovery.
    let del = call(
        fixture,
        &human,
        208,
        "delete_ability",
        json!({ "ref": space_layer.structured_content["ref"] }),
    )
    .await
    .unwrap();
    assert_eq!(del.structured_content["deleted"], true);
}

async fn instance_space_taint_admin_and_keeper(pg: bool) {
    let mut fixture = RuntimeFixture::open_named(pg, "instance_space_abilities").await;
    let admin = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    let shared = fixture
        .control
        .create_space(
            admin.clone(),
            AccountMutation {
                identity: identity(&fixture, &admin, 1).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([190; 16]),
                    kind: SpaceKind::Shared,
                    name: "Team Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;

    // Create a non-admin member with AbilityWrite who is Editor in Team Space.
    let created_bob = fixture
        .control
        .create_account(
            admin.clone(),
            AccountMutation {
                identity: identity(&fixture, &admin, 2).await,
                input: NewAccount {
                    username: "bob".into(),
                    email: None,
                    display_name: "Bob".into(),
                },
            },
        )
        .await
        .unwrap();
    let bob_id = created_bob.value.id.clone();
    let bob_token =
        notarium_control::auth::token::mint(notarium_control::auth::token::TokenKind::Session)
            .unwrap();
    fixture
        .storage
        .observer
        .seed_session(
            &bob_id,
            &AuthSessionId::from_bytes([191; 16]),
            &bob_token,
            fixture
                .storage
                .clock
                .0
                .load(std::sync::atomic::Ordering::SeqCst),
        )
        .await;
    let shared_space_ctx = SpaceContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .unwrap(),
        shared.history.clone(),
        budget(),
    )
    .unwrap();
    fixture
        .control
        .change_membership(
            shared_space_ctx,
            MembershipChange {
                command: CommandKey::from_bytes([193; 16]),
                member: bob_id.clone(),
                role: Some(SpaceRole::Editor),
                expected: ControlRevision::ZERO,
            },
        )
        .await
        .unwrap();

    let bob_auth = fixture
        .control
        .resolve(notarium_core::ports::PreAuthContext {
            evidence: notarium_core::ports::AuthEvidence::new(
                notarium_core::ports::AuthEvidenceKind::Session,
                bob_token.secret.expose().to_owned(),
            )
            .with_human_management()
            .with_ability_write(),
            budget: budget(),
        })
        .await
        .unwrap();
    let bob = AccountContext::new(bob_auth, budget());

    // Admin creates an Instance skill + Instance role.
    let inst_skill = call(
        &fixture,
        &admin,
        4,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "global-policy",
            "instructions": "GLOBAL_POLICY_TEXT",
            "scope": { "kind": "instance" }
        }),
    )
    .await
    .unwrap();
    let inst_skill_ref = inst_skill.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let inst_role = call(
        &fixture,
        &admin,
        5,
        "create_ability",
        json!({
            "kind": "role",
            "name": "global-reviewer",
            "instructions": "GLOBAL_REVIEWER_TEXT",
            "scope": { "kind": "instance" },
            "skills": [inst_skill_ref.clone()]
        }),
    )
    .await
    .unwrap();
    let inst_role_ref = inst_role.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();

    // Non-admin cannot create, edit, or delete Instance abilities, but CAN read/use them.
    assert!(matches!(
        call(
            &fixture,
            &bob,
            6,
            "create_ability",
            json!({
                "kind": "skill",
                "name": "bob-instance-skill",
                "instructions": "denied",
                "scope": { "kind": "instance" }
            })
        )
        .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    assert!(matches!(
        call(
            &fixture,
            &bob,
            7,
            "edit_ability",
            json!({ "ref": inst_role_ref.clone(), "instructions": "tamper" })
        )
        .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    assert!(matches!(
        call(
            &fixture,
            &bob,
            8,
            "delete_ability",
            json!({ "ref": inst_role_ref.clone() })
        )
        .await,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let bob_used = call(
        &fixture,
        &bob,
        9,
        "use_role",
        json!({ "role": "global-reviewer" }),
    )
    .await
    .unwrap();
    assert_eq!(
        bob_used.structured_content["skills"][0]["name"],
        "global-policy"
    );

    // In-app Shared chat loads Instance role + skill WITHOUT cross-space BranchTaint.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = loopback_provider(&fixture, &admin, &listener, 10, false).await;
    let admin_refreshed = AccountContext::new(
        fixture
            .control
            .trusted_none(
                PerimeterAttestation::attest_checked()
                    .with_human_management()
                    .with_ability_write(),
                budget(),
            )
            .await
            .unwrap(),
        budget(),
    );
    approve_disclosure(
        &fixture,
        &admin_refreshed,
        &local,
        20,
        ProviderAttachmentTarget::Personal {
            owner: admin_refreshed.auth().principal().clone(),
            space: shared.history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory].into(),
    )
    .await;
    approve_disclosure(
        &fixture,
        &admin_refreshed,
        &local,
        30,
        ProviderAttachmentTarget::Space(shared.history.space_id.clone()),
        [DocClass::UserDoc, DocClass::Skill, DocClass::AgentMemory].into(),
    )
    .await;

    let shared_ep = EpisodeId::from_bytes([191; 16]);
    fixture
        .control
        .start_or_resume_episode(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(&fixture, &admin_refreshed, 40).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: shared_ep.clone(),
                        name: None,
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let shared_run = admin_refreshed
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([191; 16]),
            shared.history.space_id.clone(),
            ChatAudience::Shared,
            admin_refreshed.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(shared_ep.clone());
    let shared_ctx =
        SpaceContext::new(shared_run.clone(), shared.history.clone(), budget()).unwrap();
    let selection = local
        .provider
        .select_provider(
            shared_ctx.clone(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(local.resource.id.clone()),
                model: Some(local.model.clone()),
                project: None,
            },
        )
        .await
        .unwrap();
    notarium_agents::mcp::bind_chat_role_for_test(
        &local.registry,
        admin_refreshed.clone(),
        shared_ctx.clone(),
        &selection,
        &shared_ep,
        "global-reviewer",
        None,
        &AgentRunId::from_bytes([191; 16]),
    )
    .await
    .unwrap();
    // Bare NoteId resolves Instance role cleanly on a fresh episode without a second summary lookup.
    let bare_ep = EpisodeId::from_bytes([193; 16]);
    fixture
        .control
        .start_or_resume_episode(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(&fixture, &admin_refreshed, 41).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: bare_ep.clone(),
                        name: None,
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let bare_run = admin_refreshed
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([193; 16]),
            shared.history.space_id.clone(),
            ChatAudience::Shared,
            admin_refreshed.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(bare_ep.clone());
    let bare_ctx = SpaceContext::new(bare_run, shared.history.clone(), budget()).unwrap();
    let bare_inst_role_id = match AbilityIdentity::parse_mute_key(&inst_role_ref).unwrap() {
        AbilityIdentity::Note { note } => note.note_id.to_string(),
        other => panic!("expected note identity, got {other:?}"),
    };
    notarium_agents::mcp::bind_chat_role_for_test(
        &local.registry,
        admin_refreshed.clone(),
        bare_ctx.clone(),
        &selection,
        &bare_ep,
        &bare_inst_role_id,
        None,
        &AgentRunId::from_bytes([193; 16]),
    )
    .await
    .unwrap();
    let bare_loaded =
        runtime_abilities::interactive(&local.registry, &bare_ctx, &selection, &bare_ep)
            .await
            .unwrap();
    assert!(
        matches!(
            bare_loaded.parts.as_slice(),
            [ProviderMessage::Document(_), ProviderMessage::Document(_)]
        ),
        "bare NoteId must bind and persist the Instance role on a fresh episode"
    );
    // Out-of-scope Skill that IS readable via `ability_summary` under a Personal-audience run
    // (which retains `personal_space_id` in `spaces()`) must still fail `ResourceNotFound`
    // at the scope check BEFORE `validate_summary` can return `SourceMismatch`.
    let personal_space_id = admin_refreshed
        .auth()
        .spaces()
        .keys()
        .find(|sid| {
            *sid != &shared.history.space_id && !admin_refreshed.auth().is_instance_space(sid)
        })
        .expect("admin has personal space")
        .clone();
    let foreign_skill = call(
        &fixture,
        &admin_refreshed,
        192,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "personal-only-skill",
            "description": "Personal skill",
            "instructions": "Personal skill instructions.",
            "scope": { "kind": "space", "space": personal_space_id.as_str() }
        }),
    )
    .await
    .unwrap();
    let foreign_skill_ref = foreign_skill.structured_content["ref"].as_str().unwrap();
    let foreign_skill_identity = AbilityIdentity::parse_mute_key(foreign_skill_ref).unwrap();
    let personal_run = admin_refreshed
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([192; 16]),
            shared.history.space_id.clone(),
            ChatAudience::Personal,
            admin_refreshed.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(shared_ep.clone());
    let personal_ctx =
        SpaceContext::new(personal_run.clone(), shared.history.clone(), budget()).unwrap();
    let readable_summary = local
        .registry
        .catalog()
        .ability_summary(
            AccountContext::new(personal_run, budget()),
            foreign_skill_identity,
        )
        .await
        .expect("foreign personal skill must be readable by Personal-audience run");
    assert_eq!(
        readable_summary.kind,
        notarium_core::classes::AbilityKind::Skill
    );
    let out_of_scope_err = notarium_agents::mcp::bind_chat_role_for_test(
        &local.registry,
        admin_refreshed.clone(),
        personal_ctx,
        &selection,
        &shared_ep,
        foreign_skill_ref,
        None,
        &AgentRunId::from_bytes([192; 16]),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            out_of_scope_err,
            PortError::Domain(DomainError::ResourceNotFound)
        ),
        "readable out-of-scope Skill in bind_chat_role must fail ResourceNotFound before validate_summary, got {out_of_scope_err:?}"
    );
    let loaded =
        runtime_abilities::interactive(&local.registry, &shared_ctx, &selection, &shared_ep)
            .await
            .unwrap();
    assert!(
        !shared_run.taint().is_tainted(),
        "reading Instance role and skill in Shared chat must not taint the branch"
    );
    assert!(matches!(
        loaded.parts.as_slice(),
        [ProviderMessage::Document(_), ProviderMessage::Document(_)]
    ));

    // Keeper schedule approved for the Instance role + skill claims cleanly and
    // pauses with RoleChanged once the Instance role note is edited.
    let role_identity = AbilityIdentity::parse_mute_key(&inst_role_ref).unwrap();
    let approval = fixture
        .control
        .schedule_ability_candidate(
            admin_refreshed.clone(),
            ScheduleAbilitySelection {
                space: shared.history.space_id.clone(),
                project: None,
                role: role_identity,
            },
        )
        .await
        .unwrap();
    assert_eq!(approval.approved_role.scope, AbilityScope::Instance);
    assert_eq!(approval.approved_skills.len(), 1);
    assert_eq!(approval.approved_skills[0].scope, AbilityScope::Instance);

    let orig_clock = fixture
        .storage
        .clock
        .0
        .load(std::sync::atomic::Ordering::SeqCst);
    let slot1 = Timestamp::parse("2026-11-01T00:00:00Z").unwrap();
    fixture.storage.clock.0.store(
        slot1.unix_seconds() * 1000,
        std::sync::atomic::Ordering::SeqCst,
    );
    let schedule_id = ScheduleId::from_bytes([192; 16]);
    let created_sched = fixture
        .control
        .create_schedule(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(&fixture, &admin_refreshed, 50).await,
                input: CreateSchedule {
                    id: schedule_id.clone(),
                    definition: ScheduleDefinition {
                        space: shared.history.space_id.clone(),
                        project: None,
                        title: "Instance Role Keeper".into(),
                        init_prompt: "Run review.".into(),
                        cron: "0 0 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: approval.approved_role.clone(),
                        limits: notarium_core::ports::control::RunLimits::default(),
                    },
                    approved_skills: approval.approved_skills.clone(),
                    next_slot: slot1,
                    paused: false,
                },
            },
        )
        .await
        .unwrap();
    let sched_maint = MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
        budget: budget(),
    };
    let claimed = fixture
        .control
        .claim_schedule(
            sched_maint.clone(),
            ClaimSchedule {
                schedule: schedule_id.clone(),
                slot: slot1,
                current_role: approval.approved_role.clone(),
                expected: created_sched.value.revision,
            },
        )
        .await
        .unwrap();
    let ScheduleClaim::Claimed {
        context: keeper_ctx,
        schedule: after_claim,
        ..
    } = claimed
    else {
        panic!("expected keeper claim to succeed with Instance role and skill");
    };
    let keeper_sel = local
        .provider
        .select_provider(
            (*keeper_ctx).clone(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(local.resource.id.clone()),
                model: Some(local.model.clone()),
                project: None,
            },
        )
        .await
        .unwrap();
    let keeper_loaded = runtime_abilities::keeper(
        &local.registry,
        &keeper_ctx,
        &keeper_sel,
        &approval.approved_role,
        &approval.approved_skills,
    )
    .await
    .unwrap();
    assert_eq!(keeper_loaded.parts.len(), 2);
    assert!(!keeper_ctx.auth().taint().is_tainted());

    // Muting either an approved attached skill or the approved role mid-run must
    // immediately block `runtime_abilities::keeper` (live control-plane Keeper
    // revalidation fails closed with `AuthenticationFailed`).
    for (idx, muted_target) in [
        (51u8, approval.approved_skills[0].identity.clone()),
        (53u8, approval.approved_role.identity.clone()),
    ] {
        fixture
            .control
            .set_ability_mute(
                admin_refreshed.clone(),
                AccountMutation {
                    identity: notarium_core::receipt::AccountCommandIdentity {
                        actor: admin_refreshed.auth().principal().clone(),
                        owner: admin_refreshed.auth().principal().clone(),
                        key: CommandKey::from_bytes([idx; 16]),
                        hash: ContentDigest::from_bytes([idx; 32]),
                        expected: ControlRevision::ZERO,
                    },
                    input: SetAbilityMute {
                        ability: muted_target.clone(),
                        muted: true,
                        expected: None,
                    },
                },
            )
            .await
            .unwrap();
        let muted_err = runtime_abilities::keeper(
            &local.registry,
            &keeper_ctx,
            &keeper_sel,
            &approval.approved_role,
            &approval.approved_skills,
        )
        .await;
        assert!(
            matches!(
                muted_err,
                Err(PortError::Domain(DomainError::AuthenticationFailed))
            ),
            "runtime_abilities::keeper must reject muted role/skill during an active run with AuthenticationFailed, got {:?}",
            muted_err.err()
        );
        fixture
            .control
            .set_ability_mute(
                admin_refreshed.clone(),
                AccountMutation {
                    identity: notarium_core::receipt::AccountCommandIdentity {
                        actor: admin_refreshed.auth().principal().clone(),
                        owner: admin_refreshed.auth().principal().clone(),
                        key: CommandKey::from_bytes([idx + 1; 16]),
                        hash: ContentDigest::from_bytes([idx + 1; 32]),
                        expected: ControlRevision::ZERO,
                    },
                    input: SetAbilityMute {
                        ability: muted_target,
                        muted: false,
                        expected: None,
                    },
                },
            )
            .await
            .unwrap();
        assert_eq!(
            runtime_abilities::keeper(
                &local.registry,
                &keeper_ctx,
                &keeper_sel,
                &approval.approved_role,
                &approval.approved_skills,
            )
            .await
            .expect("unmuting role/skill must restore runtime_abilities::keeper")
            .parts
            .len(),
            2
        );
    }

    // 1. Author a Space role linking the Instance skill by bare NoteId (no space prefix) and
    //    verify schedule_ability_candidate resolves and pins it cleanly via Instance fallback.
    let inst_skill_note_id = inst_skill.structured_content["noteId"]
        .as_str()
        .unwrap()
        .to_owned();
    let shared_write_ctx = SpaceContext::new(
        admin_refreshed.auth().clone(),
        shared.history.clone(),
        budget(),
    )
    .unwrap();
    let bare_role_note = NoteId::from_bytes([194; 16]);
    fixture
        .canonical
        .create_note_at(
            shared_write_ctx.clone(),
            notarium_core::ports::Mutation {
                identity: CommandIdentity {
                    scope: shared_write_ctx.scope().clone(),
                    actor: shared_write_ctx.auth().principal().clone(),
                    key: CommandKey::from_bytes([194; 16]),
                    hash: ContentDigest::from_bytes([194; 32]),
                },
                preconditions: notarium_core::ports::Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: bare_role_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "bare-inst-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: bare-inst-role\nskills:\n  - {inst_skill_note_id}\n---\n\nBare Instance skill link role.\n"
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let bare_approval = fixture
        .control
        .schedule_ability_candidate(
            admin_refreshed.clone(),
            ScheduleAbilitySelection {
                space: shared.history.space_id.clone(),
                project: None,
                role: AbilityIdentity::Note {
                    note: NoteRef {
                        space_id: shared.history.space_id.clone(),
                        note_id: bare_role_note.clone(),
                    },
                },
            },
        )
        .await
        .expect("bare NoteId link to Instance skill must pass schedule approval");
    assert_eq!(bare_approval.approved_skills.len(), 1);
    assert_eq!(
        bare_approval.approved_skills[0].scope,
        AbilityScope::Instance
    );

    // 2. Author a slug-linked Space role (`skills: [global-policy]`) and verify that creating
    //    a higher-precedence Space skill with slug `global-policy` triggers slug-shadowing
    //    rejection during pin_schedule_abilities, while muting that shadowing Space skill lets
    //    the approved Instance skill pin cleanly.
    let slug_role_note = NoteId::from_bytes([195; 16]);
    fixture
        .canonical
        .create_note_at(
            shared_write_ctx.clone(),
            notarium_core::ports::Mutation {
                identity: CommandIdentity {
                    scope: shared_write_ctx.scope().clone(),
                    actor: shared_write_ctx.auth().principal().clone(),
                    key: CommandKey::from_bytes([195; 16]),
                    hash: ContentDigest::from_bytes([195; 32]),
                },
                preconditions: notarium_core::ports::Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: slug_role_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "slug-reviewer".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: role\nname: slug-reviewer\nskills:\n  - global-policy\n---\n\nSlug-linked role.\n"
                        .into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let slug_approval = fixture
        .control
        .schedule_ability_candidate(
            admin_refreshed.clone(),
            ScheduleAbilitySelection {
                space: shared.history.space_id.clone(),
                project: None,
                role: AbilityIdentity::Note {
                    note: NoteRef {
                        space_id: shared.history.space_id.clone(),
                        note_id: slug_role_note.clone(),
                    },
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(slug_approval.approved_skills.len(), 1);
    assert_eq!(
        slug_approval.approved_skills[0].scope,
        AbilityScope::Instance
    );

    let space_shadow = call(
        &fixture,
        &admin_refreshed,
        55,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "global-policy",
            "instructions": "SPACE_OVERRIDE_TEXT",
            "scope": { "kind": "space", "space": shared.history.space_id.as_str() }
        }),
    )
    .await
    .unwrap();
    let space_shadow_ref = space_shadow.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let space_shadow_id = AbilityIdentity::parse_mute_key(&space_shadow_ref).unwrap();
    let slug_keeper_auth = admin_refreshed
        .auth()
        .for_keeper_with_abilities(
            AgentRunId::from_bytes([195; 16]),
            shared.history.space_id.clone(),
            None,
            std::collections::BTreeSet::from([
                NoteRef {
                    space_id: shared.history.space_id.clone(),
                    note_id: slug_role_note.clone(),
                },
                slug_approval.approved_skills[0].note_ref().unwrap().clone(),
            ]),
            std::collections::BTreeSet::new(),
        )
        .unwrap();
    let pinned_refs = vec![
        slug_approval.approved_role.clone(),
        slug_approval.approved_skills[0].clone(),
    ];
    let shadow_pin = fixture
        .canonical
        .pin_schedule_abilities(
            AccountContext::new(slug_keeper_auth.clone(), budget()),
            pinned_refs.clone(),
            std::collections::BTreeSet::new(),
        )
        .await;
    assert!(
        matches!(
            shadow_pin,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "unpinned Space skill shadowing slug-linked Instance skill must reject pin_schedule_abilities"
    );
    let mut muted_lease = fixture
        .canonical
        .pin_schedule_abilities(
            AccountContext::new(slug_keeper_auth, budget()),
            pinned_refs,
            std::collections::BTreeSet::from([space_shadow_id]),
        )
        .await
        .expect(
            "muting the shadowing Space skill must let the approved Instance skill pin cleanly",
        );
    muted_lease.close().await.unwrap();
    call(
        &fixture,
        &admin_refreshed,
        56,
        "delete_ability",
        json!({ "ref": space_shadow_ref }),
    )
    .await
    .unwrap();

    // Project-scoped Keeper under Space-wide provider consent MUST be able to read
    // its approved Space-scoped `Skill` note via `get_note` and `get_ability`
    // (`corpus::note_policy` delegates to `ClassifiedMetadata::can_view(scope.auth())`),
    // while still rejecting unapproved Space-scoped `Skill` notes and out-of-project `UserDoc` notes.
    let keeper_proj_id = FolderId::from_bytes([210; 16]);
    let shared_space_rec = fixture
        .canonical
        .read_space(&shared.history.space_id)
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared.history.clone(),
            active_epoch: shared_space_rec.active_epoch,
            folder_id: keeper_proj_id.clone(),
            parent: Some(shared_space_rec.root_folder_id.clone()),
            slug: "keeper-scoped-proj".into(),
            display_name: "Keeper Scoped Proj".into(),
            is_project: true,
            project_slug: Some("keeper-scoped-proj".into()),
            actor: admin_refreshed.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let outside_user_doc = NoteId::from_bytes([211; 16]);
    fixture
        .canonical
        .create_note_at(
            shared_write_ctx.clone(),
            notarium_core::ports::Mutation {
                identity: CommandIdentity {
                    scope: shared_write_ctx.scope().clone(),
                    actor: shared_write_ctx.auth().principal().clone(),
                    key: CommandKey::from_bytes([211; 16]),
                    hash: ContentDigest::from_bytes([211; 32]),
                },
                preconditions: notarium_core::ports::Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: outside_user_doc.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: String::new(),
                    },
                    slug: "outside-keeper-project".into(),
                    class: DocClass::UserDoc,
                    carrier: "---\ntitle: Outside Project\n---\n\nOut-of-project doc.\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let keeper_proj_ref = FolderRef {
        space_id: shared.history.space_id.clone(),
        folder_id: keeper_proj_id,
    };
    let proj_approval = fixture
        .control
        .schedule_ability_candidate(
            admin_refreshed.clone(),
            ScheduleAbilitySelection {
                space: shared.history.space_id.clone(),
                project: Some(keeper_proj_ref.clone()),
                role: AbilityIdentity::Note {
                    note: NoteRef {
                        space_id: shared.history.space_id.clone(),
                        note_id: slug_role_note.clone(),
                    },
                },
            },
        )
        .await
        .unwrap();
    let proj_schedule_id = ScheduleId::from_bytes([210; 16]);
    let created_proj_sched = fixture
        .control
        .create_schedule(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(&fixture, &admin_refreshed, 212).await,
                input: CreateSchedule {
                    id: proj_schedule_id.clone(),
                    definition: ScheduleDefinition {
                        space: shared.history.space_id.clone(),
                        project: Some(keeper_proj_ref.clone()),
                        title: "Project-Scoped Space-Skill Keeper".into(),
                        init_prompt: "Run project review.".into(),
                        cron: "0 0 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: proj_approval.approved_role.clone(),
                        limits: notarium_core::ports::control::RunLimits::default(),
                    },
                    approved_skills: proj_approval.approved_skills.clone(),
                    next_slot: slot1,
                    paused: false,
                },
            },
        )
        .await
        .unwrap();
    let ScheduleClaim::Claimed {
        context: proj_keeper_ctx,
        ..
    } = fixture
        .control
        .claim_schedule(
            sched_maint.clone(),
            ClaimSchedule {
                schedule: proj_schedule_id,
                slot: slot1,
                current_role: proj_approval.approved_role.clone(),
                expected: created_proj_sched.value.revision,
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected project-scoped keeper claim to succeed with approved Space-scoped role");
    };
    let approved = notarium_core::ports::GetNote {
        note: slug_role_note.clone(),
        revision: None,
        causal: notarium_core::receipt::CausalBasis::Await(Default::default()),
    };
    let keeper_scope = || {
        SpaceContext::new(
            proj_keeper_ctx.auth().clone(),
            shared.history.clone(),
            budget(),
        )
        .unwrap()
    };
    let role = fixture
        .canonical
        .get_note(keeper_scope(), approved.clone())
        .await
        .unwrap();
    let meta = fixture
        .canonical
        .get_note_metadata(keeper_scope(), approved)
        .await
        .unwrap();
    assert_eq!(role.parent, None);
    assert_eq!(meta.parent, None);
    let proj_keeper_acc = AccountContext::new(proj_keeper_ctx.auth().clone(), budget());
    let proj_keeper_target = EgressTarget::InAppProvider {
        provider: local.resource.id.clone(),
        model: local.model.clone(),
        primary_project: Some(keeper_proj_ref),
    };
    let agent_target = EgressTarget::InAppProvider {
        provider: local.resource.id.clone(),
        model: local.model.clone(),
        primary_project: None,
    };
    for (actor, account, target) in [
        (1, AccountContext::new(shared_run, budget()), agent_target),
        (2, proj_keeper_acc.clone(), proj_keeper_target.clone()),
    ] {
        // Direct calls must be refused before argument validation, even if
        // the caller knows a tool name that is absent from its catalog.
        for (index, tool) in [
            (1, "create_ability"),
            (2, "edit_ability"),
            (3, "delete_ability"),
        ] {
            let result = local
                .registry
                .call_tool(
                    McpInvocationContext {
                        account: account.clone(),
                        target: target.clone(),
                        request_key: CommandKey::from_bytes([
                            196, actor, index, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                        ]),
                    },
                    tool,
                    json!({}),
                )
                .await;
            assert!(
                matches!(
                    result,
                    Err(PortError::Domain(DomainError::AbilityWriteForbidden))
                ),
                "expected AbilityWriteForbidden for actor {actor}, tool {tool}, got {:?}",
                result.err()
            );
        }
    }
    let keeper_note_read = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: proj_keeper_acc.clone(),
                target: proj_keeper_target.clone(),
                request_key: CommandKey::from_bytes([
                    196, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1,
                ]),
            },
            "get_note",
            json!({ "ref": slug_role_note }),
        )
        .await
        .expect("project-scoped Keeper must read approved Space-scoped Skill via get_note")
        .structured_content;
    assert!(
        keeper_note_read["content"]
            .as_str()
            .is_some_and(|c| c.contains("Slug-linked role.")),
        "unexpected get_note content for project-scoped Keeper reading approved Space Skill: {keeper_note_read}"
    );
    let keeper_ability_read = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: proj_keeper_acc.clone(),
                target: proj_keeper_target.clone(),
                request_key: CommandKey::from_bytes([
                    196, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2,
                ]),
            },
            "get_ability",
            json!({ "ref": format!("note:{}:{}", shared.history.space_id, slug_role_note) }),
        )
        .await
        .expect("project-scoped Keeper must read approved Space-scoped Skill via get_ability")
        .structured_content;
    assert_eq!(keeper_ability_read["name"], "slug-reviewer");
    let unapproved_skill_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: proj_keeper_acc.clone(),
                target: proj_keeper_target.clone(),
                request_key: CommandKey::from_bytes([
                    196, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3,
                ]),
            },
            "get_note",
            json!({ "ref": bare_role_note }),
        )
        .await;
    assert!(
        matches!(
            unapproved_skill_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "project-scoped Keeper must not read unapproved Space-scoped Skill: {:?}",
        unapproved_skill_err.err()
    );
    let outside_doc_err = local
        .registry
        .call_tool(
            McpInvocationContext {
                account: proj_keeper_acc,
                target: proj_keeper_target,
                request_key: CommandKey::from_bytes([
                    196, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4,
                ]),
            },
            "get_note",
            json!({ "ref": outside_user_doc }),
        )
        .await;
    assert!(
        matches!(
            outside_doc_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "project-scoped Keeper must not read out-of-project UserDoc: {:?}",
        outside_doc_err.err()
    );

    // Edit the Instance role note -> Keeper runtime loader fails RoleModifiedReconsent
    // and next claim pauses the schedule with RoleChanged.
    call(
        &fixture,
        &admin_refreshed,
        60,
        "edit_ability",
        json!({ "ref": inst_role_ref, "instructions": "CHANGED_ROLE_BODY" }),
    )
    .await
    .unwrap();
    assert!(matches!(
        runtime_abilities::keeper(
            &local.registry,
            &keeper_ctx,
            &keeper_sel,
            &approval.approved_role,
            &approval.approved_skills,
        )
        .await,
        Err(PortError::Domain(DomainError::RoleModifiedReconsent { .. }))
    ));
    let slot2 = Timestamp::parse("2026-11-01T01:00:00Z").unwrap();
    fixture.storage.clock.0.store(
        slot2.unix_seconds() * 1000,
        std::sync::atomic::Ordering::SeqCst,
    );
    let paused = fixture
        .control
        .claim_schedule(
            sched_maint,
            ClaimSchedule {
                schedule: schedule_id,
                slot: slot2,
                current_role: approval.approved_role,
                expected: after_claim.revision,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        paused,
        ScheduleClaim::Paused(notarium_core::ports::SchedulePauseReason::RoleChanged)
    ));
    // Mid-run Slug skill shadowing & unmute shadowing must fail closed inside
    // `precheck_keeper_catalog` / `runtime_abilities::keeper` (not only at claim time).
    let slug_role_note = NoteId::from_bytes([197; 16]);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                admin_refreshed.auth().clone(),
                shared.history.clone(),
                budget(),
            )
            .unwrap(),
            notarium_core::ports::Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: admin_refreshed.auth().principal().clone(),
                    key: CommandKey::from_bytes([197; 16]),
                    hash: ContentDigest::from_bytes([197; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: slug_role_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "slug-shadow-role".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: role\nname: slug-shadow-role\nskills:\n  - global-policy\n---\nSLUG_SHADOW_ROLE_BODY\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let slug_role_id = AbilityIdentity::Note {
        note: NoteRef {
            space_id: shared.history.space_id.clone(),
            note_id: slug_role_note,
        },
    };
    let slug_approval = fixture
        .control
        .schedule_ability_candidate(
            admin_refreshed.clone(),
            ScheduleAbilitySelection {
                space: shared.history.space_id.clone(),
                project: None,
                role: slug_role_id,
            },
        )
        .await
        .unwrap();
    assert_eq!(slug_approval.approved_skills.len(), 1);
    assert_eq!(
        slug_approval.approved_skills[0].scope,
        AbilityScope::Instance
    );
    let slug_sched_id = ScheduleId::from_bytes([198; 16]);
    let slug_sched = fixture
        .control
        .create_schedule(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(&fixture, &admin_refreshed, 60).await,
                input: CreateSchedule {
                    id: slug_sched_id.clone(),
                    definition: ScheduleDefinition {
                        space: shared.history.space_id.clone(),
                        project: None,
                        title: "Slug Shadow Keeper".into(),
                        init_prompt: "Check mid-run slug shadowing.".into(),
                        cron: "0 0 * * * *".into(),
                        timezone: "UTC".into(),
                        approved_role: slug_approval.approved_role.clone(),
                        limits: notarium_core::ports::control::RunLimits::default(),
                    },
                    approved_skills: slug_approval.approved_skills.clone(),
                    next_slot: slot2,
                    paused: false,
                },
            },
        )
        .await
        .unwrap();
    let slug_claimed = fixture
        .control
        .claim_schedule(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Scheduler),
                budget: budget(),
            },
            ClaimSchedule {
                schedule: slug_sched_id,
                slot: slot2,
                current_role: slug_approval.approved_role.clone(),
                expected: slug_sched.value.revision,
            },
        )
        .await
        .unwrap();
    let ScheduleClaim::Claimed {
        context: slug_keeper_ctx,
        ..
    } = slug_claimed
    else {
        panic!("expected slug shadow keeper schedule claim to succeed");
    };
    let slug_keeper_sel = local
        .provider
        .select_provider(
            (*slug_keeper_ctx).clone(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(local.resource.id.clone()),
                model: Some(local.model.clone()),
                project: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        runtime_abilities::keeper(
            &local.registry,
            &slug_keeper_ctx,
            &slug_keeper_sel,
            &slug_approval.approved_role,
            &slug_approval.approved_skills,
        )
        .await
        .unwrap()
        .parts
        .len(),
        2
    );
    // Create higher-precedence Space skill shadowing `global-policy` mid-run -> must fail closed.
    let space_shadow_note = NoteId::from_bytes([199; 16]);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                admin_refreshed.auth().clone(),
                shared.history.clone(),
                budget(),
            )
            .unwrap(),
            notarium_core::ports::Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: admin_refreshed.auth().principal().clone(),
                    key: CommandKey::from_bytes([199; 16]),
                    hash: ContentDigest::from_bytes([199; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: space_shadow_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "global-policy-space-shadow".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: global-policy\n---\nSPACE_SHADOW_OVERRIDE\n"
                        .into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let shadowed_err = runtime_abilities::keeper(
        &local.registry,
        &slug_keeper_ctx,
        &slug_keeper_sel,
        &slug_approval.approved_role,
        &slug_approval.approved_skills,
    )
    .await;
    assert!(
        matches!(
            shadowed_err,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "mid-run Space skill shadowing a Slug link must reject active Keeper run, got {:?}",
        shadowed_err.err()
    );
    // Muting the Space shadowing skill restores active Keeper execution; unmuting blocks it again.
    let shadow_identity = AbilityIdentity::Note {
        note: NoteRef {
            space_id: shared.history.space_id.clone(),
            note_id: space_shadow_note,
        },
    };
    fixture
        .control
        .set_ability_mute(
            admin_refreshed.clone(),
            AccountMutation {
                identity: notarium_core::receipt::AccountCommandIdentity {
                    actor: admin_refreshed.auth().principal().clone(),
                    owner: admin_refreshed.auth().principal().clone(),
                    key: CommandKey::from_bytes([201; 16]),
                    hash: ContentDigest::from_bytes([201; 32]),
                    expected: ControlRevision::ZERO,
                },
                input: SetAbilityMute {
                    ability: shadow_identity.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        runtime_abilities::keeper(
            &local.registry,
            &slug_keeper_ctx,
            &slug_keeper_sel,
            &slug_approval.approved_role,
            &slug_approval.approved_skills,
        )
        .await
        .expect("muting higher-precedence shadowing Space skill must restore active Keeper")
        .parts
        .len(),
        2
    );
    fixture
        .control
        .set_ability_mute(
            admin_refreshed.clone(),
            AccountMutation {
                identity: notarium_core::receipt::AccountCommandIdentity {
                    actor: admin_refreshed.auth().principal().clone(),
                    owner: admin_refreshed.auth().principal().clone(),
                    key: CommandKey::from_bytes([202; 16]),
                    hash: ContentDigest::from_bytes([202; 32]),
                    expected: ControlRevision::ZERO,
                },
                input: SetAbilityMute {
                    ability: shadow_identity,
                    muted: false,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let unmuted_shadow_err = runtime_abilities::keeper(
        &local.registry,
        &slug_keeper_ctx,
        &slug_keeper_sel,
        &slug_approval.approved_role,
        &slug_approval.approved_skills,
    )
    .await;
    assert!(
        matches!(
            unmuted_shadow_err,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "unmuting higher-precedence shadowing Space skill mid-run must reject active Keeper, got {:?}",
        unmuted_shadow_err.err()
    );

    // Unqualified `AbilitySkillLink::Note { space_id: None, note_id }` under a
    // `PrincipalKind::Keeper(_)` context: must pin Ready while only in Instance
    // Space, and must return `ScheduleAbilityPin::Mismatched` as soon as a
    // same-Space `.abilities/*.md` note with the same `NoteId` appears (even
    // if malformed/unhealthy, matching `schedule_ability_candidate`).
    let inst_skill_note_id = slug_approval.approved_skills[0]
        .note_ref()
        .unwrap()
        .note_id
        .clone();
    let unq_role_note = NoteId::from_bytes([205; 16]);
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                admin_refreshed.auth().clone(),
                shared.history.clone(),
                budget(),
            )
            .unwrap(),
            notarium_core::ports::Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: admin_refreshed.auth().principal().clone(),
                    key: CommandKey::from_bytes([205; 16]),
                    hash: ContentDigest::from_bytes([205; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: unq_role_note.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "unq-note-shadow-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: unq-note-shadow-role\nskills:\n  - {}\n---\nUNQ_ROLE_BODY\n",
                        inst_skill_note_id.as_str()
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let unq_approval = fixture
        .control
        .schedule_ability_candidate(
            admin_refreshed.clone(),
            ScheduleAbilitySelection {
                space: shared.history.space_id.clone(),
                project: None,
                role: AbilityIdentity::Note {
                    note: NoteRef {
                        space_id: shared.history.space_id.clone(),
                        note_id: unq_role_note.clone(),
                    },
                },
            },
        )
        .await
        .expect("unqualified note link should fall back to Instance skill");
    assert_eq!(unq_approval.approved_skills.len(), 1);
    assert_eq!(
        unq_approval.approved_skills[0].scope,
        AbilityScope::Instance
    );
    let unq_keeper_auth = admin_refreshed
        .auth()
        .for_keeper_with_abilities(
            AgentRunId::from_bytes([206; 16]),
            shared.history.space_id.clone(),
            None,
            std::collections::BTreeSet::from([
                NoteRef {
                    space_id: shared.history.space_id.clone(),
                    note_id: unq_role_note.clone(),
                },
                unq_approval.approved_skills[0].note_ref().unwrap().clone(),
            ]),
            std::collections::BTreeSet::new(),
        )
        .unwrap();
    let unq_refs = vec![
        unq_approval.approved_role.clone(),
        unq_approval.approved_skills[0].clone(),
    ];
    match fixture
        .canonical
        .pin_schedule_abilities_checked(
            AccountContext::new(unq_keeper_auth.clone(), budget()),
            unq_refs.clone(),
            std::collections::BTreeSet::new(),
        )
        .await
        .unwrap()
    {
        notarium_core::ports::ScheduleAbilityPin::Ready(mut lease) => {
            lease.close().await.unwrap();
        }
        notarium_core::ports::ScheduleAbilityPin::Mismatched(mut lease)
        | notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(mut lease) => {
            lease.close().await.unwrap();
            panic!("unshadowed unqualified note link must pin Ready");
        }
    }
    // Create an UNHEALTHY local `.abilities/*.md` note in `shared` with the SAME `NoteId`:
    // Keeper `pin_schedule_abilities_checked` must detect shadowing (`ignore_keeper_pin_mask: true`)
    // and return `Mismatched` with the disclosure pin still held.
    fixture
        .canonical
        .create_note_at(
            SpaceContext::new(
                admin_refreshed.auth().clone(),
                shared.history.clone(),
                budget(),
            )
            .unwrap(),
            notarium_core::ports::Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: admin_refreshed.auth().principal().clone(),
                    key: CommandKey::from_bytes([207; 16]),
                    hash: ContentDigest::from_bytes([207; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: inst_skill_note_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: "unhealthy-same-id-shadow".into(),
                    class: DocClass::Skill,
                    carrier: "---\nkind: skill\nname: \"   \"\n---\nBLANK_NAME_UNHEALTHY\n".into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let shadow_summary = fixture
        .canonical
        .ability_summary(
            admin_refreshed.clone(),
            AbilityIdentity::Note {
                note: notarium_core::model::NoteRef {
                    space_id: shared.space.id.clone(),
                    note_id: inst_skill_note_id.clone(),
                },
            },
        )
        .await
        .unwrap();
    assert!(
        !shadow_summary.healthy,
        "shadowing note must be genuinely unhealthy before testing Keeper pin mismatch"
    );
    match fixture
        .canonical
        .pin_schedule_abilities_checked(
            AccountContext::new(unq_keeper_auth.clone(), budget()),
            unq_refs,
            std::collections::BTreeSet::new(),
        )
        .await
        .unwrap()
    {
        notarium_core::ports::ScheduleAbilityPin::Mismatched(mut lease) => {
            lease.close().await.unwrap();
        }
        notarium_core::ports::ScheduleAbilityPin::Ready(mut lease)
        | notarium_core::ports::ScheduleAbilityPin::ProjectUnavailable(mut lease) => {
            lease.close().await.unwrap();
            panic!(
                "same-Space note with matching NoteId must shadow unqualified Note link under Keeper auth"
            );
        }
    }

    // Frontmatter `aliases` self-link rejection via MCP `link` (parity with projections).
    let alias_note_id = NoteId::from_bytes([208; 16]);
    fixture
        .canonical
        .create_note(
            SpaceContext::new(
                admin_refreshed.auth().clone(),
                shared.history.clone(),
                budget(),
            )
            .unwrap(),
            notarium_core::ports::Mutation {
                identity: CommandIdentity {
                    scope: shared.history.clone(),
                    actor: admin_refreshed.auth().principal().clone(),
                    key: CommandKey::from_bytes([208; 16]),
                    hash: ContentDigest::from_bytes([208; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNote {
                    note: alias_note_id.clone(),
                    parent: None,
                    slug: "frontmatter-alias-note".into(),
                    class: DocClass::UserDoc,
                    carrier:
                        "---\ntitle: Alias Target\naliases:\n  - Unique Self Alias\n---\nBody\n"
                            .into(),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let self_alias_link = call(
        &fixture,
        &admin_refreshed,
        209,
        "link",
        json!({
            "from": alias_note_id.as_str(),
            "relation": "links-to",
            "toTitle": "unique self alias",
        }),
    )
    .await;
    assert!(
        matches!(
            self_alias_link,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidQuery
        ),
        "MCP link to source note's own frontmatter alias must fail InvalidQuery, got {:?}",
        self_alias_link.err()
    );

    // Idempotent `edit_ability(muted: true)` replay must survive reversible
    // trash of the owning project / `.abilities` directory (matching
    // `ControlService::check_mute_replay`), while canonical ability mutations
    // require a currently active project/ability directory for replay.
    let replay_proj_id = FolderId::from_bytes([240; 16]);
    let shared_space_rec = fixture
        .canonical
        .read_space(&shared.history.space_id)
        .await
        .unwrap();
    let (_, replay_proj_rev, _) = fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared.history.clone(),
            active_epoch: shared_space_rec.active_epoch,
            folder_id: replay_proj_id.clone(),
            parent: None,
            slug: "mute-replay-proj".into(),
            display_name: "Mute Replay Proj".into(),
            is_project: true,
            project_slug: Some("mute-replay-proj".into()),
            actor: admin_refreshed.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let replay_proj_handle = format!("{}/mute-replay-proj", shared.slug);
    let replay_skill = call(
        &fixture,
        &admin_refreshed,
        241,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "replay-muted-skill",
            "description": "Skill muted before project trash",
            "instructions": "Keep replay green",
            "scope": { "kind": "project", "project": replay_proj_handle },
        }),
    )
    .await
    .unwrap();
    let replay_skill_ref = replay_skill.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let mute_args = json!({
        "ref": replay_skill_ref,
        "muted": true,
    });
    let muted_first = call(
        &fixture,
        &admin_refreshed,
        242,
        "edit_ability",
        mute_args.clone(),
    )
    .await
    .unwrap();
    assert_eq!(muted_first.structured_content["muted"], json!(true));
    fixture
        .canonical
        .set_folder_lifecycle(
            &shared.history,
            shared_space_rec.active_epoch,
            &replay_proj_id,
            &replay_proj_rev,
            notarium_core::model::Lifecycle::Trashed,
            admin_refreshed.auth().principal(),
            None,
        )
        .await
        .unwrap();
    let muted_replay = call(&fixture, &admin_refreshed, 242, "edit_ability", mute_args)
        .await
        .expect("idempotent edit_ability(muted: true) replay must succeed after project trash");
    assert_eq!(muted_replay.structured_content["muted"], json!(true));

    Box::pin(verify_project_only_colliding_note_id_shadow(
        &fixture,
        &admin_refreshed,
        &shared.history,
        &listener,
    ))
    .await;

    fixture
        .storage
        .clock
        .0
        .store(orig_clock, std::sync::atomic::Ordering::SeqCst);

    fixture.close().await;
}

/// Under `selection.project_only`, a hidden Space-root `.abilities/` skill/role with the same
/// bare NoteId as an `Instance` ability must NOT shadow the visible `Instance` ability in
/// `get_ability`, `use_skill`, `use_role` (`AbilitySkillLink::Note`), `bind_chat_role`, or
/// interactive `runtime_abilities` (`Reader::resolve_role_skills`).
async fn verify_project_only_colliding_note_id_shadow(
    fixture: &RuntimeFixture,
    admin_refreshed: &AccountContext,
    shared_history: &notarium_core::model::HistoryScope,
    listener: &TcpListener,
) {
    let shadow_proj_id = FolderId::from_bytes([243; 16]);
    let shared_space_shadow = fixture
        .canonical
        .read_space(&shared_history.space_id)
        .await
        .unwrap();
    fixture
        .canonical
        .create_folder(CreateFolderSpec {
            scope: shared_history.clone(),
            active_epoch: shared_space_shadow.active_epoch,
            folder_id: shadow_proj_id.clone(),
            parent: None,
            slug: "shadow-proj".into(),
            display_name: "Shadow Proj".into(),
            is_project: true,
            project_slug: Some("shadow-proj".into()),
            actor: admin_refreshed.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let shadow_proj_ref = FolderRef {
        space_id: shared_history.space_id.clone(),
        folder_id: shadow_proj_id.clone(),
    };
    let shadow_inst_skill = call(
        fixture,
        admin_refreshed,
        244,
        "create_ability",
        json!({
            "kind": "skill",
            "name": "shadow-inst-skill",
            "description": "Instance skill for project_only shadowing regression",
            "instructions": "SHADOW_INST_SKILL_TEXT",
            "scope": { "kind": "instance" },
        }),
    )
    .await
    .unwrap();
    let shadow_inst_skill_ref = shadow_inst_skill.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let shadow_inst_skill_note_id =
        match AbilityIdentity::parse_mute_key(&shadow_inst_skill_ref).unwrap() {
            AbilityIdentity::Note { note } => note.note_id,
            other => panic!("expected note identity, got {other:?}"),
        };
    let shadow_inst_role = call(
        fixture,
        admin_refreshed,
        245,
        "create_ability",
        json!({
            "kind": "role",
            "name": "shadow-inst-role",
            "description": "Instance role attaching bare NoteId skill",
            "instructions": "SHADOW_INST_ROLE_TEXT",
            "skills": [shadow_inst_skill_note_id.to_string()],
            "scope": { "kind": "instance" },
        }),
    )
    .await
    .unwrap();
    let shadow_inst_role_ref = shadow_inst_role.structured_content["ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let shadow_inst_role_note_id =
        match AbilityIdentity::parse_mute_key(&shadow_inst_role_ref).unwrap() {
            AbilityIdentity::Note { note } => note.note_id,
            other => panic!("expected note identity, got {other:?}"),
        };
    // Place healthy Space-root `.abilities/` notes with the exact same NoteIds.
    let shared_space_ctx = SpaceContext::new(
        admin_refreshed.auth().clone(),
        shared_history.clone(),
        budget(),
    )
    .unwrap();
    let shared_abilities_folder = fixture
        .canonical
        .resolve_folder_path(shared_space_ctx.clone(), None, ".abilities".into())
        .await
        .unwrap()
        .expect("space-root .abilities folder")
        .reference
        .folder_id;
    for (tag, collide_id, kind, slug) in [
        (
            246u8,
            shadow_inst_skill_note_id.clone(),
            "skill",
            "shadow-space-skill",
        ),
        (
            247u8,
            shadow_inst_role_note_id.clone(),
            "role",
            "shadow-space-role",
        ),
    ] {
        let carrier = format!(
            "---\nkind: {kind}\nname: {slug}\ndescription: Hidden space-root shadow\n---\nHIDDEN_SHADOW_BODY\n"
        );
        fixture
            .canonical
            .create_note(
                shared_space_ctx.clone(),
                Mutation {
                    identity: CommandIdentity {
                        actor: admin_refreshed.auth().principal().clone(),
                        scope: shared_history.clone(),
                        key: CommandKey::from_bytes([tag; 16]),
                        hash: ContentDigest::from_bytes([tag; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: notarium_core::ports::CreateNote {
                        note: collide_id.clone(),
                        slug: slug.into(),
                        class: DocClass::Skill,
                        carrier,
                        folder_page: false,
                        parent: Some(shared_abilities_folder.clone()),
                    },
                },
            )
            .await
            .unwrap();
        let shadow_check = fixture
            .canonical
            .ability_summary(
                admin_refreshed.clone(),
                AbilityIdentity::Note {
                    note: notarium_core::model::NoteRef {
                        space_id: shared_history.space_id.clone(),
                        note_id: collide_id,
                    },
                },
            )
            .await
            .unwrap();
        assert!(
            shadow_check.healthy,
            "space-root colliding {kind} must be genuinely healthy to prove confinement"
        );
    }
    // Create a project role directly with an UNQUALIFIED bare NoteId skill link
    // (`AbilitySkillLink::Note { space_id: None, note_id }`) so both `use_role` and
    // interactive `Reader::resolve_role_skills` probe `[shared, instance]` in order.
    let proj_role_note_id = NoteId::from_bytes([248; 16]);
    fixture
        .canonical
        .create_note_at(
            shared_space_ctx.clone(),
            Mutation {
                identity: CommandIdentity {
                    actor: admin_refreshed.auth().principal().clone(),
                    scope: shared_history.clone(),
                    key: CommandKey::from_bytes([248; 16]),
                    hash: ContentDigest::from_bytes([248; 32]),
                },
                preconditions: Preconditions::default(),
                input: notarium_core::ports::CreateNoteAt {
                    note: proj_role_note_id.clone(),
                    destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                        base: Some(shadow_proj_id.clone()),
                        suffix: ".abilities".into(),
                    },
                    slug: "shadow-proj-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: shadow-proj-role\ndescription: Attaches colliding bare NoteId skill\nskills:\n  - {}\n---\nSHADOW_PROJ_ROLE_TEXT\n",
                        shadow_inst_skill_note_id.as_str()
                    ),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    let proj_role_summary = fixture
        .canonical
        .ability_summary(
            admin_refreshed.clone(),
            AbilityIdentity::Note {
                note: notarium_core::model::NoteRef {
                    space_id: shared_history.space_id.clone(),
                    note_id: proj_role_note_id,
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        proj_role_summary.skill_links,
        vec![notarium_core::ports::AbilitySkillLink::Note {
            space_id: None,
            note_id: shadow_inst_skill_note_id.clone(),
        }]
    );

    let po_local = loopback_provider(fixture, admin_refreshed, listener, 220, false).await;
    approve_disclosure(
        fixture,
        admin_refreshed,
        &po_local,
        225,
        ProviderAttachmentTarget::Personal {
            owner: admin_refreshed.auth().principal().clone(),
            space: shared_history.space_id.clone(),
        },
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    approve_disclosure(
        fixture,
        admin_refreshed,
        &po_local,
        226,
        ProviderAttachmentTarget::Project(shadow_proj_ref.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    let po_ep = EpisodeId::from_bytes([230; 16]);
    fixture
        .control
        .start_or_resume_episode(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(fixture, admin_refreshed, 230).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: po_ep.clone(),
                        name: None,
                    },
                    project_hint: Some(shadow_proj_ref.clone()),
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let po_run = admin_refreshed
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([230; 16]),
            shared_history.space_id.clone(),
            ChatAudience::Shared,
            admin_refreshed.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(po_ep.clone());
    let po_ctx_for = |tag: u8| McpInvocationContext {
        account: AccountContext::new(po_run.clone(), budget()),
        target: EgressTarget::InAppProvider {
            provider: po_local.resource.id.clone(),
            model: po_local.model.clone(),
            primary_project: Some(shadow_proj_ref.clone()),
        },
        request_key: CommandKey::from_bytes([0xAB, tag, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
    };
    let got_skill = po_local
        .registry
        .call_tool(
            po_ctx_for(1),
            "get_ability",
            json!({ "ref": shadow_inst_skill_note_id.to_string() }),
        )
        .await
        .expect("bare NoteId get_ability must resolve Instance skill under project_only");
    assert_eq!(
        got_skill.structured_content["name"],
        json!("shadow-inst-skill")
    );
    let used_skill = po_local
        .registry
        .call_tool(
            po_ctx_for(2),
            "use_skill",
            json!({ "skill": shadow_inst_skill_note_id.to_string() }),
        )
        .await
        .expect("bare NoteId use_skill must resolve Instance skill under project_only");
    assert_eq!(
        used_skill.structured_content["name"],
        json!("shadow-inst-skill")
    );
    let used_role = po_local
        .registry
        .call_tool(
            po_ctx_for(3),
            "use_role",
            json!({ "role": "shadow-proj-role" }),
        )
        .await
        .expect("project role attaching colliding bare NoteId must resolve Instance skill");
    assert_eq!(
        used_role.structured_content["skills"][0]["name"],
        json!("shadow-inst-skill")
    );
    let po_space_ctx = SpaceContext::new(po_run.clone(), shared_history.clone(), budget()).unwrap();
    let po_selection = po_local
        .provider
        .select_provider(
            po_space_ctx.clone(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(po_local.resource.id.clone()),
                model: Some(po_local.model.clone()),
                project: Some(shadow_proj_ref.clone()),
            },
        )
        .await
        .unwrap();
    assert_eq!(po_selection.project_only.as_ref(), Some(&shadow_proj_ref));
    notarium_agents::mcp::bind_chat_role_for_test(
        &po_local.registry,
        admin_refreshed.clone(),
        po_space_ctx.clone(),
        &po_selection,
        &po_ep,
        &shadow_inst_role_note_id.to_string(),
        Some(&shadow_proj_ref),
        &AgentRunId::from_bytes([230; 16]),
    )
    .await
    .expect("bind_chat_role with colliding bare NoteId must bind Instance role under project_only");
    let po_loaded =
        runtime_abilities::interactive(&po_local.registry, &po_space_ctx, &po_selection, &po_ep)
            .await
            .expect(
                "interactive runtime_abilities must resolve attached bare NoteId to Instance skill",
            );
    let po_rendered: String = po_loaded
        .parts
        .iter()
        .filter_map(|part| match part {
            ProviderMessage::Document(doc) => Some(doc.text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        po_rendered.contains("SHADOW_INST_ROLE_TEXT")
            && po_rendered.contains("SHADOW_INST_SKILL_TEXT")
            && !po_rendered.contains("HIDDEN_SHADOW_BODY"),
        "expected Instance role + skill without Space-root shadow, got: {po_rendered}"
    );
    // Also bind the project role (`AbilityScope::Project(shadow_proj)`) with its
    // unqualified bare NoteId link on a fresh episode so `Reader::resolve_role_skills`
    // probes `[shared, instance]` under `selection.project_only`.
    let po_ep_proj = EpisodeId::from_bytes([231; 16]);
    fixture
        .control
        .start_or_resume_episode(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(fixture, admin_refreshed, 231).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: po_ep_proj.clone(),
                        name: None,
                    },
                    project_hint: Some(shadow_proj_ref.clone()),
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let po_run_proj = admin_refreshed
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([231; 16]),
            shared_history.space_id.clone(),
            ChatAudience::Shared,
            admin_refreshed.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(po_ep_proj.clone());
    let po_space_ctx_proj =
        SpaceContext::new(po_run_proj, shared_history.clone(), budget()).unwrap();
    notarium_agents::mcp::bind_chat_role_for_test(
        &po_local.registry,
        admin_refreshed.clone(),
        po_space_ctx_proj.clone(),
        &po_selection,
        &po_ep_proj,
        "shadow-proj-role",
        Some(&shadow_proj_ref),
        &AgentRunId::from_bytes([231; 16]),
    )
    .await
    .expect("bind_chat_role for shadow-proj-role must succeed under project_only");
    let po_proj_loaded = runtime_abilities::interactive(
        &po_local.registry,
        &po_space_ctx_proj,
        &po_selection,
        &po_ep_proj,
    )
    .await
    .expect("interactive runtime_abilities must resolve project role's unqualified bare NoteId to Instance skill");
    let po_proj_rendered: String = po_proj_loaded
        .parts
        .iter()
        .filter_map(|part| match part {
            ProviderMessage::Document(doc) => Some(doc.text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        po_proj_rendered.contains("SHADOW_PROJ_ROLE_TEXT")
            && po_proj_rendered.contains("SHADOW_INST_SKILL_TEXT")
            && !po_proj_rendered.contains("HIDDEN_SHADOW_BODY"),
        "expected project role + Instance skill without Space-root shadow, got: {po_proj_rendered}"
    );
    Box::pin(verify_interactive_ability_confinement(
        fixture,
        admin_refreshed,
        shared_history,
        &shared_space_ctx,
        &shared_abilities_folder,
        &shadow_proj_ref,
        &po_local,
        &po_space_ctx,
        &po_selection,
        &po_ep,
    ))
    .await;
    let (personal_space_id, personal_scope, personal_doc_only_sel) =
        Box::pin(verify_personal_doc_only_skips_unconsented_instance(
            fixture,
            admin_refreshed,
            shared_history,
            &shared_space_ctx,
            &shared_abilities_folder,
            &shadow_proj_ref,
            &po_local,
            &po_selection,
        ))
        .await;
    Box::pin(verify_secondary_space_confinement(
        fixture,
        admin_refreshed,
        shared_history,
        &shared_space_ctx,
        &shared_abilities_folder,
        &shadow_proj_ref,
        &po_local,
        &personal_space_id,
        &personal_scope,
        &personal_doc_only_sel,
    ))
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn verify_interactive_ability_confinement(
    fixture: &RuntimeFixture,
    admin_refreshed: &AccountContext,
    shared_history: &notarium_core::model::HistoryScope,
    shared_space_ctx: &SpaceContext,
    shared_abilities_folder: &FolderId,
    shadow_proj_ref: &FolderRef,
    po_local: &super::runtime_ability_cases::LoopbackProvider,
    po_space_ctx: &SpaceContext,
    po_selection: &ProviderSelection,
    po_ep: &EpisodeId,
) {
    // 1. Empty and EncryptedNote-only `allowed_classes` fail closed with `ResourceNotFound`
    // directly through `runtime_abilities::interactive` (never failing open).
    for disallowed in [BTreeSet::new(), BTreeSet::from([DocClass::EncryptedNote])] {
        let mut disallowed_selection = po_selection.clone();
        disallowed_selection.policy.allowed_classes = disallowed;
        let err = Box::pin(runtime_abilities::interactive(
            &po_local.registry,
            po_space_ctx,
            &disallowed_selection,
            po_ep,
        ))
        .await
        .err()
        .expect("interactive with empty/EncryptedNote-only allowed_classes must fail closed");
        assert_eq!(err, PortError::Domain(DomainError::ResourceNotFound));
    }

    // 2. `{UserDoc}`-only consent (excluding `Skill`) rejects real `Instance` and `System` roles in `bind_chat_role`.
    let mut doc_only_selection = po_selection.clone();
    doc_only_selection.policy.allowed_classes = [DocClass::UserDoc].into();
    doc_only_selection.project_only = None;
    for selector in ["shadow-inst-role", "system:research"] {
        let err = Box::pin(notarium_agents::mcp::bind_chat_role_for_test(
            &po_local.registry,
            admin_refreshed.clone(),
            po_space_ctx.clone(),
            &doc_only_selection,
            po_ep,
            selector,
            Some(shadow_proj_ref),
            &AgentRunId::from_bytes([233; 16]),
        ))
        .await
        .expect_err("bind_chat_role without Skill consent must reject Instance and System roles");
        assert_eq!(err, PortError::Domain(DomainError::ResourceNotFound));
    }

    // 3. `runtime_abilities::interactive` rejects a `Space(primary)` role outside `selection.project_only`
    // with `AccessDenied` BEFORE `resolve_role_skills`. Place colliding skills in `Instance/.abilities/`
    // (which remains visible under `selection.project_only`) so skipping the pre-check fails with `InvalidState`.
    let inst_space_id = admin_refreshed.auth().instance_space().unwrap().clone();
    let inst_rec = fixture.canonical.read_space(&inst_space_id).await.unwrap();
    let inst_ctx = SpaceContext::new(
        admin_refreshed.auth().clone(),
        inst_rec.scope.clone(),
        budget(),
    )
    .unwrap();
    let inst_ab_folder = fixture
        .canonical
        .resolve_folder_path(inst_ctx.clone(), None, ".abilities".into())
        .await
        .unwrap()
        .unwrap()
        .reference
        .folder_id;
    let ambig_slug = "ambig-skill-scope";
    for (tag, sub) in [(234u8, "a"), (235u8, "b")] {
        let id = NoteId::from_bytes([tag; 16]);
        fixture
            .canonical
            .create_note(
                inst_ctx.clone(),
                super::project_tree::mutation(
                    &inst_ctx,
                    CreateNote {
                        note: id,
                        slug: format!("{ambig_slug}-{sub}"),
                        class: DocClass::Skill,
                        carrier: format!(
                            "---\nkind: skill\nname: {ambig_slug}\n---\nAmbig {sub}\n"
                        ),
                        folder_page: false,
                        parent: Some(inst_ab_folder.clone()),
                    },
                ),
            )
            .await
            .unwrap();
    }
    let space_ambig_role_id = NoteId::from_bytes([236; 16]);
    let space_ambig_role = fixture
        .canonical
        .create_note(
            shared_space_ctx.clone(),
            super::project_tree::mutation(
                shared_space_ctx,
                CreateNote {
                    note: space_ambig_role_id.clone(),
                    slug: "space-ambig-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: space-ambig-role\nskills:\n  - {ambig_slug}\n---\nSPACE_AMBIG_ROLE\n"
                    ),
                    folder_page: false,
                    parent: Some(shared_abilities_folder.clone()),
                },
            ),
        )
        .await
        .unwrap();
    let po_ep_space_role = EpisodeId::from_bytes([236; 16]);
    fixture
        .control
        .start_or_resume_episode(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(fixture, admin_refreshed, 236).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: po_ep_space_role.clone(),
                        name: None,
                    },
                    project_hint: Some(shadow_proj_ref.clone()),
                    active_role: Some(AbilityRef {
                        identity: AbilityIdentity::Note {
                            note: NoteRef {
                                space_id: shared_history.space_id.clone(),
                                note_id: space_ambig_role_id.clone(),
                            },
                        },
                        scope: AbilityScope::Space(shared_history.space_id.clone()),
                        revision: space_ambig_role.value.revision.clone(),
                    }),
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let po_run_space_role = admin_refreshed
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([236; 16]),
            shared_history.space_id.clone(),
            ChatAudience::Shared,
            admin_refreshed.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(po_ep_space_role.clone());
    let po_ctx_space_role =
        SpaceContext::new(po_run_space_role, shared_history.clone(), budget()).unwrap();
    let po_order_err = runtime_abilities::interactive(
        &po_local.registry,
        &po_ctx_space_role,
        po_selection,
        &po_ep_space_role,
    )
    .await
    .err()
    .expect("Space(primary) role under project_only must fail with AccessDenied before resolve_role_skills");
    assert_eq!(po_order_err, PortError::Domain(DomainError::AccessDenied));
}

#[allow(clippy::too_many_arguments)]
async fn verify_personal_doc_only_skips_unconsented_instance(
    fixture: &RuntimeFixture,
    admin_refreshed: &AccountContext,
    shared_history: &notarium_core::model::HistoryScope,
    shared_space_ctx: &SpaceContext,
    shared_abilities_folder: &FolderId,
    shadow_proj_ref: &FolderRef,
    po_local: &super::runtime_ability_cases::LoopbackProvider,
    po_selection: &ProviderSelection,
) -> (
    SpaceId,
    notarium_core::model::HistoryScope,
    ProviderSelection,
) {
    // 4. Personal chat with `{UserDoc}`-only primary consent (no `Skill`) and a `Space(shared)`
    // active role must NOT scan unconsented `Instance` Space (so colliding `Instance` skill slugs
    // do not abort a valid chat turn with `InvalidState`).
    let inst_space_id = admin_refreshed.auth().instance_space().unwrap().clone();
    let inst_rec = fixture.canonical.read_space(&inst_space_id).await.unwrap();
    let inst_ctx = SpaceContext::new(
        admin_refreshed.auth().clone(),
        inst_rec.scope.clone(),
        budget(),
    )
    .unwrap();
    let inst_ab_folder = fixture
        .canonical
        .resolve_folder_path(inst_ctx.clone(), None, ".abilities".into())
        .await
        .unwrap()
        .unwrap()
        .reference
        .folder_id;
    let inst_ambig_slug = "inst-ambig-scope";
    for (tag, sub) in [(237u8, "a"), (238u8, "b")] {
        fixture
            .canonical
            .create_note(
                inst_ctx.clone(),
                super::project_tree::mutation(
                    &inst_ctx,
                    CreateNote {
                        note: NoteId::from_bytes([tag; 16]),
                        slug: format!("{inst_ambig_slug}-{sub}"),
                        class: DocClass::Skill,
                        carrier: format!(
                            "---\nkind: skill\nname: {inst_ambig_slug}\n---\nInst Ambig {sub}\n"
                        ),
                        folder_page: false,
                        parent: Some(inst_ab_folder.clone()),
                    },
                ),
            )
            .await
            .unwrap();
    }
    let shared_role_inst_slug_id = NoteId::from_bytes([239; 16]);
    let shared_role_inst_slug = fixture
        .canonical
        .create_note(
            shared_space_ctx.clone(),
            super::project_tree::mutation(
                shared_space_ctx,
                CreateNote {
                    note: shared_role_inst_slug_id.clone(),
                    slug: "shared-inst-ambig-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: shared-inst-ambig-role\nskills:\n  - {inst_ambig_slug}\n---\nSHARED_INST_AMBIG_ROLE\n"
                    ),
                    folder_page: false,
                    parent: Some(shared_abilities_folder.clone()),
                },
            ),
        )
        .await
        .unwrap();
    let personal_space_id = admin_refreshed
        .auth()
        .spaces()
        .keys()
        .find(|id| **id != shared_history.space_id && **id != inst_space_id)
        .expect("admin has personal space")
        .clone();
    let personal_rec = fixture
        .canonical
        .read_space(&personal_space_id)
        .await
        .unwrap();
    let ep_personal_s2 = EpisodeId::from_bytes([239; 16]);
    fixture
        .control
        .start_or_resume_episode(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(fixture, admin_refreshed, 239).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: ep_personal_s2.clone(),
                        name: None,
                    },
                    project_hint: None,
                    active_role: Some(AbilityRef {
                        identity: AbilityIdentity::Note {
                            note: NoteRef {
                                space_id: shared_history.space_id.clone(),
                                note_id: shared_role_inst_slug_id.clone(),
                            },
                        },
                        scope: AbilityScope::Space(shared_history.space_id.clone()),
                        revision: shared_role_inst_slug.value.revision.clone(),
                    }),
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    // Swap `Project(shadow_proj_ref)` for Space-wide `[UserDoc, Skill]` on `shared`
    // so `load_one` admits the `Space(shared)` role while primary Personal has `{UserDoc}` only.
    let proj_att = po_local
        .provider
        .list_attachments(
            admin_refreshed.clone(),
            po_local.resource.id.clone(),
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|a| matches!(&a.target, ProviderAttachmentTarget::Project(p) if p == shadow_proj_ref))
        .unwrap();
    po_local
        .provider
        .revoke_attachment(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(fixture, admin_refreshed, 245).await,
                input: RevokeProviderAttachment {
                    id: proj_att.id,
                    expected: proj_att.revision,
                },
            },
        )
        .await
        .unwrap();
    approve_disclosure(
        fixture,
        admin_refreshed,
        po_local,
        246,
        ProviderAttachmentTarget::Space(shared_history.space_id.clone()),
        [DocClass::UserDoc, DocClass::Skill].into(),
    )
    .await;
    let personal_run = admin_refreshed
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([239; 16]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            admin_refreshed.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(ep_personal_s2.clone());
    let personal_space_ctx =
        SpaceContext::new(personal_run, personal_rec.scope.clone(), budget()).unwrap();
    let mut personal_doc_only_sel = po_selection.clone();
    personal_doc_only_sel.policy.audience =
        notarium_core::classes::ProviderAudience::Personal { consented: true };
    personal_doc_only_sel.policy.allowed_classes = [DocClass::UserDoc].into();
    personal_doc_only_sel.project = None;
    personal_doc_only_sel.project_only = None;
    let loaded_s2 = runtime_abilities::interactive(
        &po_local.registry,
        &personal_space_ctx,
        &personal_doc_only_sel,
        &ep_personal_s2,
    )
    .await
    .expect("Personal run without Skill consent on primary must skip unconsented Instance scan");
    let rendered_s2: String = loaded_s2
        .parts
        .iter()
        .filter_map(|part| match part {
            ProviderMessage::Document(doc) => Some(doc.text()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered_s2.contains("SHARED_INST_AMBIG_ROLE") && !rendered_s2.contains("Inst Ambig"),
        "expected Space(shared) role without unconsented Instance skills, got: {rendered_s2}"
    );
    (personal_space_id, personal_rec.scope, personal_doc_only_sel)
}

#[allow(clippy::too_many_arguments)]
async fn verify_secondary_space_confinement(
    fixture: &RuntimeFixture,
    admin_refreshed: &AccountContext,
    shared_history: &notarium_core::model::HistoryScope,
    shared_space_ctx: &SpaceContext,
    shared_abilities_folder: &FolderId,
    shadow_proj_ref: &FolderRef,
    po_local: &super::runtime_ability_cases::LoopbackProvider,
    personal_space_id: &SpaceId,
    personal_scope: &notarium_core::model::HistoryScope,
    personal_doc_only_sel: &ProviderSelection,
) {
    // 5. Secondary non-Instance Space (`shared`) confinement BEFORE `resolve_role_skills`:
    // colliding skills in `shared/.abilities/` must NEVER abort with `InvalidState` when `shared`
    // lacks `Skill` consent, is narrowed to `project_only`, or has no provider attachment.
    let s2_ambig_slug = "s2-ambig-skill";
    for (tag, sub) in [(240u8, "a"), (241u8, "b")] {
        fixture
            .canonical
            .create_note(
                shared_space_ctx.clone(),
                super::project_tree::mutation(
                    shared_space_ctx,
                    CreateNote {
                        note: NoteId::from_bytes([tag; 16]),
                        slug: format!("{s2_ambig_slug}-{sub}"),
                        class: DocClass::Skill,
                        carrier: format!(
                            "---\nkind: skill\nname: {s2_ambig_slug}\n---\nS2 Ambig {sub}\n"
                        ),
                        folder_page: false,
                        parent: Some(shared_abilities_folder.clone()),
                    },
                ),
            )
            .await
            .unwrap();
    }
    let s2_ambig_role_id = NoteId::from_bytes([242; 16]);
    let s2_ambig_role = fixture
        .canonical
        .create_note(
            shared_space_ctx.clone(),
            super::project_tree::mutation(
                shared_space_ctx,
                CreateNote {
                    note: s2_ambig_role_id.clone(),
                    slug: "s2-ambig-role".into(),
                    class: DocClass::Skill,
                    carrier: format!(
                        "---\nkind: role\nname: s2-ambig-role\nskills:\n  - {s2_ambig_slug}\n---\nS2_AMBIG_ROLE\n"
                    ),
                    folder_page: false,
                    parent: Some(shared_abilities_folder.clone()),
                },
            ),
        )
        .await
        .unwrap();
    let ep_s2_ambig = EpisodeId::from_bytes([242; 16]);
    fixture
        .control
        .start_or_resume_episode(
            admin_refreshed.clone(),
            AccountMutation {
                identity: identity(fixture, admin_refreshed, 242).await,
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: ep_s2_ambig.clone(),
                        name: None,
                    },
                    project_hint: None,
                    active_role: Some(AbilityRef {
                        identity: AbilityIdentity::Note {
                            note: NoteRef {
                                space_id: shared_history.space_id.clone(),
                                note_id: s2_ambig_role_id.clone(),
                            },
                        },
                        scope: AbilityScope::Space(shared_history.space_id.clone()),
                        revision: s2_ambig_role.value.revision.clone(),
                    }),
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let personal_s2_run = admin_refreshed
        .auth()
        .for_agent_run(
            AgentRunId::from_bytes([242; 16]),
            personal_space_id.clone(),
            ChatAudience::Personal,
            admin_refreshed.auth().spaces().clone(),
        )
        .unwrap()
        .with_chat_episode(ep_s2_ambig.clone());
    let personal_s2_ctx =
        SpaceContext::new(personal_s2_run, personal_scope.clone(), budget()).unwrap();
    let find_att = |want_project: bool| async move {
        let items = po_local
            .provider
            .list_attachments(
                admin_refreshed.clone(),
                po_local.resource.id.clone(),
                ControlPageRequest::new(20, None).unwrap(),
            )
            .await
            .unwrap()
            .items;
        items
            .into_iter()
            .find(|a| {
                if want_project {
                    matches!(&a.target, ProviderAttachmentTarget::Project(p) if p == shadow_proj_ref)
                } else {
                    matches!(&a.target, ProviderAttachmentTarget::Space(s) if s == &shared_history.space_id)
                }
            })
            .expect("attachment exists")
    };
    let set_att_classes = |want_project: bool, tag: u8, classes: BTreeSet<DocClass>| async move {
        let att = find_att(want_project).await;
        let updated = po_local
            .provider
            .request_attachment(
                admin_refreshed.clone(),
                AccountMutation {
                    identity: identity(fixture, admin_refreshed, tag).await,
                    input: RequestProviderAttachment {
                        id: att.id,
                        expected: Some(att.revision),
                        resource: att.resource,
                        resource_consent_epoch: att.resource_consent_epoch,
                        credential_consent_epoch: att.credential_consent_epoch,
                        target: att.target,
                        consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                            classes: classes.clone(),
                        }),
                        expires_at_ms: None,
                    },
                },
            )
            .await
            .unwrap()
            .value;
        if updated.state != ProviderAttachmentState::Approved {
            po_local
                .provider
                .approve_attachment(
                    admin_refreshed.clone(),
                    AccountMutation {
                        identity: identity(fixture, admin_refreshed, tag + 1).await,
                        input: ApproveProviderAttachment {
                            id: updated.id,
                            expected: updated.revision,
                            resource_consent_epoch: updated.resource_consent_epoch,
                            credential_consent_epoch: updated.credential_consent_epoch,
                            consent: ProviderDisclosureConsent::attest_checked(
                                ProviderDisclosure { classes },
                            ),
                        },
                    },
                )
                .await
                .unwrap();
        }
    };
    let revoke_att = |want_project: bool, tag: u8| async move {
        let att = find_att(want_project).await;
        po_local
            .provider
            .revoke_attachment(
                admin_refreshed.clone(),
                AccountMutation {
                    identity: identity(fixture, admin_refreshed, tag).await,
                    input: RevokeProviderAttachment {
                        id: att.id,
                        expected: att.revision,
                    },
                },
            )
            .await
            .unwrap();
    };
    // 5a. Secondary Space with `{UserDoc}`-only consent (no `Skill`): must fail with `AccessDenied`.
    set_att_classes(false, 160, [DocClass::UserDoc].into()).await;
    let err_doc_only = runtime_abilities::interactive(
        &po_local.registry,
        &personal_s2_ctx,
        personal_doc_only_sel,
        &ep_s2_ambig,
    )
    .await
    .err()
    .expect(
        "secondary Space without Skill consent must fail before scanning secondary Space abilities",
    );
    assert_eq!(err_doc_only, PortError::Domain(DomainError::AccessDenied));

    // 5b. Secondary Space narrowed to `project_only`: `select_provider(project: None)` fails
    // before scanning `shared/.abilities/` (never returning `InvalidState` from `shared/.abilities/`).
    revoke_att(false, 164).await;
    set_att_classes(true, 166, [DocClass::UserDoc, DocClass::Skill].into()).await;
    let err_proj_only = runtime_abilities::interactive(
        &po_local.registry,
        &personal_s2_ctx,
        personal_doc_only_sel,
        &ep_s2_ambig,
    )
    .await
    .err()
    .expect("secondary Space narrowed to project_only must fail before scanning secondary Space abilities");
    assert_eq!(
        err_proj_only,
        PortError::Domain(DomainError::Provider {
            error: notarium_core::ports::ProviderErrorCode::Unavailable,
        })
    );

    // 5c. Secondary Space with no attachment at all: `select_provider` fails before scanning `shared/.abilities/`.
    revoke_att(true, 170).await;
    let err_unconsented = runtime_abilities::interactive(
        &po_local.registry,
        &personal_s2_ctx,
        personal_doc_only_sel,
        &ep_s2_ambig,
    )
    .await
    .err()
    .expect("unconsented secondary Space must fail before scanning secondary Space abilities");
    assert_eq!(
        err_unconsented,
        PortError::Domain(DomainError::Provider {
            error: notarium_core::ports::ProviderErrorCode::Unavailable,
        })
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_instance_space_taint_admin_and_keeper() {
    Box::pin(instance_space_taint_admin_and_keeper(false)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_instance_space_taint_admin_and_keeper() {
    Box::pin(instance_space_taint_admin_and_keeper(true)).await;
}
