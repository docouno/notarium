#[allow(dead_code)]
#[path = "support/provider.rs"]
mod provider;
#[allow(dead_code)]
mod support;

use notarium_control::{
    outbound::{NetworkPolicy, OutboundTransport},
    service::{
        AuthenticationMode,
        provider::{ProviderConfig, ProviderService},
    },
};
use notarium_core::{
    DomainError,
    auth::*,
    classes::{AbilityKind, DocClass},
    error::{PortError, ValidationReason},
    ids::*,
    model::{FolderRef, Lifecycle, NoteRef},
    ports::{control::*, *},
};
use provider::*;
use std::{collections::BTreeSet, sync::Arc};
use support::*;

async fn instance_space_and_ability_mutes(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "abilities_mutes_instance").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();

    let boot = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new("owner-pass-123".into())),
            },
        )
        .await
        .unwrap();
    let owner_token = boot.session.unwrap().token;
    let owner_auth = service
        .resolve(evidence(AuthEvidenceKind::Session, owner_token.expose()))
        .await
        .unwrap();
    let owner_id = owner_auth.principal().clone();
    let owner_ctx = AccountContext::new(owner_auth.clone(), budget());

    // 1. Bootstrap provisioned singleton Instance Space without space_members row.
    let instance_space = owner_auth
        .instance_space()
        .expect("bootstrap must create singleton Instance Space")
        .clone();
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM instance_space WHERE singleton=1")
            .await,
        1
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM space_members m JOIN instance_space i ON i.space_id=m.space_id")
            .await,
        0,
        "Instance Space must never have space_members rows"
    );
    let admin_inst_grant = owner_auth.spaces().get(&instance_space).unwrap();
    assert_eq!(admin_inst_grant.role, SpaceRole::Editor);
    assert_eq!(
        admin_inst_grant.read_classes,
        BTreeSet::from([DocClass::Skill])
    );
    assert_eq!(
        admin_inst_grant.write_classes,
        BTreeSet::from([DocClass::Skill])
    );

    // 2. Non-admin active account gets read-only Skill grant on Instance Space.
    let created_peer = service
        .create_account(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 1, ControlRevision::ZERO),
                input: NewAccount {
                    username: "peer".into(),
                    email: None,
                    display_name: "Peer".into(),
                },
            },
        )
        .await
        .unwrap();
    let peer_id = created_peer.value.id.clone();
    let invite = service
        .issue_one_time(
            owner_ctx.clone(),
            IssueOneTime {
                account: peer_id.clone(),
                purpose: OneTimePurpose::Invite,
                expected: created_peer.value.revision,
            },
        )
        .await
        .unwrap();
    let peer_session = service
        .consume_one_time(
            budget(),
            ConsumeOneTime {
                token: invite.value.token,
                purpose: OneTimePurpose::Invite,
                password: SecretString::new("peer-pass-123".into()),
            },
        )
        .await
        .unwrap();
    let peer_auth = service
        .resolve(evidence(
            AuthEvidenceKind::Session,
            peer_session.token.expose(),
        ))
        .await
        .unwrap();
    assert_eq!(peer_auth.instance_space(), Some(&instance_space));
    let peer_inst_grant = peer_auth.spaces().get(&instance_space).unwrap();
    assert_eq!(peer_inst_grant.role, SpaceRole::Viewer);
    assert_eq!(
        peer_inst_grant.read_classes,
        BTreeSet::from([DocClass::Skill])
    );
    assert!(peer_inst_grant.write_classes.is_empty());

    // 3. Instance Space rejects lifecycle archive and membership changes.
    let spaces_page = service
        .list_spaces(
            owner_ctx.clone(),
            ControlPageRequest::new(50, None).unwrap(),
        )
        .await
        .unwrap();
    let inst_accessible = spaces_page
        .items
        .iter()
        .find(|s| s.space.id == instance_space)
        .expect("Instance Space visible in list_spaces");
    assert_eq!(inst_accessible.space.kind, SpaceKind::Instance);
    let inst_ctx = SpaceContext::new(
        owner_auth.clone(),
        inst_accessible.history.clone(),
        budget(),
    )
    .unwrap();
    assert!(matches!(
        service
            .change_space_lifecycle(
                inst_ctx.clone(),
                SpaceLifecycleChange {
                    command: CommandKey::from_bytes([10; 16]),
                    lifecycle: SpaceLifecycle::Archived,
                    expected: ControlRevision::ZERO,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        service
            .change_membership(
                inst_ctx,
                MembershipChange {
                    command: CommandKey::from_bytes([11; 16]),
                    member: peer_id.clone(),
                    role: Some(SpaceRole::Editor),
                    expected: ControlRevision::ZERO,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    // 4. Ability mutes: System and Note identities, idempotency, authority boundaries, per-owner isolation.
    let shared = service
        .create_space(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 3, created_peer.revision),
                input: CreateSpace {
                    id: SpaceId::from_bytes([50; 16]),
                    kind: SpaceKind::Shared,
                    name: "Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let shared_space = shared.value.space.id.clone();
    let owner_auth = service
        .resolve(evidence(AuthEvidenceKind::Session, owner_token.expose()))
        .await
        .unwrap();
    let owner_ctx = AccountContext::new(owner_auth.clone(), budget());

    let sys_id = AbilityIdentity::System {
        name: "research".into(),
    };
    let space_note = NoteRef {
        space_id: shared_space.clone(),
        note_id: NoteId::from_bytes([51; 16]),
    };
    let note_id = AbilityIdentity::Note {
        note: space_note.clone(),
    };
    let inst_note_id = AbilityIdentity::Note {
        note: NoteRef {
            space_id: instance_space.clone(),
            note_id: NoteId::from_bytes([52; 16]),
        },
    };

    assert!(
        service
            .list_ability_mutes(owner_ctx.clone())
            .await
            .unwrap()
            .is_empty()
    );

    let mute_sys = AccountMutation {
        identity: command(&owner_id, &owner_id, 20, shared.revision),
        input: SetAbilityMute {
            ability: sys_id.clone(),
            muted: true,
            expected: None,
        },
    };
    let c1 = service
        .set_ability_mute(owner_ctx.clone(), mute_sys.clone())
        .await
        .unwrap();
    // Idempotent replay succeeds.
    let replay = service
        .set_ability_mute(owner_ctx.clone(), mute_sys)
        .await
        .unwrap();
    assert_eq!(replay.revision, c1.revision);

    let c2 = service
        .set_ability_mute(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 21, c1.revision),
                input: SetAbilityMute {
                    ability: note_id.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let c3 = service
        .set_ability_mute(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 22, c2.revision),
                input: SetAbilityMute {
                    ability: inst_note_id.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();

    let mutes = service.list_ability_mutes(owner_ctx.clone()).await.unwrap();
    assert_eq!(
        mutes,
        BTreeSet::from([sys_id.clone(), note_id.clone(), inst_note_id.clone()])
    );

    // Peer has empty mutes (owner isolation) and can mute an Instance skill for themselves.
    let peer_ctx = AccountContext::new(peer_auth.clone(), budget());
    assert!(
        service
            .list_ability_mutes(peer_ctx.clone())
            .await
            .unwrap()
            .is_empty()
    );
    let peer_mute = service
        .set_ability_mute(
            peer_ctx.clone(),
            AccountMutation {
                identity: command(&peer_id, &peer_id, 23, peer_session.account.revision),
                input: SetAbilityMute {
                    ability: inst_note_id.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    assert!(peer_mute.value.muted);
    // Peer cannot mute a note in a Space they do not have access to.
    assert!(matches!(
        service
            .set_ability_mute(
                peer_ctx.clone(),
                AccountMutation {
                    identity: command(&peer_id, &peer_id, 24, peer_mute.revision),
                    input: SetAbilityMute {
                        ability: note_id.clone(),
                        muted: true,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    // PAT without ability_write cannot mute; PAT narrowed to Personal Space cannot mute System or Shared Space ability.
    let pat_no_aw = service
        .create_pat(
            owner_ctx.clone(),
            CreatePat {
                name: "no-aw".into(),
                scope: BearerScope::Write,
                ability_write: false,
                selected_spaces: None,
                expires_at_ms: None,
                expected: c3.revision,
            },
        )
        .await
        .unwrap();
    let pat_no_aw_auth = service
        .resolve(evidence(
            AuthEvidenceKind::Pat,
            pat_no_aw.value.token.expose(),
        ))
        .await
        .unwrap();
    assert!(matches!(
        service
            .set_ability_mute(
                AccountContext::new(pat_no_aw_auth, budget()),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, 26, pat_no_aw.revision),
                    input: SetAbilityMute {
                        ability: sys_id.clone(),
                        muted: false,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));

    let personal_space = boot.account.personal_space.unwrap();
    // Creating an ability-write PAT without Cap::AbilityWrite fails closed.
    assert!(matches!(
        service
            .create_pat(
                owner_ctx.clone(),
                CreatePat {
                    name: "personal-aw-rejected".into(),
                    scope: BearerScope::Write,
                    ability_write: true,
                    selected_spaces: Some(vec![personal_space.clone()]),
                    expires_at_ms: None,
                    expected: pat_no_aw.revision,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));
    let mut owner_aw_ev = evidence(AuthEvidenceKind::Session, owner_token.expose());
    owner_aw_ev.evidence = owner_aw_ev.evidence.with_ability_write();
    let owner_aw_ctx = AccountContext::new(service.resolve(owner_aw_ev).await.unwrap(), budget());
    let pat_personal_aw = service
        .create_pat(
            owner_aw_ctx,
            CreatePat {
                name: "personal-aw".into(),
                scope: BearerScope::Write,
                ability_write: true,
                selected_spaces: Some(vec![personal_space.clone()]),
                expires_at_ms: None,
                expected: pat_no_aw.revision,
            },
        )
        .await
        .unwrap();
    let pat_personal_auth = service
        .resolve(evidence(
            AuthEvidenceKind::Pat,
            pat_personal_aw.value.token.expose(),
        ))
        .await
        .unwrap();
    // Narrowed PAT retains read-only Instance Space access, but cannot mutate Instance Space or mute System/Shared.
    assert_eq!(pat_personal_auth.instance_space(), Some(&instance_space));
    let pat_inst_grant = pat_personal_auth.spaces().get(&instance_space).unwrap();
    assert_eq!(pat_inst_grant.role, SpaceRole::Viewer);
    assert!(pat_inst_grant.write_classes.is_empty());
    assert!(matches!(
        service
            .set_ability_mute(
                AccountContext::new(pat_personal_auth.clone(), budget()),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, 28, pat_personal_aw.revision),
                    input: SetAbilityMute {
                        ability: sys_id.clone(),
                        muted: false,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));
    assert!(matches!(
        service
            .set_ability_mute(
                AccountContext::new(pat_personal_auth.clone(), budget()),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, 29, pat_personal_aw.revision),
                    input: SetAbilityMute {
                        ability: note_id.clone(),
                        muted: false,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    // Space-narrowed PAT and project-pinned caller must NOT mutate account-wide Instance mutes.
    assert!(matches!(
        service
            .set_ability_mute(
                AccountContext::new(pat_personal_auth, budget()),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, 31, pat_personal_aw.revision),
                    input: SetAbilityMute {
                        ability: inst_note_id.clone(),
                        muted: false,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));
    let proj_pinned_auth = owner_ctx
        .auth()
        .restrict_to_project(&FolderRef {
            space_id: personal_space.clone(),
            folder_id: FolderId::from_bytes([0x66; 16]),
        })
        .unwrap();
    assert!(matches!(
        service
            .set_ability_mute(
                AccountContext::new(proj_pinned_auth, budget()),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, 32, pat_personal_aw.revision),
                    input: SetAbilityMute {
                        ability: inst_note_id.clone(),
                        muted: false,
                        expected: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));

    // Unmute works cleanly.
    let c_unmute = service
        .set_ability_mute(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 30, pat_personal_aw.revision),
                input: SetAbilityMute {
                    ability: sys_id.clone(),
                    muted: false,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    assert!(!c_unmute.value.muted);
    let mutes_after = service.list_ability_mutes(owner_ctx.clone()).await.unwrap();
    assert_eq!(mutes_after, BTreeSet::from([note_id.clone(), inst_note_id]));

    // Both the Space-scope skill and the nested project's skill have the
    // root project as a physical ancestor. Its pin must hide both mutes.
    let p1 = FolderRef {
        space_id: shared_space.clone(),
        folder_id: FolderId::from_bytes([0x71; 16]),
    };
    let p2 = FolderRef {
        space_id: shared_space.clone(),
        folder_id: FolderId::from_bytes([0x72; 16]),
    };
    let p1_note = NoteRef {
        space_id: shared_space.clone(),
        note_id: NoteId::from_bytes([0x73; 16]),
    };
    let p2_note = NoteRef {
        space_id: shared_space.clone(),
        note_id: NoteId::from_bytes([0x74; 16]),
    };
    {
        let mut notes = fixture.catalog.note_entries.lock().unwrap();
        for (nref, project, ancestors) in [
            (
                &p1_note,
                Some(p1.folder_id.clone()),
                vec![p1.folder_id.clone()],
            ),
            (
                &p2_note,
                Some(p2.folder_id.clone()),
                vec![p2.folder_id.clone(), p1.folder_id.clone()],
            ),
            (
                &space_note,
                None,
                vec![FolderId::from_bytes([0x75; 16]), p1.folder_id.clone()],
            ),
        ] {
            notes.insert(
                (shared_space.clone(), nref.note_id.clone()),
                CatalogNote {
                    reference: nref.clone(),
                    lifecycle: Lifecycle::Active,
                    facts: ResourceFacts {
                        space: shared.value.space.clone(),
                        class: DocClass::Skill,
                        project,
                        ancestor_folders: ancestors,
                        space_ability: false,
                        folder_write_locked: false,
                        note: Some(nref.note_id.clone()),
                    },
                    fixed_memory: false,
                },
            );
        }
    }
    let p1_mute_id = AbilityIdentity::Note {
        note: p1_note.clone(),
    };
    let p2_mute_id = AbilityIdentity::Note {
        note: p2_note.clone(),
    };
    let c_p1_mute = service
        .set_ability_mute(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 33, c_unmute.revision),
                input: SetAbilityMute {
                    ability: p1_mute_id.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let c_p2_mute = service
        .set_ability_mute(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 34, c_p1_mute.revision),
                input: SetAbilityMute {
                    ability: p2_mute_id.clone(),
                    muted: true,
                    expected: None,
                },
            },
        )
        .await
        .unwrap();
    let p1_pinned =
        AccountContext::new(owner_ctx.auth().restrict_to_project(&p1).unwrap(), budget());
    let p1_mutes = service.list_ability_mutes(p1_pinned).await.unwrap();
    assert!(
        p1_mutes.contains(&p1_mute_id),
        "project-pinned caller must see muted ability note inside its own project: {p1_mutes:?}"
    );
    assert!(!p1_mutes.contains(&p2_mute_id));
    assert!(!p1_mutes.contains(&note_id));

    // Moving a containing folder can change an ability's scope without
    // changing the note revision. Check the scope under the canonical pin.
    let revision = RevisionId::from_bytes([0x76; 16]);
    let mut skill = AbilitySummary {
        reference: AbilityRef {
            identity: p1_mute_id.clone(),
            scope: AbilityScope::Project(p2.clone()),
            revision: revision.clone(),
        },
        kind: AbilityKind::Skill,
        name: "test-skill".into(),
        description: None,
        healthy: true,
        lifecycle: Lifecycle::Active,
        skill_links: vec![],
        metadata: None,
    };
    let request = AccountMutation {
        identity: command(&owner_id, &owner_id, 35, c_p2_mute.revision),
        input: SetAbilityMute {
            ability: p1_mute_id,
            muted: false,
            expected: Some(AbilityVersion {
                scope: AbilityScope::Project(p1.clone()),
                revision,
            }),
        },
    };
    let unmute = || service.set_ability_mute(owner_ctx.clone(), request.clone());
    let entries = &fixture.catalog.ability_entries;
    entries.lock().unwrap().push(skill.clone());
    assert!(matches!(
        unmute().await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    skill.reference.scope = AbilityScope::Project(p1);
    entries.lock().unwrap().push(skill.clone());
    let receipt = unmute().await.unwrap();
    assert!(!receipt.value.muted);

    skill.reference.revision = RevisionId::from_bytes([0x77; 16]);
    entries.lock().unwrap().push(skill.clone());
    assert_eq!(unmute().await.unwrap().revision, receipt.revision);
    skill.reference.scope = AbilityScope::Project(p2);
    entries.lock().unwrap().push(skill);
    assert!(matches!(
        unmute().await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    // An active note outside any ability directory is different from deletion.
    entries.lock().unwrap().clear();
    assert!(matches!(
        unmute().await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));
    fixture
        .catalog
        .note_entries
        .lock()
        .unwrap()
        .get_mut(&(p1_note.space_id, p1_note.note_id))
        .unwrap()
        .lifecycle = Lifecycle::Trashed;
    assert_eq!(unmute().await.unwrap().revision, receipt.revision);

    // Pure replay of `set_ability_mute` with `expected: Some(...)` must report
    // `CommitEffect::NotCommitted` when `check_mute_replay` hits a deadline.
    fixture
        .catalog
        .ability_tip_gate
        .enabled
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut short_budget = budget();
    short_budget.remaining = std::time::Duration::from_millis(250);
    let short_ctx = AccountContext::new(owner_auth.clone(), short_budget);
    let mut replay_fut = std::pin::pin!(service.set_ability_mute(short_ctx, request.clone()));
    tokio::select! {
        permit = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fixture.catalog.ability_tip_gate.entered.acquire(),
        ) => {
            permit
                .expect("timed out waiting for check_mute_replay to enter ability_tip_gate")
                .unwrap()
                .forget();
        }
        early = &mut replay_fut => {
            panic!("check_mute_replay exited before entering ability_tip_gate: {early:?}");
        }
    }
    let replay_err = replay_fut
        .await
        .expect_err("expired deadline during check_mute_replay must fail");
    fixture.catalog.ability_tip_gate.release.add_permits(1);
    assert!(
        matches!(
            replay_err,
            PortError::DeadlineExceeded(ref failure)
                if failure.effect() == notarium_core::error::CommitEffect::NotCommitted
        ),
        "pure replay check_mute_replay timeout must report CommitEffect::NotCommitted, got {replay_err:?}"
    );

    // Strict DTO deserialization: `SetAbilityMute`, `StartEpisode`, and `MembershipResult`
    // require explicit optional fields (`null` allowed, omission rejected) and reject
    // unknown fields across nested types (`NoteRef`, `FolderRef`, `AbilityRef`, `AbilityScope`).
    assert!(
        serde_json::from_str::<SetAbilityMute>(
            r#"{"ability":{"kind":"system","name":"helper"},"muted":true}"#
        )
        .is_err(),
        "SetAbilityMute must reject JSON omitting expected"
    );
    let explicit_null: SetAbilityMute = serde_json::from_str(
        r#"{"ability":{"kind":"system","name":"helper"},"muted":true,"expected":null}"#,
    )
    .expect("SetAbilityMute must accept explicit expected: null");
    assert!(explicit_null.expected.is_none());
    assert!(
        serde_json::from_str::<SetAbilityMute>(
            r#"{"ability":{"kind":"system","name":"helper","extra":1},"muted":true,"expected":null}"#
        )
        .is_err(),
        "AbilityIdentity must reject unknown fields"
    );
    let synthetic_space = SpaceId::from_bytes([6; 16]);
    let note_ref_json = serde_json::to_string(&NoteRef {
        space_id: synthetic_space.clone(),
        note_id: NoteId::from_bytes([7; 16]),
    })
    .unwrap();
    let note_with_extra = note_ref_json.replacen('}', r#","extra":1}"#, 1);
    assert!(
        serde_json::from_str::<SetAbilityMute>(&format!(
            r#"{{"ability":{{"kind":"note","note":{note_with_extra}}},"muted":true,"expected":null}}"#
        ))
        .is_err(),
        "nested NoteRef inside AbilityIdentity::Note must reject unknown fields"
    );
    let base_mute_with_expected = SetAbilityMute {
        ability: AbilityIdentity::System {
            name: "helper".into(),
        },
        muted: true,
        expected: Some(AbilityVersion {
            scope: AbilityScope::Project(FolderRef {
                space_id: synthetic_space.clone(),
                folder_id: FolderId::from_bytes([8; 16]),
            }),
            revision: notarium_core::ids::RevisionId::from_bytes([10; 16]),
        }),
    };
    let mute_val = serde_json::to_value(&base_mute_with_expected).unwrap();
    serde_json::from_value::<SetAbilityMute>(mute_val.clone())
        .expect("valid base SetAbilityMute with AbilityVersion must round-trip");
    let mut mute_extra_folder = mute_val;
    mute_extra_folder["expected"]["scope"]["Project"]
        .as_object_mut()
        .unwrap()
        .insert("extra".into(), serde_json::json!(1));
    assert!(
        serde_json::from_value::<SetAbilityMute>(mute_extra_folder).is_err(),
        "nested FolderRef inside AbilityScope::Project must reject unknown fields"
    );

    let base_start_ep = StartEpisode {
        selector: EpisodeSelector::Id(EpisodeId::from_bytes([11; 16])),
        active_role: None,
        project_hint: None,
        expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
    };
    let start_ep_val = serde_json::to_value(&base_start_ep).unwrap();
    serde_json::from_value::<StartEpisode>(start_ep_val.clone())
        .expect("valid base StartEpisode must round-trip");
    let mut start_missing_role = start_ep_val.clone();
    start_missing_role
        .as_object_mut()
        .unwrap()
        .remove("active_role");
    assert!(
        serde_json::from_value::<StartEpisode>(start_missing_role).is_err(),
        "StartEpisode must reject JSON omitting active_role"
    );
    let mut start_missing_hint = start_ep_val;
    start_missing_hint
        .as_object_mut()
        .unwrap()
        .remove("project_hint");
    assert!(
        serde_json::from_value::<StartEpisode>(start_missing_hint).is_err(),
        "StartEpisode must reject JSON omitting project_hint"
    );
    let base_egress = notarium_core::ports::BranchEgressScope::default();
    let egress_val = serde_json::to_value(&base_egress).unwrap();
    serde_json::from_value::<notarium_core::ports::BranchEgressScope>(egress_val.clone())
        .expect("valid BranchEgressScope must round-trip");
    let mut egress_typo = egress_val;
    egress_typo
        .as_object_mut()
        .unwrap()
        .insert("skill_space".into(), serde_json::json!([synthetic_space]));
    assert!(
        serde_json::from_value::<notarium_core::ports::BranchEgressScope>(egress_typo).is_err(),
        "BranchEgressScope must reject unknown fields such as typo key skill_space"
    );
    let member_id = PrincipalId::from_bytes([9; 16]);
    assert!(
        serde_json::from_str::<MembershipResult>(&format!(
            r#"{{"space":"{synthetic_space}","member":"{member_id}"}}"#,
        ))
        .is_err(),
        "MembershipResult must reject JSON omitting role"
    );
    let explicit_removed: MembershipResult = serde_json::from_str(&format!(
        r#"{{"space":"{synthetic_space}","member":"{member_id}","role":null}}"#,
    ))
    .expect("MembershipResult must accept explicit role: null");
    assert!(explicit_removed.role.is_none());

    fixture.close().await;
}

async fn narrow_auth_for_provider_enforces_single_tx_ceilings(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "narrow_provider_auth").await;
    let keys = keyring(&mut fixture).await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let provider = ProviderService::new(
        service.clone(),
        keys,
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        Arc::new(NoEgress),
        ProviderConfig::default(),
    )
    .unwrap();

    let boot = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new("owner-pass-123".into())),
            },
        )
        .await
        .unwrap();
    let token = boot.session.unwrap().token;
    let owner_auth = service
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    let owner_id = owner_auth.principal().clone();
    let personal_space = boot.account.personal_space.unwrap();
    let instance_space = owner_auth.instance_space().unwrap().clone();
    let owner_ctx = AccountContext::new(owner_auth.clone(), budget());

    // Create a Shared Space with one project and register a second unconsented Shared Space.
    let s1 = service
        .create_space(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 1, ControlRevision::ZERO),
                input: CreateSpace {
                    id: SpaceId::from_bytes([60; 16]),
                    kind: SpaceKind::Shared,
                    name: "ConsentedShared".into(),
                },
            },
        )
        .await
        .unwrap();
    let s2 = service
        .create_space(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 2, s1.revision),
                input: CreateSpace {
                    id: SpaceId::from_bytes([61; 16]),
                    kind: SpaceKind::Shared,
                    name: "UnconsentedShared".into(),
                },
            },
        )
        .await
        .unwrap();
    let proj_a = FolderRef {
        space_id: s1.value.space.id.clone(),
        folder_id: FolderId::from_bytes([70; 16]),
    };
    fixture.catalog.project_entries.lock().unwrap().insert(
        (proj_a.space_id.clone(), proj_a.folder_id.clone()),
        project_info(proj_a.clone(), "ProjA", "proj-a"),
    );

    let owner_auth = service
        .resolve(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    let owner_ctx = AccountContext::new(owner_auth.clone(), budget());

    // Create provider resource + completion model.
    let res_id = ProviderResourceId::from_bytes([80; 16]);
    let model_id = ModelProfileId::from_bytes([81; 16]);
    let c_res = provider
        .create_resource(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 3, s2.revision),
                input: ProviderResourceSpec {
                    id: res_id.clone(),
                    name: "p1".into(),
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
    let c_mod = provider
        .put_model(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 4, c_res.revision),
                input: PutProviderModel {
                    resource: res_id.clone(),
                    expected: c_res.value.revision,
                    model: ProviderModelSpec {
                        id: model_id.clone(),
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

    let consent_epoch = c_res.value.consent_epoch + 1;

    // Reject provider attachment targeting Instance Space.
    assert!(matches!(
        provider
            .request_attachment(
                owner_ctx.clone(),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, 5, c_mod.revision),
                    input: RequestProviderAttachment {
                        id: RequestId::from_bytes([90; 16]),
                        expected: None,
                        resource: res_id.clone(),
                        resource_consent_epoch: consent_epoch,
                        credential_consent_epoch: None,
                        target: ProviderAttachmentTarget::Space(instance_space.clone()),
                        consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                            classes: BTreeSet::from([DocClass::Skill]),
                        }),
                        expires_at_ms: None,
                    },
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    // DirectHuman cannot derive InAppProvider via narrow_auth_for_provider (AccessDenied).
    assert!(matches!(
        provider
            .narrow_auth_for_provider(
                owner_ctx.clone(),
                NarrowProviderAuth {
                    resource: res_id.clone(),
                    model: model_id.clone(),
                    primary_space: personal_space.clone(),
                    primary_project: None,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    let run_personal_ctx = AccountContext::new(
        owner_ctx
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([88; 16]),
                personal_space.clone(),
                ChatAudience::Personal,
                owner_ctx.auth().spaces().clone(),
            )
            .unwrap(),
        budget(),
    );
    let run_s1_ctx = AccountContext::new(
        owner_ctx
            .auth()
            .for_agent_run(
                AgentRunId::from_bytes([89; 16]),
                s1.value.space.id.clone(),
                ChatAudience::Personal,
                owner_ctx.auth().spaces().clone(),
            )
            .unwrap(),
        budget(),
    );

    // Before consent, narrow_auth_for_provider fails with ProviderConsentRequired.
    assert!(matches!(
        provider
            .narrow_auth_for_provider(
                run_personal_ctx.clone(),
                NarrowProviderAuth {
                    resource: res_id.clone(),
                    model: model_id.clone(),
                    primary_space: personal_space.clone(),
                    primary_project: None,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::ProviderConsentRequired
    ));

    // Consent Personal Space for UserDoc + Skill, and Shared S1 strictly for ProjA (UserDoc only).
    let c_p = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 6, c_mod.revision),
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([91; 16]),
                    expected: None,
                    resource: res_id.clone(),
                    resource_consent_epoch: consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: personal_space.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let c_s1_p = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 7, c_p.revision),
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([92; 16]),
                    expected: None,
                    resource: res_id.clone(),
                    resource_consent_epoch: consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: s1.value.space.id.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let s1_proj_att_id = RequestId::from_bytes([93; 16]);
    let c_s1_req = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 8, c_s1_p.revision),
                input: RequestProviderAttachment {
                    id: s1_proj_att_id.clone(),
                    expected: None,
                    resource: res_id.clone(),
                    resource_consent_epoch: consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Project(proj_a.clone()),
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let _c_s1_app = provider
        .approve_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 9, c_s1_req.revision),
                input: ApproveProviderAttachment {
                    id: s1_proj_att_id,
                    expected: c_s1_req.value.revision,
                    resource_consent_epoch: consent_epoch,
                    credential_consent_epoch: None,
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                },
            },
        )
        .await
        .unwrap();

    // Narrow with primary = Personal Space.
    // Under flat SpaceGrant semantics, project-only Shared Spaces (S1) are never admitted
    // as secondary Spaces when primary is a different Space.
    let narrowed = provider
        .narrow_auth_for_provider(
            run_personal_ctx.clone(),
            NarrowProviderAuth {
                resource: res_id.clone(),
                model: model_id.clone(),
                primary_space: personal_space.clone(),
                primary_project: None,
            },
        )
        .await
        .unwrap();
    assert!(narrowed.in_app_provider().is_some());
    assert!(narrowed.spaces().contains_key(&personal_space));
    assert!(narrowed.spaces().contains_key(&instance_space));
    assert!(
        !narrowed.spaces().contains_key(&s1.value.space.id),
        "project-only Shared Space must not be admitted as a secondary Space"
    );
    assert!(
        !narrowed.spaces().contains_key(&s2.value.space.id),
        "unconsented Shared Space must be dropped"
    );
    let p_grant = narrowed.spaces().get(&personal_space).unwrap();
    assert_eq!(
        p_grant.read_classes,
        BTreeSet::from([DocClass::UserDoc, DocClass::Skill])
    );

    // Narrow with primary = Shared S1 + ProjA (UserDoc only, NO Skill consent) admits S1
    // confined to ProjA and drops Instance Space!
    let narrowed_no_skill = provider
        .narrow_auth_for_provider(
            run_s1_ctx,
            NarrowProviderAuth {
                resource: res_id.clone(),
                model: model_id.clone(),
                primary_space: s1.value.space.id.clone(),
                primary_project: Some(proj_a.clone()),
            },
        )
        .await
        .unwrap();
    let s1_grant = narrowed_no_skill.spaces().get(&s1.value.space.id).unwrap();
    assert_eq!(s1_grant.project_root.as_ref(), Some(&proj_a.folder_id));
    assert_eq!(s1_grant.read_classes, BTreeSet::from([DocClass::UserDoc]));
    assert!(
        !narrowed_no_skill.spaces().contains_key(&instance_space),
        "Instance Space must be dropped when primary Space lacks DocClass::Skill consent"
    );

    // Register a second provider with both a Completion model and an Embedding model on Personal Space.
    let res2_id = ProviderResourceId::from_bytes([82; 16]);
    let model2_id = ModelProfileId::from_bytes([83; 16]);
    let embed_model_id = ModelProfileId::from_bytes([84; 16]);
    let c_res2 = provider
        .create_resource(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 10, _c_s1_app.revision),
                input: ProviderResourceSpec {
                    id: res2_id.clone(),
                    name: "p2".into(),
                    wire: ProviderWireKind::OpenaiCompatible,
                    base_url: "https://provider2.example/v1".into(),
                    credential: None,
                    headers: vec![],
                    limits: ProviderLimits::default(),
                    timeout_ms: 10_000,
                },
            },
        )
        .await
        .unwrap();
    let c_mod2 = provider
        .put_model(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 11, c_res2.revision),
                input: PutProviderModel {
                    resource: res2_id.clone(),
                    expected: c_res2.value.revision,
                    model: ProviderModelSpec {
                        id: model2_id.clone(),
                        wire_name: "gpt-escape".into(),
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
    let c_emb = provider
        .put_model(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 12, c_mod2.revision),
                input: PutProviderModel {
                    resource: res2_id.clone(),
                    expected: ControlRevision::new(1).unwrap(),
                    model: ProviderModelSpec {
                        id: embed_model_id.clone(),
                        wire_name: "embed-test".into(),
                        kind: ProviderModelKind::Embedding { dimension: 384 },
                        accounting: TokenAccountingProfile::ConservativeModelCapV1,
                        max_input_tokens: 8192,
                        max_output_tokens: 0,
                        tools: false,
                    },
                    default: false,
                },
            },
        )
        .await
        .unwrap();
    let consent2_epoch = c_res2.value.consent_epoch + 2;
    let _c_p2 = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 13, c_emb.revision),
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([94; 16]),
                    expected: None,
                    resource: res2_id.clone(),
                    resource_consent_epoch: consent2_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: personal_space.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();

    // `select_provider(Completion)` under InAppProvider must enforce pinned provider/model/project
    // and intersect `allowed_classes` with `primary_classes`, while `complete()` rejects InAppProvider
    // and `select_provider(Embedding)` stays allowed across providers.
    let personal_scope = fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get(&personal_space)
        .unwrap()
        .2
        .history
        .clone();
    let narrowed_space_ctx =
        SpaceContext::new(narrowed.clone(), personal_scope.clone(), budget()).unwrap();
    assert!(
        matches!(
            provider
                .select_provider(
                    narrowed_space_ctx.clone(),
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: Some(res2_id.clone()),
                        model: Some(model2_id.clone()),
                        project: None,
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "select_provider(Completion) must reject switching away from pinned InAppProvider resource"
    );
    assert!(
        matches!(
            provider
                .select_provider(
                    narrowed_space_ctx.clone(),
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: Some(res_id.clone()),
                        model: Some(model2_id.clone()),
                        project: None,
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "select_provider(Completion) must reject switching away from pinned InAppProvider model"
    );
    let userdoc_only_iap = narrowed
        .restrict_read_classes(&personal_space, &BTreeSet::from([DocClass::UserDoc]))
        .unwrap();
    let userdoc_only_sel = provider
        .select_provider(
            SpaceContext::new(userdoc_only_iap, personal_scope.clone(), budget()).unwrap(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(res_id.clone()),
                model: Some(model_id.clone()),
                project: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        userdoc_only_sel.policy.allowed_classes,
        BTreeSet::from([DocClass::UserDoc]),
        "select_provider(Completion) must intersect allowed_classes with InAppProvider primary_classes"
    );
    let complete_err = provider
        .complete(
            narrowed_space_ctx.clone(),
            CompletionRequest {
                intent: CommandKey::from_bytes([0x99; 16]),
                selection: userdoc_only_sel,
                messages: vec![],
                tools: vec![],
                budget: CompletionBudget {
                    max_input_tokens: 1024,
                    max_output_tokens: 128,
                    max_tool_calls: 0,
                },
            },
        )
        .await
        .err()
        .expect("ProviderService::complete must reject InAppProvider contexts");
    assert!(
        matches!(complete_err, PortError::Domain(DomainError::AccessDenied)),
        "expected AccessDenied for InAppProvider complete(), got {complete_err:?}"
    );
    let embed_sel = provider
        .select_provider(
            narrowed_space_ctx,
            SelectProvider {
                kind: PreferenceModelKind::Embedding,
                resource: Some(res2_id.clone()),
                model: Some(embed_model_id.clone()),
                project: None,
            },
        )
        .await
        .expect(
            "select_provider(Embedding) under InAppProvider must remain allowed across providers",
        );
    assert_eq!(embed_sel.provider, res2_id);
    assert_eq!(embed_sel.model, embed_model_id);

    // Primary Space project confinement, project-pinned callers passing `project: None`,
    // secondary Space class intersection + project confinement, and implicit default rejection.
    let personal_proj_ref = FolderRef {
        space_id: personal_space.clone(),
        folder_id: FolderId::from_bytes([77; 16]),
    };
    assert!(
        matches!(
            provider
                .select_provider(
                    SpaceContext::new(narrowed.clone(), personal_scope.clone(), budget()).unwrap(),
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: Some(res_id.clone()),
                        model: Some(model_id.clone()),
                        project: Some(personal_proj_ref),
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "Space-wide InAppProvider must reject passing an unpinned project to select_provider(Completion)"
    );
    let s1_scope = fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get(&s1.value.space.id)
        .unwrap()
        .2
        .history
        .clone();
    assert!(
        matches!(
            provider
                .select_provider(
                    SpaceContext::new(narrowed_no_skill.clone(), s1_scope.clone(), budget())
                        .unwrap(),
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: Some(res_id.clone()),
                        model: Some(model_id.clone()),
                        project: None,
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "project-pinned caller must be rejected when passing project: None to select_provider(Completion)"
    );
    assert!(
        matches!(
            provider
                .select_provider(
                    SpaceContext::new(narrowed_no_skill.clone(), s1_scope.clone(), budget())
                        .unwrap(),
                    SelectProvider {
                        kind: PreferenceModelKind::Embedding,
                        resource: Some(res2_id.clone()),
                        model: Some(embed_model_id.clone()),
                        project: None,
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "project-pinned caller must be rejected when passing project: None to select_provider(Embedding)"
    );
    let pinned_s1_ok = provider
        .select_provider(
            SpaceContext::new(narrowed_no_skill.clone(), s1_scope.clone(), budget()).unwrap(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(res_id.clone()),
                model: Some(model_id.clone()),
                project: Some(proj_a.clone()),
            },
        )
        .await
        .expect("project-pinned InAppProvider must allow select_provider(Completion) on its pinned project");
    assert_eq!(pinned_s1_ok.project, Some(proj_a.clone()));
    assert_eq!(
        pinned_s1_ok.policy.allowed_classes,
        BTreeSet::from([DocClass::UserDoc])
    );

    // Consent Shared S2 Space-wide for `{UserDoc, Skill}` and verify secondary Space confinement
    // + monotonic `read_classes` intersection in `select_provider(Completion)`.
    let c_s2_p = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 14, _c_p2.revision),
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([95; 16]),
                    expected: None,
                    resource: res_id.clone(),
                    resource_consent_epoch: consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: s2.value.space.id.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let s2_att_id = RequestId::from_bytes([96; 16]);
    let c_s2_req = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 15, c_s2_p.revision),
                input: RequestProviderAttachment {
                    id: s2_att_id.clone(),
                    expected: None,
                    resource: res_id.clone(),
                    resource_consent_epoch: consent_epoch,
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Space(s2.value.space.id.clone()),
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let c_s2_app = provider
        .approve_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 16, c_s2_req.revision),
                input: ApproveProviderAttachment {
                    id: s2_att_id.clone(),
                    expected: c_s2_req.value.revision,
                    resource_consent_epoch: consent_epoch,
                    credential_consent_epoch: None,
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc, DocClass::Skill]),
                    }),
                },
            },
        )
        .await
        .unwrap();
    let narrowed_with_s2 = provider
        .narrow_auth_for_provider(
            run_personal_ctx.clone(),
            NarrowProviderAuth {
                resource: res_id.clone(),
                model: model_id.clone(),
                primary_space: personal_space.clone(),
                primary_project: None,
            },
        )
        .await
        .unwrap();
    let s2_scope = fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get(&s2.value.space.id)
        .unwrap()
        .2
        .history
        .clone();
    let s2_proj = FolderRef {
        space_id: s2.value.space.id.clone(),
        folder_id: FolderId::from_bytes([78; 16]),
    };
    let s2_narrowed_classes = narrowed_with_s2
        .restrict_read_classes(&s2.value.space.id, &BTreeSet::from([DocClass::UserDoc]))
        .unwrap();
    let s2_sel = provider
        .select_provider(
            SpaceContext::new(s2_narrowed_classes, s2_scope.clone(), budget()).unwrap(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: Some(res_id.clone()),
                model: Some(model_id.clone()),
                project: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        s2_sel.policy.allowed_classes,
        BTreeSet::from([DocClass::UserDoc]),
        "select_provider(Completion) on secondary Space must intersect allowed_classes with grant.read_classes"
    );
    assert!(
        matches!(
            provider
                .select_provider(
                    SpaceContext::new(narrowed_with_s2.clone(), s2_scope.clone(), budget())
                        .unwrap(),
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: Some(res_id.clone()),
                        model: Some(model_id.clone()),
                        project: Some(s2_proj.clone()),
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "select_provider(Completion) on secondary Space must reject project-scoped requests"
    );
    let s2_pinned_secondary = narrowed_with_s2.restrict_to_project(&s2_proj).unwrap();
    assert!(
        matches!(
            provider
                .select_provider(
                    SpaceContext::new(s2_pinned_secondary, s2_scope.clone(), budget()).unwrap(),
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: Some(res_id.clone()),
                        model: Some(model_id.clone()),
                        project: Some(s2_proj.clone()),
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "select_provider(Completion) on secondary Space must reject project-pinned secondary grants"
    );
    // Implicit default resolution (`resource: None, model: None`) pointing to a non-pinned provider must fail.
    let c_pref = provider
        .set_preference(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 17, c_s2_app.revision),
                input: SetProviderPreference {
                    kind: PreferenceModelKind::Completion,
                    scope: ProviderPreferenceScope::Personal,
                    resource: res2_id.clone(),
                    model: model2_id.clone(),
                },
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(
            provider
                .select_provider(
                    SpaceContext::new(narrowed.clone(), personal_scope, budget()).unwrap(),
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: None,
                        model: None,
                        project: None,
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "implicit default select_provider(Completion) must reject resolving to a non-pinned provider"
    );

    // `start_or_resume_episode` must refuse binding `active_role` when resuming a `ProjectUnavailable` episode.
    let resume_role = AbilityRef {
        identity: AbilityIdentity::System {
            name: "research".into(),
        },
        scope: AbilityScope::System,
        revision: RevisionId::from_bytes([0xE2; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: resume_role.clone(),
            kind: notarium_core::classes::AbilityKind::Role,
            name: "research".into(),
            description: None,
            lifecycle: notarium_core::model::Lifecycle::Active,
            healthy: true,
            skill_links: vec![],
            metadata: None,
        });
    let ep_id = EpisodeId::from_bytes([0xE1; 16]);
    let c_ep = service
        .start_or_resume_episode(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 18, c_pref.revision),
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: ep_id.clone(),
                        name: Some("resume-proj-unavailable".into()),
                    },
                    project_hint: Some(proj_a.clone()),
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    fixture
        .catalog
        .project_entries
        .lock()
        .unwrap()
        .remove(&(proj_a.space_id.clone(), proj_a.folder_id.clone()));
    let resume_err = service
        .start_or_resume_episode(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 19, c_ep.revision),
                input: StartEpisode {
                    selector: EpisodeSelector::Id(ep_id),
                    project_hint: None,
                    active_role: Some(resume_role),
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await;
    assert!(
        matches!(
            resume_err,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "start_or_resume_episode must reject binding active_role onto a ProjectUnavailable episode, got {resume_err:?}"
    );

    // `query_disclosure` must reject ProposalRead, SearchIndexing, and revoked credentials
    // BEFORE probing `catalog.folder(...)` for an unknown folder id.
    let unseeded_folder = FolderId::from_bytes([0xFE; 16]);
    let proposal_ro = EngineAuthContext::for_proposal_human(
        owner_ctx.auth(),
        VerifiedHuman::attest(
            owner_ctx.auth().principal().clone(),
            owner_ctx.auth().grant().clone(),
            owner_ctx.auth().spaces().clone(),
            false,
        )
        .with_human_management(true)
        .with_credential(owner_ctx.auth().credential().cloned().unwrap()),
        ProposalHumanAccess::ReadOnly,
    )
    .unwrap();
    assert!(
        matches!(
            provider
                .query_disclosure(
                    SpaceContext::new(proposal_ro, s1_scope.clone(), budget()).unwrap(),
                    res2_id.clone(),
                    embed_model_id.clone(),
                    Some(proj_a.clone()),
                    Some(unseeded_folder.clone()),
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "query_disclosure must reject ProposalRead before probing catalog.folder"
    );
    let search_idx = EngineAuthContext::for_search_indexing(
        owner_id.clone(),
        owner_ctx.auth().grant().clone(),
        s1.value.space.id.clone(),
        res2_id.clone(),
    );
    assert!(
        matches!(
            provider
                .query_disclosure(
                    SpaceContext::new(search_idx, s1_scope.clone(), budget()).unwrap(),
                    res2_id.clone(),
                    embed_model_id.clone(),
                    Some(proj_a.clone()),
                    Some(unseeded_folder.clone()),
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "query_disclosure must reject SearchIndexing before probing catalog.folder"
    );
    // Empty `read_classes` Space hiding across `list_projects`, `provider/*`, and `set_ability_mute`,
    // plus skipping concurrently hidden Spaces in `list_projects`.
    {
        let mut projects = fixture.catalog.project_entries.lock().unwrap();
        projects.insert(
            (proj_a.space_id.clone(), proj_a.folder_id.clone()),
            project_info(proj_a.clone(), "ProjA", "proj-a"),
        );
        projects.insert(
            (s2_proj.space_id.clone(), s2_proj.folder_id.clone()),
            project_info(s2_proj.clone(), "ProjS2", "proj-s2"),
        );
    }
    let empty_s2_auth = owner_ctx
        .auth()
        .restrict_read_classes(&s2.value.space.id, &BTreeSet::new())
        .unwrap();
    let empty_s2_ctx = AccountContext::new(empty_s2_auth.clone(), budget());
    let listed = service
        .list_projects(
            empty_s2_ctx.clone(),
            ProjectVisibility::ActiveOnly,
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .expect("list_projects must skip empty-read_classes Space instead of failing");
    assert!(
        listed.items.iter().any(|p| p.folder == proj_a),
        "list_projects must still return projects from readable Spaces"
    );
    assert!(
        !listed
            .items
            .iter()
            .any(|p| p.folder.space_id == s2.value.space.id),
        "list_projects must omit projects from empty-read_classes Spaces"
    );
    // Concurrently archived Space in catalog must be skipped by `list_projects`, not abort listing.
    {
        let mut entries = fixture.catalog.entries.lock().unwrap();
        entries
            .get_mut(&s1.value.space.id)
            .unwrap()
            .2
            .space
            .lifecycle = SpaceLifecycle::Archived;
    }
    let skipped_archived = service
        .list_projects(
            owner_ctx.clone(),
            ProjectVisibility::ActiveOnly,
            ControlPageRequest::new(10, None).unwrap(),
        )
        .await
        .expect("list_projects must skip concurrently archived Space");
    assert!(
        skipped_archived.items.iter().any(|p| p.folder == s2_proj),
        "list_projects must continue past hidden Space to return remaining active projects"
    );
    assert!(
        !skipped_archived
            .items
            .iter()
            .any(|p| p.folder.space_id == s1.value.space.id)
    );
    {
        let mut entries = fixture.catalog.entries.lock().unwrap();
        entries
            .get_mut(&s1.value.space.id)
            .unwrap()
            .2
            .space
            .lifecycle = SpaceLifecycle::Active;
    }
    // `EngineAuthContext::restrict_read_classes(..., empty)` drops the Space from
    // `auth.spaces()` and marks `spaces_narrowed`, so `SpaceContext::new` rejects it
    // directly and `provider/*` hides it uniformly.
    assert!(
        !empty_s2_auth.spaces().contains_key(&s2.value.space.id)
            && empty_s2_auth.is_space_narrowed(),
        "empty read_classes must drop the Space from auth.spaces() and mark spaces_narrowed"
    );
    assert!(
        matches!(
            SpaceContext::new(empty_s2_auth.clone(), s2_scope, budget()),
            Err(DomainError::ResourceNotFound)
        ),
        "SpaceContext::new must reject dropped empty-read_classes Space"
    );
    assert!(
        matches!(
            provider
                .list_attachments(
                    empty_s2_ctx.clone(),
                    res_id.clone(),
                    ControlPageRequest::new(20, None).unwrap(),
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "list_attachments must reject space-narrowed empty-read_classes context"
    );
    assert!(
        matches!(
            provider
                .inspect_attachment(empty_s2_ctx.clone(), s2_att_id)
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "inspect_attachment must reject space-narrowed empty-read_classes context"
    );
    assert!(
        matches!(
            provider
                .set_preference(
                    empty_s2_ctx.clone(),
                    AccountMutation {
                        identity: command(&owner_id, &owner_id, 21, c_ep.revision),
                        input: SetProviderPreference {
                            kind: PreferenceModelKind::Completion,
                            scope: ProviderPreferenceScope::Space(s2.value.space.id.clone()),
                            resource: res_id.clone(),
                            model: model_id.clone(),
                        },
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "set_preference must reject space-narrowed empty-read_classes context"
    );
    // `set_ability_mute` on empty-`read_classes` Space returns `ResourceNotFound` for human
    // management and `AccessDenied` for `PAT(AbilityWrite)` (never `AbilityWriteForbidden`).
    let s2_ability = AbilityIdentity::Note {
        note: NoteRef {
            space_id: s2.value.space.id.clone(),
            note_id: NoteId::from_bytes([0xC1; 16]),
        },
    };
    assert!(
        matches!(
            service
                .set_ability_mute(
                    empty_s2_ctx,
                    AccountMutation {
                        identity: command(&owner_id, &owner_id, 22, c_ep.revision),
                        input: SetAbilityMute {
                            ability: s2_ability.clone(),
                            muted: true,
                            expected: None,
                        },
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "human set_ability_mute on empty-read_classes Space must return ResourceNotFound"
    );
    let mut owner_aw_ev = evidence(AuthEvidenceKind::Session, token.expose());
    owner_aw_ev.evidence = owner_aw_ev.evidence.with_ability_write();
    let owner_ab_auth = service.resolve(owner_aw_ev).await.unwrap();
    let owner_ab_ctx = AccountContext::new(owner_ab_auth, budget());
    let pat_ab_rev = service
        .account(owner_ab_ctx.clone(), owner_id.clone())
        .await
        .unwrap()
        .revision;
    let ab_pat = service
        .create_pat(
            owner_ab_ctx,
            CreatePat {
                name: "empty-rc-ab-pat".into(),
                scope: BearerScope::Write,
                ability_write: true,
                selected_spaces: None,
                expires_at_ms: None,
                expected: pat_ab_rev,
            },
        )
        .await
        .unwrap()
        .value;
    let ab_pat_empty_s2 = service
        .resolve(evidence(AuthEvidenceKind::Pat, ab_pat.token.expose()))
        .await
        .unwrap()
        .restrict_read_classes(&s2.value.space.id, &BTreeSet::new())
        .unwrap();
    assert!(
        matches!(
            service
                .set_ability_mute(
                    AccountContext::new(ab_pat_empty_s2, budget()),
                    AccountMutation {
                        identity: command(&owner_id, &owner_id, 23, ControlRevision::ZERO),
                        input: SetAbilityMute {
                            ability: s2_ability,
                            muted: true,
                            expected: None,
                        },
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ),
        "PAT(AbilityWrite) set_ability_mute on empty-read_classes Space must return AccessDenied"
    );

    // Model-only `select_provider(resource: None, model: Some(shared_model))` must
    // evaluate full consent admission across all matching resources rather than
    // failing on an unconsented candidate or truncating at `LIMIT 2`.
    let shared_model_id = ModelProfileId::from_bytes([85; 16]);
    let cand_res_a = ProviderResourceId::from_bytes([86; 16]);
    let cand_res_b = ProviderResourceId::from_bytes([87; 16]);
    let cand_res_c = ProviderResourceId::from_bytes([88; 16]);
    let mut acc_rev = service
        .account(owner_ctx.clone(), owner_id.clone())
        .await
        .unwrap()
        .revision;
    let mut cand_epochs = std::collections::BTreeMap::new();
    for (idx, (rid, name)) in [
        (&cand_res_a, "cand-a"),
        (&cand_res_b, "cand-b"),
        (&cand_res_c, "cand-c"),
    ]
    .into_iter()
    .enumerate()
    {
        let created = provider
            .create_resource(
                owner_ctx.clone(),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, 140 + (idx as u8) * 2, acc_rev),
                    input: ProviderResourceSpec {
                        id: rid.clone(),
                        name: name.into(),
                        wire: ProviderWireKind::OpenaiCompatible,
                        base_url: format!("https://{name}.example/v1"),
                        credential: None,
                        headers: vec![],
                        limits: ProviderLimits::default(),
                        timeout_ms: 10_000,
                    },
                },
            )
            .await
            .unwrap();
        let added = provider
            .put_model(
                owner_ctx.clone(),
                AccountMutation {
                    identity: command(
                        &owner_id,
                        &owner_id,
                        141 + (idx as u8) * 2,
                        created.revision,
                    ),
                    input: PutProviderModel {
                        resource: rid.clone(),
                        expected: created.value.revision,
                        model: ProviderModelSpec {
                            id: shared_model_id.clone(),
                            wire_name: "shared-wire-model".into(),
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
        acc_rev = added.revision;
        cand_epochs.insert(rid.clone(), created.value.consent_epoch + 1);
    }
    // Give `cand_res_a` and `cand_res_b` BOTH approved Personal ({UserDoc}) and approved
    // Space ({Skill}) attachments on `s2` so BOTH pass the preliminary SQL join (and would
    // hit the old `LIMIT 2` truncation!) yet fail full consent intersection in Rust,
    // while `cand_res_c` (third in ID order) has overlapping `{UserDoc}` consent on both.
    let mut next_cmd = 148u8;
    let mut a_s2_att = None;
    for rid in [&cand_res_a, &cand_res_b] {
        let p_req = provider
            .request_attachment(
                owner_ctx.clone(),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, next_cmd, acc_rev),
                    input: RequestProviderAttachment {
                        id: RequestId::from_bytes([next_cmd; 16]),
                        expected: None,
                        resource: rid.clone(),
                        resource_consent_epoch: cand_epochs[rid],
                        credential_consent_epoch: None,
                        target: ProviderAttachmentTarget::Personal {
                            owner: owner_id.clone(),
                            space: s2.value.space.id.clone(),
                        },
                        consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                            classes: BTreeSet::from([DocClass::UserDoc]),
                        }),
                        expires_at_ms: None,
                    },
                },
            )
            .await
            .unwrap();
        next_cmd += 1;
        let s_att_id = RequestId::from_bytes([next_cmd; 16]);
        let s_req = provider
            .request_attachment(
                owner_ctx.clone(),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, next_cmd, p_req.revision),
                    input: RequestProviderAttachment {
                        id: s_att_id.clone(),
                        expected: None,
                        resource: rid.clone(),
                        resource_consent_epoch: cand_epochs[rid],
                        credential_consent_epoch: None,
                        target: ProviderAttachmentTarget::Space(s2.value.space.id.clone()),
                        consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                            classes: BTreeSet::from([DocClass::Skill]),
                        }),
                        expires_at_ms: None,
                    },
                },
            )
            .await
            .unwrap();
        next_cmd += 1;
        let s_app = provider
            .approve_attachment(
                owner_ctx.clone(),
                AccountMutation {
                    identity: command(&owner_id, &owner_id, next_cmd, s_req.revision),
                    input: ApproveProviderAttachment {
                        id: s_att_id.clone(),
                        expected: s_req.value.revision,
                        resource_consent_epoch: cand_epochs[rid],
                        credential_consent_epoch: None,
                        consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                            classes: BTreeSet::from([DocClass::Skill]),
                        }),
                    },
                },
            )
            .await
            .unwrap();
        if rid == &cand_res_a {
            a_s2_att = Some((s_att_id, s_app.value.revision));
        }
        next_cmd += 1;
        acc_rev = s_app.revision;
    }
    let c_p_req = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 160, acc_rev),
                input: RequestProviderAttachment {
                    id: RequestId::from_bytes([160; 16]),
                    expected: None,
                    resource: cand_res_c.clone(),
                    resource_consent_epoch: cand_epochs[&cand_res_c],
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner_id.clone(),
                        space: s2.value.space.id.clone(),
                    },
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let c_s2_att_id = RequestId::from_bytes([161; 16]);
    let c_s2_req = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 161, c_p_req.revision),
                input: RequestProviderAttachment {
                    id: c_s2_att_id.clone(),
                    expected: None,
                    resource: cand_res_c.clone(),
                    resource_consent_epoch: cand_epochs[&cand_res_c],
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Space(s2.value.space.id.clone()),
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let c_s2_app = provider
        .approve_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 162, c_s2_req.revision),
                input: ApproveProviderAttachment {
                    id: c_s2_att_id,
                    expected: c_s2_req.value.revision,
                    resource_consent_epoch: cand_epochs[&cand_res_c],
                    credential_consent_epoch: None,
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                },
            },
        )
        .await
        .unwrap();
    let s2_history_for_sel = fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get(&s2.value.space.id)
        .unwrap()
        .2
        .history
        .clone();
    let owner_s2_ctx = SpaceContext::new(
        owner_ctx.auth().clone(),
        s2_history_for_sel.clone(),
        budget(),
    )
    .unwrap();
    let unique_sel = provider
        .select_provider(
            owner_s2_ctx.clone(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: None,
                model: Some(shared_model_id.clone()),
                project: None,
            },
        )
        .await
        .expect(
            "model-only select_provider must skip SQL-matching disjoint-consent candidates beyond LIMIT 2 and pick the unique admitted resource",
        );
    assert_eq!(unique_sel.provider, cand_res_c);
    assert_eq!(unique_sel.model, shared_model_id);
    // Caller whose `read_classes` on `s2` excludes `UserDoc` (`{Skill}` only) must fail
    // `ProviderConsentRequired` consistently with `narrow_auth_for_provider`.
    let skill_only_s2_auth = owner_ctx
        .auth()
        .restrict_read_classes(&s2.value.space.id, &BTreeSet::from([DocClass::Skill]))
        .unwrap();
    let no_overlap_sel = provider
        .select_provider(
            SpaceContext::new(skill_only_s2_auth, s2_history_for_sel, budget()).unwrap(),
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: None,
                model: Some(shared_model_id.clone()),
                project: None,
            },
        )
        .await;
    assert!(
        matches!(
            no_overlap_sel,
            Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                if diagnostic.reason == ValidationReason::ProviderConsentRequired
        ),
        "select_provider(Completion) must intersect consent with caller read_classes, got {no_overlap_sel:?}"
    );

    // Once `cand_res_a` also has overlapping `{UserDoc}` consent on `s2` (updating its
    // disjoint Space attachment), model-only selection becomes genuinely ambiguous (`Unavailable`).
    let (a_s2_att_id, a_s2_att_rev) = a_s2_att.expect("cand_res_a Space attachment recorded");
    let a_s2_req = provider
        .request_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 164, c_s2_app.revision),
                input: RequestProviderAttachment {
                    id: a_s2_att_id.clone(),
                    expected: Some(a_s2_att_rev),
                    resource: cand_res_a.clone(),
                    resource_consent_epoch: cand_epochs[&cand_res_a],
                    credential_consent_epoch: None,
                    target: ProviderAttachmentTarget::Space(s2.value.space.id.clone()),
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    let _a_s2_app = provider
        .approve_attachment(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 165, a_s2_req.revision),
                input: ApproveProviderAttachment {
                    id: a_s2_att_id,
                    expected: a_s2_req.value.revision,
                    resource_consent_epoch: cand_epochs[&cand_res_a],
                    credential_consent_epoch: None,
                    consent: ProviderDisclosureConsent::attest_checked(ProviderDisclosure {
                        classes: BTreeSet::from([DocClass::UserDoc]),
                    }),
                },
            },
        )
        .await
        .unwrap();
    let ambiguous_sel = provider
        .select_provider(
            owner_s2_ctx,
            SelectProvider {
                kind: PreferenceModelKind::Completion,
                resource: None,
                model: Some(shared_model_id),
                project: None,
            },
        )
        .await;
    assert!(
        matches!(
            ambiguous_sel,
            Err(PortError::Domain(DomainError::Provider {
                error: notarium_core::ports::ProviderErrorCode::Unavailable
            }))
        ),
        "model-only select_provider must reject genuine multi-provider ambiguity, got {ambiguous_sel:?}"
    );

    let stale_owner_s1 = SpaceContext::new(owner_ctx.auth().clone(), s1_scope, budget()).unwrap();
    service
        .logout(evidence(AuthEvidenceKind::Session, token.expose()))
        .await
        .unwrap();
    assert!(
        matches!(
            provider
                .query_disclosure(
                    stale_owner_s1,
                    res2_id,
                    embed_model_id,
                    Some(proj_a),
                    Some(unseeded_folder),
                )
                .await,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ),
        "query_disclosure must revalidate live credentials before probing catalog.folder"
    );

    fixture.close().await;
}

#[tokio::test]
async fn sqlite_instance_space_and_ability_mutes() {
    instance_space_and_ability_mutes(false).await;
}

#[tokio::test]
async fn postgres_instance_space_and_ability_mutes() {
    instance_space_and_ability_mutes(true).await;
}

#[tokio::test]
async fn sqlite_narrow_auth_for_provider() {
    Box::pin(narrow_auth_for_provider_enforces_single_tx_ceilings(false)).await;
}

#[tokio::test]
async fn postgres_narrow_auth_for_provider() {
    Box::pin(narrow_auth_for_provider_enforces_single_tx_ceilings(true)).await;
}

async fn episode_role_revalidation_inside_write_tx(pg: bool) {
    use std::sync::atomic::Ordering;
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "episode_role_reval").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();

    let boot = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new("owner-pass-123".into())),
            },
        )
        .await
        .unwrap();
    let owner_token = boot.session.unwrap().token;
    let owner_auth = service
        .resolve(evidence(AuthEvidenceKind::Session, owner_token.expose()))
        .await
        .unwrap();
    let owner_id = owner_auth.principal().clone();
    let owner_ctx = AccountContext::new(owner_auth.clone(), budget());

    let created_member = service
        .create_account(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 1, ControlRevision::ZERO),
                input: NewAccount {
                    username: "member".into(),
                    email: None,
                    display_name: "Member".into(),
                },
            },
        )
        .await
        .unwrap();
    let member_id = created_member.value.id.clone();
    let member_invite = service
        .issue_one_time(
            owner_ctx.clone(),
            IssueOneTime {
                account: member_id.clone(),
                purpose: OneTimePurpose::Invite,
                expected: created_member.value.revision,
            },
        )
        .await
        .unwrap();
    let member_token = service
        .consume_one_time(
            budget(),
            ConsumeOneTime {
                token: member_invite.value.token,
                purpose: OneTimePurpose::Invite,
                password: SecretString::new("member-pass-123".into()),
            },
        )
        .await
        .unwrap()
        .token;

    let s1_space_id = SpaceId::from_bytes([0xD0; 16]);
    let s1 = service
        .create_space(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 2, created_member.revision),
                input: CreateSpace {
                    id: s1_space_id,
                    kind: SpaceKind::Shared,
                    name: "Role Race Shared".into(),
                },
            },
        )
        .await
        .unwrap();
    let s1_id = s1.value.space.id.clone();
    let s1_history = fixture
        .catalog
        .entries
        .lock()
        .unwrap()
        .get(&s1_id)
        .unwrap()
        .2
        .history
        .clone();

    let mut s1_rev = ControlRevision::ZERO;
    let s1_role = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: s1_id.clone(),
                note_id: NoteId::from_bytes([0xD1; 16]),
            },
        },
        scope: AbilityScope::Space(s1_id.clone()),
        revision: RevisionId::from_bytes([0xD2; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: s1_role.clone(),
            kind: notarium_core::classes::AbilityKind::Role,
            name: "shared-race-role".into(),
            description: None,
            lifecycle: notarium_core::model::Lifecycle::Active,
            healthy: true,
            skill_links: vec![],
            metadata: None,
        });

    let add_member = |rev: ControlRevision, key_byte: u8| {
        let service = service.clone();
        let owner_token = owner_token.expose().to_owned();
        let s1_history = s1_history.clone();
        let member_id = member_id.clone();
        async move {
            let fresh_owner = service
                .resolve(evidence(AuthEvidenceKind::Session, &owner_token))
                .await
                .unwrap();
            let space_ctx = SpaceContext::new(fresh_owner, s1_history, budget()).unwrap();
            service
                .change_membership(
                    space_ctx,
                    MembershipChange {
                        command: CommandKey::from_bytes([key_byte; 16]),
                        member: member_id,
                        role: Some(SpaceRole::Editor),
                        expected: rev,
                    },
                )
                .await
                .unwrap()
                .revision
        }
    };
    let remove_member = |rev: ControlRevision, key_byte: u8| {
        let service = service.clone();
        let owner_token = owner_token.expose().to_owned();
        let s1_history = s1_history.clone();
        let member_id = member_id.clone();
        async move {
            let fresh_owner = service
                .resolve(evidence(AuthEvidenceKind::Session, &owner_token))
                .await
                .unwrap();
            let space_ctx = SpaceContext::new(fresh_owner, s1_history, budget()).unwrap();
            service
                .change_membership(
                    space_ctx,
                    MembershipChange {
                        command: CommandKey::from_bytes([key_byte; 16]),
                        member: member_id,
                        role: None,
                        expected: rev,
                    },
                )
                .await
                .unwrap()
                .revision
        }
    };

    // 1. StartEpisode::New race: member loses `s1` between `precheck_episode_role` and write tx.
    s1_rev = add_member(s1_rev, 10).await;
    let member_ctx_1 = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, member_token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let new_ep_id = EpisodeId::from_bytes([0xa1; 16]);
    fixture
        .catalog
        .ability_tip_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let mut new_fut = std::pin::pin!(service.start_or_resume_episode(
        member_ctx_1,
        AccountMutation {
            identity: command(&member_id, &member_id, 11, ControlRevision::ZERO),
            input: StartEpisode {
                selector: EpisodeSelector::New {
                    requested: new_ep_id.clone(),
                    name: Some("race-new-ep".into()),
                },
                project_hint: None,
                active_role: Some(s1_role.clone()),
                expected_project_hint: Default::default(),
            },
        },
    ));
    tokio::select! {
        permit = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fixture.catalog.ability_tip_gate.entered.acquire(),
        ) => {
            permit
                .expect("timed out waiting for StartEpisode::New at ability_tip_gate")
                .unwrap()
                .forget();
        }
        early = &mut new_fut => {
            panic!("StartEpisode::New exited before ability_tip_gate: {early:?}");
        }
    }
    s1_rev = remove_member(s1_rev, 12).await;
    fixture.catalog.ability_tip_gate.release.add_permits(1);
    let new_res = new_fut.await;
    assert!(
        matches!(
            new_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "StartEpisode::New must reject revoked Space role inside write tx, got {new_res:?}"
    );
    let member_check_ctx = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, member_token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    assert!(matches!(
        service.get_episode(member_check_ctx, new_ep_id).await,
        Err(PortError::Domain(DomainError::ResourceNotFound))
    ));

    // 2. Create a clean episode, then race `update_episode(BindRole)` and `StartEpisode::Id` (Resumed).
    s1_rev = add_member(s1_rev, 13).await;
    let member_ctx_2 = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, member_token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let clean_ep_id = EpisodeId::from_bytes([0xa2; 16]);
    let created_ep = service
        .start_or_resume_episode(
            member_ctx_2.clone(),
            AccountMutation {
                identity: command(&member_id, &member_id, 14, ControlRevision::ZERO),
                input: StartEpisode {
                    selector: EpisodeSelector::New {
                        requested: clean_ep_id.clone(),
                        name: Some("race-upd-ep".into()),
                    },
                    project_hint: None,
                    active_role: None,
                    expected_project_hint: Default::default(),
                },
            },
        )
        .await
        .unwrap();
    let _ = created_ep;
    fixture
        .catalog
        .ability_tip_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let mut upd_fut = std::pin::pin!(service.update_episode(
        member_ctx_2,
        AccountMutation {
            identity: command(&member_id, &member_id, 15, ControlRevision::ZERO),
            input: EpisodeMutation::BindRole(BindEpisodeRole {
                episode: clean_ep_id.clone(),
                active_role: s1_role.clone(),
                project_hint: None,
                clear_project_hint: false,
                expected_project_hint: Default::default(),
            }),
        },
    ));
    tokio::select! {
        permit = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fixture.catalog.ability_tip_gate.entered.acquire(),
        ) => {
            permit
                .expect("timed out waiting for BindRole at ability_tip_gate")
                .unwrap()
                .forget();
        }
        early = &mut upd_fut => {
            panic!("BindRole exited before ability_tip_gate: {early:?}");
        }
    }
    s1_rev = remove_member(s1_rev, 16).await;
    fixture.catalog.ability_tip_gate.release.add_permits(1);
    let upd_res = upd_fut.await;
    assert!(
        matches!(
            upd_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "update_episode(BindRole) must reject revoked Space role inside write tx, got {upd_res:?}"
    );

    s1_rev = add_member(s1_rev, 17).await;
    let member_ctx_3 = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, member_token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    fixture
        .catalog
        .ability_tip_gate
        .enabled
        .store(true, Ordering::SeqCst);
    let mut resume_fut = std::pin::pin!(service.start_or_resume_episode(
        member_ctx_3,
        AccountMutation {
            identity: command(&member_id, &member_id, 18, ControlRevision::ZERO),
            input: StartEpisode {
                selector: EpisodeSelector::Id(clean_ep_id.clone()),
                project_hint: None,
                active_role: Some(s1_role),
                expected_project_hint: Default::default(),
            },
        },
    ));
    tokio::select! {
        permit = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fixture.catalog.ability_tip_gate.entered.acquire(),
        ) => {
            permit
                .expect("timed out waiting for StartEpisode::Id at ability_tip_gate")
                .unwrap()
                .forget();
        }
        early = &mut resume_fut => {
            panic!("StartEpisode::Id exited before ability_tip_gate: {early:?}");
        }
    }
    let _next_rev = remove_member(s1_rev, 19).await;
    fixture.catalog.ability_tip_gate.release.add_permits(1);
    let resume_res = resume_fut.await;
    assert!(
        matches!(
            resume_res,
            Err(PortError::Domain(DomainError::ResourceNotFound))
        ),
        "StartEpisode::Id(Resumed) must reject revoked Space role inside write tx, got {resume_res:?}"
    );
    let member_after = AccountContext::new(
        service
            .resolve(evidence(AuthEvidenceKind::Session, member_token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let ep_after = service
        .get_episode(member_after, clean_ep_id)
        .await
        .unwrap();
    assert!(
        ep_after.active_role.is_none(),
        "revoked Space role must never be persisted onto episode"
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM agent_sessions WHERE active_role_id IS NOT NULL")
            .await,
        0,
        "agent_sessions.active_role_id must remain NULL in raw DB storage after rejected role bindings"
    );
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_episode_role_revalidation_inside_write_tx() {
    episode_role_revalidation_inside_write_tx(false).await;
}

#[tokio::test]
async fn postgres_episode_role_revalidation_inside_write_tx() {
    episode_role_revalidation_inside_write_tx(true).await;
}
