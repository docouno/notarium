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
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::*,
    model::{FolderRef, NoteRef},
    ports::{control::*, *},
};
use provider::*;
use std::{collections::BTreeSet, sync::Arc};
use support::*;

async fn instance_space_and_ability_mutes(pg: bool) {
    let _guard = AUTH_TEST_LOCK.lock().await;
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
    let note_id = AbilityIdentity::Note {
        note: NoteRef {
            space_id: shared_space.clone(),
            note_id: NoteId::from_bytes([51; 16]),
        },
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
                },
            },
        )
        .await
        .unwrap();
    assert!(!c_unmute.value.muted);
    let mutes_after = service.list_ability_mutes(owner_ctx.clone()).await.unwrap();
    assert_eq!(mutes_after, BTreeSet::from([note_id, inst_note_id]));

    // Project-pinned caller calling `list_ability_mutes` sees only muted notes inside
    // its pinned project (hiding muted notes in sibling projects of the same Space).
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
        for (nref, proj_id) in [(&p1_note, &p1.folder_id), (&p2_note, &p2.folder_id)] {
            notes.insert(
                (shared_space.clone(), nref.note_id.clone()),
                CatalogNote {
                    reference: nref.clone(),
                    lifecycle: notarium_core::model::Lifecycle::Active,
                    facts: ResourceFacts {
                        space: shared.value.space.clone(),
                        class: DocClass::Skill,
                        project: Some(proj_id.clone()),
                        ancestor_folders: vec![proj_id.clone()],
                        folder_write_locked: false,
                        note: Some(nref.note_id.clone()),
                    },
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
                },
            },
        )
        .await
        .unwrap();
    let _c_p2_mute = service
        .set_ability_mute(
            owner_ctx.clone(),
            AccountMutation {
                identity: command(&owner_id, &owner_id, 34, c_p1_mute.revision),
                input: SetAbilityMute {
                    ability: p2_mute_id.clone(),
                    muted: true,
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
    assert!(
        !p1_mutes.contains(&p2_mute_id),
        "project-pinned caller must NOT see muted ability note from sibling project: {p1_mutes:?}"
    );

    fixture.close().await;
}

async fn narrow_auth_for_provider_enforces_single_tx_ceilings(pg: bool) {
    let _guard = AUTH_TEST_LOCK.lock().await;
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
        ProjectInfo {
            folder: proj_a.clone(),
            name: "ProjA".into(),
            project_slug: "proj-a".into(),
        },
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

    // Before consent, narrow_auth_for_provider fails with ProviderConsentRequired.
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
            owner_ctx.clone(),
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
            owner_ctx,
            NarrowProviderAuth {
                resource: res_id,
                model: model_id,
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
    narrow_auth_for_provider_enforces_single_tx_ceilings(false).await;
}

#[tokio::test]
async fn postgres_narrow_auth_for_provider() {
    narrow_auth_for_provider_enforces_single_tx_ceilings(true).await;
}
