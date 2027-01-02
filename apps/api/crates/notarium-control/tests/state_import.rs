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
    store::TargetRecord,
};
use notarium_core::{
    auth::*,
    classes::DocClass,
    ids::*,
    model::*,
    ports::{control::*, *},
};
use std::sync::Arc;
use support::*;

fn restore() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Restore),
        budget: budget(),
    }
}

async fn state_import(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut f = Fixture::new(pg, "state_import").await;
    let service = f.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "importowner".into(),
                email: None,
                display_name: "Import owner".into(),
                password: Some(SecretString::new("account state import password".into())),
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
    let owner = ctx.auth().principal().to_string();
    let space = bootstrap.account.personal_space.unwrap();
    let project = FolderRef {
        space_id: space.clone(),
        folder_id: FolderId::from_bytes([10; 16]),
    };
    let note = NoteRef {
        space_id: space.clone(),
        note_id: NoteId::from_bytes([11; 16]),
    };
    let role = AbilityRef {
        identity: AbilityIdentity::Note {
            note: NoteRef {
                space_id: space.clone(),
                note_id: NoteId::from_bytes([12; 16]),
            },
        },
        scope: AbilityScope::Space(space.clone()),
        revision: RevisionId::from_bytes([12; 16]),
    };
    let space_info = f.catalog.entries.lock().unwrap()[&space].2.space.clone();
    f.catalog.project_entries.lock().unwrap().insert(
        (space.clone(), project.folder_id.clone()),
        project_info(project.clone(), "Imported project", "project"),
    );
    f.catalog.note_entries.lock().unwrap().insert(
        (space.clone(), note.note_id.clone()),
        CatalogNote {
            reference: note.clone(),
            lifecycle: Lifecycle::Active,
            facts: ResourceFacts {
                space: space_info,
                class: DocClass::UserDoc,
                project: Some(project.folder_id.clone()),
                ancestor_folders: vec![project.folder_id.clone()],
                space_ability: false,
                folder_write_locked: false,
                note: Some(note.note_id.clone()),
            },
            fixed_memory: false,
        },
    );
    let call_id_str = RequestId::from_bytes([20; 16]).to_string();
    let call = |call_id: String, request_id: String| TargetRecord::AgentCalls {
        call_id,
        owner_id: owner.clone(),
        principal: owner.clone(),
        agent: None,
        transport: "internal".into(),
        request_id,
        episode_id: None,
        tool: "list".into(),
        effect: "read".into(),
        domain: "control".into(),
        started_at: 0,
        finished_at: None,
        duration_ms: None,
        outcome: None,
        reason: None,
        input_bytes: 0,
        output_bytes: None,
        summaries: "null".into(),
        fingerprint: vec![0; 32],
        projection_version: 1,
        redacted: 1,
        truncated: 0,
        detail_capture_failed: 0,
    };
    let episode_id_str = EpisodeId::from_bytes([22; 16]).to_string();
    let episode = |session_id: String, name: &str, active_role_id: Option<String>| {
        TargetRecord::AgentSessions {
            session_id,
            owner_id: owner.clone(),
            name: Some(name.into()),
            project_id: None,
            active_role_id,
            updated_at: 0,
        }
    };
    let pin = |target_id: String| TargetRecord::ContextScopePins {
        owner_id: owner.clone(),
        target_kind: "project".into(),
        target_id,
        target_space: space.to_string(),
        note_space: space.to_string(),
        note_id: note.note_id.to_string(),
        revision: 1,
        created_at: 0,
    };
    let mute = |ability_id: String| TargetRecord::AbilityMutes {
        owner_id: owner.clone(),
        ability_id,
        muted_at: 0,
    };
    f.observer
        .execute("UPDATE v1_storage_epoch SET state='migrating' WHERE singleton=1")
        .await;
    f.store
        .import_target_batch(
            restore(),
            &[
                call(
                    call_id_str.clone(),
                    RequestId::from_bytes([21; 16]).to_string(),
                ),
                episode(
                    episode_id_str.clone(),
                    "Imported episode",
                    Some(serde_json::to_string(&role).unwrap()),
                ),
                pin(serde_json::to_string(&project).unwrap()),
                mute(role.identity.mute_key()),
                TargetRecord::ProviderCallLog {
                    call_id: RequestId::from_bytes([25; 16]).to_string(),
                    owner_id: owner.clone(),
                    principal: owner.clone(),
                    run_id: None,
                    scope_id: "account".into(),
                    intent_key: CommandKey::from_bytes([26; 16]).to_string(),
                    request_hash: vec![9; 32],
                    resource_id: ProviderResourceId::from_bytes([27; 16]).to_string(),
                    credential_id: None,
                    policy_epochs: "[2,1,1,null,[],null]".into(),
                    participating_spaces: "[]".into(),
                    model_id: None,
                    reserved_tokens: 0,
                    bucket_keys: serde_json::json!([{
                        "kind": "resource",
                        "owner": ProviderResourceId::from_bytes([27; 16]).to_string(),
                        "start": 0,
                        "end": 60_000,
                    }])
                    .to_string(),
                    delivery_state: "settled".into(),
                    outcome: Some("completed".into()),
                    usage_source: "exact".into(),
                    input_tokens: Some(0),
                    output_tokens: Some(0),
                    diagnostic: None,
                    dispatch_owner: Some(RequestId::from_bytes([28; 16]).to_string()),
                    created_at: 0,
                    settled_at: Some(0),
                },
            ],
        )
        .await
        .unwrap();

    let pretty_order = TargetRecord::ContextOrder {
        owner_id: owner.clone(),
        target_kind: "personal".into(),
        target_id: owner.clone(),
        target_space: space.to_string(),
        entry_kind: "note".into(),
        entry_ref: serde_json::to_string_pretty(&note).unwrap(),
        rank: 0,
        revision: 1,
    };
    let candidates = [
        (
            "request ID",
            call(
                RequestId::from_bytes([30; 16]).to_string(),
                "invalid-request".into(),
            ),
        ),
        (
            "episode role",
            episode(
                EpisodeId::from_bytes([31; 16]).to_string(),
                "Invalid role episode",
                Some("{}".into()),
            ),
        ),
        ("ability mute key", mute("invalid-key".into())),
        (
            "ability mute bad system name",
            mute("system:BAD NAME!".into()),
        ),
        (
            "formatted project key",
            pin(serde_json::to_string_pretty(&project).unwrap()),
        ),
        ("formatted order key", pretty_order),
        (
            "unknown credential kind",
            TargetRecord::Credentials {
                id: CredentialId::from_bytes([91; 16]).to_string(),
                owner_id: owner.clone(),
                kind: "unknown-kind".into(),
                name: "Unknown".into(),
                secret: "enc-secret".into(),
                injection: "{}".into(),
                rpm: None,
                tpm: None,
                consent_epoch: 1,
                runtime_epoch: 1,
                disabled_at: None,
                revision: 1,
                created_at: 0,
                updated_at: 0,
            },
        ),
        (
            "invalid provider base_url",
            TargetRecord::ProviderResources {
                id: ProviderResourceId::from_bytes([92; 16]).to_string(),
                owner_id: owner.clone(),
                name: "Bad URL".into(),
                wire: "openai-compatible".into(),
                base_url: "ftp://bad.example/v1".into(),
                headers: "{}".into(),
                credential_id: None,
                consent_epoch: 1,
                runtime_epoch: 1,
                default_model: None,
                timeouts: r#"{"version":1,"total_ms":30000}"#.into(),
                rpm: None,
                tpm: None,
                disabled_at: None,
                revision: 1,
            },
        ),
        (
            "encrypted disclosure class",
            TargetRecord::ProviderAttachments {
                id: RequestId::from_bytes([93; 16]).to_string(),
                resource_id: ProviderResourceId::from_bytes([88; 16]).to_string(),
                target_kind: "space".into(),
                target_owner: None,
                target_space: space.to_string(),
                target_project: None,
                resource_epoch: 1,
                credential_epoch: None,
                state: "approved".into(),
                disclosure: r#"{"classes":["encrypted-note"]}"#.into(),
                expires_at: None,
                revision: 1,
            },
        ),
    ];
    let mut accepted = Vec::new();
    for (index, (label, invalid)) in candidates.into_iter().enumerate() {
        // A preceding valid page makes rejection prove transaction rollback,
        // including work that already reached the driver.
        let sentinel = TargetRecord::Favorites {
            owner_id: owner.clone(),
            space_id: space.to_string(),
            entity_kind: "note".into(),
            entity_id: NoteId::from_bytes([100 + index as u8; 16]).to_string(),
            rank: 0,
            created_at: 0,
        };
        let mut import = f.store.begin_target_import(restore()).await.unwrap();
        import.append(&[sentinel]).await.unwrap();
        match import.append(&[invalid]).await {
            Ok(()) => {
                import.finish().await.unwrap();
                accepted.push(label);
            }
            Err(err) => {
                assert!(
                    matches!(
                        err,
                        notarium_core::error::PortError::Domain(
                            notarium_core::DomainError::ValidationFailed { .. }
                        )
                    ),
                    "candidate `{label}` must fail with DomainError::ValidationFailed (not a DB constraint error), got {err:?}"
                );
            }
        }
    }
    assert!(
        accepted.is_empty(),
        "unreadable target payloads or keys were committed: {accepted:?}"
    );
    assert_eq!(f.observer.count("SELECT count(*) FROM favorites").await, 0);

    // Positive control: OIDC credential with `revision = 0` must import cleanly.
    let mut oidc_import = f.store.begin_target_import(restore()).await.unwrap();
    oidc_import
        .append(&[TargetRecord::Credentials {
            id: CredentialId::from_bytes([94; 16]).to_string(),
            owner_id: owner.clone(),
            kind: "oidc-client-secret".into(),
            name: "OIDC Zero Rev".into(),
            secret: "enc-oidc-secret".into(),
            injection: "{}".into(),
            rpm: None,
            tpm: None,
            consent_epoch: 1,
            runtime_epoch: 1,
            disabled_at: None,
            revision: 0,
            created_at: 0,
            updated_at: 0,
        }])
        .await
        .unwrap();
    oidc_import
        .finish()
        .await
        .expect("OIDC credential with revision = 0 must import cleanly");

    // TargetImport::finish() MUST reject coexisting non-revoked 'space' and 'project'
    // attachments for the same (resource_id, target_space), while allowing a revoked 'space'
    // attachment alongside an approved 'project' attachment.
    let res_id = ProviderResourceId::from_bytes([88; 16]).to_string();
    let provider_res = || TargetRecord::ProviderResources {
        id: res_id.clone(),
        owner_id: owner.clone(),
        name: "Imported Provider".into(),
        wire: "openai-compatible".into(),
        base_url: "https://provider.example/v1".into(),
        headers: "{}".into(),
        credential_id: None,
        consent_epoch: 1,
        runtime_epoch: 1,
        default_model: None,
        timeouts: r#"{"version":1,"total_ms":30000}"#.into(),
        rpm: None,
        tpm: None,
        disabled_at: None,
        revision: 1,
    };
    let space_att = |id_byte: u8, state: &str| TargetRecord::ProviderAttachments {
        id: RequestId::from_bytes([id_byte; 16]).to_string(),
        resource_id: res_id.clone(),
        target_kind: "space".into(),
        target_owner: None,
        target_space: space.to_string(),
        target_project: None,
        resource_epoch: 1,
        credential_epoch: None,
        state: state.into(),
        disclosure: r#"{"classes":["user-doc"]}"#.into(),
        expires_at: None,
        revision: 1,
    };
    let project_att = |id_byte: u8, state: &str| TargetRecord::ProviderAttachments {
        id: RequestId::from_bytes([id_byte; 16]).to_string(),
        resource_id: res_id.clone(),
        target_kind: "project".into(),
        target_owner: None,
        target_space: space.to_string(),
        target_project: Some(project.folder_id.to_string()),
        resource_epoch: 1,
        credential_epoch: None,
        state: state.into(),
        disclosure: r#"{"classes":["user-doc"]}"#.into(),
        expires_at: None,
        revision: 1,
    };
    // Invalid provider JSON (headers="[]", wrong timeouts, or user_doc) must be rejected at import time.
    let mut bad_res = provider_res();
    if let TargetRecord::ProviderResources { headers, .. } = &mut bad_res {
        *headers = "[]".into();
    }
    let mut bad_import = f.store.begin_target_import(restore()).await.unwrap();
    assert!(
        bad_import.append(&[bad_res]).await.is_err(),
        "TargetImport must reject unreadable provider resource headers JSON"
    );
    drop(bad_import);
    let valid_call_buckets = serde_json::json!([
        { "kind": "resource", "owner": res_id, "start": 0, "end": 60_000 },
        { "kind": "space", "owner": space.to_string(), "start": 0, "end": 60_000 },
    ])
    .to_string();
    let valid_call_scope = serde_json::to_string(&notarium_core::model::HistoryScope {
        space_id: space.clone(),
        incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([1; 16]),
    })
    .unwrap();
    let base_valid_call = |seed: u8| TargetRecord::ProviderCallLog {
        call_id: RequestId::from_bytes([seed; 16]).to_string(),
        owner_id: owner.clone(),
        principal: owner.clone(),
        run_id: None,
        scope_id: valid_call_scope.clone(),
        intent_key: CommandKey::from_bytes([seed; 16]).to_string(),
        request_hash: vec![seed; 32],
        resource_id: res_id.clone(),
        credential_id: None,
        policy_epochs: "[2,1,1,null,[],null]".into(),
        participating_spaces: serde_json::to_string(&[&space]).unwrap(),
        model_id: Some(ModelProfileId::from_bytes([seed; 16]).to_string()),
        reserved_tokens: 10,
        bucket_keys: valid_call_buckets.clone(),
        delivery_state: "sending".into(),
        outcome: None,
        usage_source: "unknown".into(),
        input_tokens: None,
        output_tokens: None,
        diagnostic: None,
        dispatch_owner: Some(RequestId::from_bytes([seed.wrapping_add(1); 16]).to_string()),
        created_at: 1_000,
        settled_at: None,
    };
    let mut bad_empty_buckets = base_valid_call(101);
    if let TargetRecord::ProviderCallLog { bucket_keys, .. } = &mut bad_empty_buckets {
        *bucket_keys = "[]".into();
    }
    let mut bad_legacy_buckets = base_valid_call(102);
    if let TargetRecord::ProviderCallLog { bucket_keys, .. } = &mut bad_legacy_buckets {
        *bucket_keys = serde_json::json!([
            { "kind": "resource", "owner": res_id, "start": 0, "end": 60_000 },
            { "kind": "space", "owner": "abcdefghijkl", "start": 0, "end": 60_000 },
        ])
        .to_string();
    }
    let mut bad_usage_exact_null = base_valid_call(103);
    if let TargetRecord::ProviderCallLog { usage_source, .. } = &mut bad_usage_exact_null {
        *usage_source = "exact".into();
    }
    let mut bad_negative_created_at = base_valid_call(104);
    if let TargetRecord::ProviderCallLog { created_at, .. } = &mut bad_negative_created_at {
        *created_at = -2;
    }
    let mut bad_scope_id = base_valid_call(105);
    if let TargetRecord::ProviderCallLog { scope_id, .. } = &mut bad_scope_id {
        *scope_id = "space:abcdefghijkl".into();
    }
    let mut bad_policy_epochs = base_valid_call(106);
    if let TargetRecord::ProviderCallLog { policy_epochs, .. } = &mut bad_policy_epochs {
        *policy_epochs = "{}".into();
    }
    let mut non_canonical_scope_id = base_valid_call(106);
    if let TargetRecord::ProviderCallLog { scope_id, .. } = &mut non_canonical_scope_id {
        let scope = notarium_core::model::HistoryScope {
            space_id: space.clone(),
            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([1; 16]),
        };
        *scope_id = format!("  {}  ", serde_json::to_string(&scope).unwrap());
    }
    let mut legacy_start_plan = serde_json::to_value(
        notarium_core::ports::mcp_journal::McpJournalEntry::StartEpisode(
            notarium_core::ports::mcp_journal::StartEpisodePlan {
                expected: notarium_core::ids::ControlRevision::new(1).unwrap(),
                requested: EpisodeId::from_bytes([1; 16]),
                project: Some(FolderRef {
                    space_id: space.clone(),
                    folder_id: FolderId::from_bytes([2; 16]),
                }),
                role: None,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ),
    )
    .unwrap();
    legacy_start_plan["plan"]["requested"] = serde_json::json!("abcdefghijkl");
    let legacy_start_plan_json = serde_json::to_string(&legacy_start_plan).unwrap();

    let mut legacy_start_folder = serde_json::to_value(
        notarium_core::ports::mcp_journal::McpJournalEntry::StartEpisode(
            notarium_core::ports::mcp_journal::StartEpisodePlan {
                expected: notarium_core::ids::ControlRevision::new(1).unwrap(),
                requested: EpisodeId::from_bytes([1; 16]),
                project: Some(FolderRef {
                    space_id: space.clone(),
                    folder_id: FolderId::from_bytes([2; 16]),
                }),
                role: None,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ),
    )
    .unwrap();
    legacy_start_folder["plan"]["project"]["space_id"] = serde_json::json!("abcdefghijkl");
    let legacy_start_folder_json = serde_json::to_string(&legacy_start_folder).unwrap();

    let valid_start_plan_json = serde_json::to_string(
        &notarium_core::ports::mcp_journal::McpJournalEntry::StartEpisode(
            notarium_core::ports::mcp_journal::StartEpisodePlan {
                expected: notarium_core::ids::ControlRevision::new(1).unwrap(),
                requested: EpisodeId::from_bytes([1; 16]),
                project: None,
                role: None,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ),
    )
    .unwrap();

    let spaces_4096: Vec<SpaceId> = (0u16..4096)
        .map(|i| {
            let mut b = [0u8; 16];
            b[0] = 0x77;
            b[14..16].copy_from_slice(&i.to_be_bytes());
            SpaceId::from_bytes(b)
        })
        .collect();
    let spaces_4096_json = serde_json::to_string(&spaces_4096).unwrap();
    let mut spaces_4097 = spaces_4096;
    spaces_4097.push(SpaceId::from_bytes([0x88; 16]));
    let spaces_4097_json = serde_json::to_string(&spaces_4097).unwrap();

    let valid_system_role_json = serde_json::to_string(&notarium_core::ports::AbilityRef {
        identity: notarium_core::ports::AbilityIdentity::System {
            name: "default".into(),
        },
        scope: notarium_core::ports::AbilityScope::System,
        revision: notarium_core::ids::RevisionId::from_bytes([9; 16]),
    })
    .unwrap();
    let valid_budgets_json =
        serde_json::to_string(&notarium_core::ports::RunLimits::HARD_CEILING).unwrap();

    let valid_plan_first_bindings_json = format!(
        r#"{{"plan":{{"0":"{}"}},"kind":"create_link_bindings"}}"#,
        notarium_core::ids::NoteId::from_bytes([121; 16])
    );
    let dup_bindings_json = format!(
        r#"{{"kind":"create_link_bindings","plan":{{"0":"{}","0":"{}"}}}}"#,
        notarium_core::ids::NoteId::from_bytes([121; 16]),
        notarium_core::ids::NoteId::from_bytes([122; 16])
    );
    let mismatched_memory_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::MemoryRoute(
            notarium_core::ports::MemoryRoutePlan {
                scope: notarium_core::model::HistoryScope {
                    space_id: space.clone(),
                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                },
                target: notarium_core::ports::MemoryTarget::User {
                    owner: PrincipalId::parse(&owner).unwrap(),
                },
            },
        ))
        .unwrap();
    let mismatched_delete_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::DirectNoteRoute(
            notarium_core::ports::DirectNoteRoutePlan {
                route: notarium_core::ports::NoteRoutePlan {
                    scope: notarium_core::model::HistoryScope {
                        space_id: space.clone(),
                        incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                    },
                    note: notarium_core::ids::NoteId::from_bytes([123; 16]),
                    revision: notarium_core::ids::RevisionId::from_bytes([124; 16]),
                    class: notarium_core::classes::DocClass::UserDoc,
                    project: None,
                },
                proof: notarium_core::ports::DirectProofPlan::Rename { folder_page: false },
            },
        ))
        .unwrap();
    let mismatched_folder_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::FolderRoute(
            notarium_core::ports::FolderRoutePlan {
                scope: notarium_core::model::HistoryScope {
                    space_id: space.clone(),
                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                },
                folder: FolderId::from_bytes([125; 16]),
                revision: notarium_core::ids::RevisionId::from_bytes([126; 16]),
                mutation_class: notarium_core::classes::DocClass::UserDoc,
                is_project: false,
                contains_project: false,
                addressed_project: None,
                planned_project: None,
                space_metadata_probed: false,
                operation: notarium_core::ports::FolderOperationPlan::Move {
                    parent: FolderId::from_bytes([127; 16]),
                },
                ancestor_revisions: vec![(
                    FolderId::from_bytes([127; 16]),
                    notarium_core::ids::RevisionId::from_bytes([127; 16]),
                )],
            },
        ))
        .unwrap();
    let cross_space_start_role_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::StartEpisode(
            notarium_core::ports::StartEpisodePlan {
                expected: notarium_core::ids::ControlRevision::new(1).unwrap(),
                requested: notarium_core::ids::EpisodeId::from_bytes([128; 16]),
                project: None,
                role: Some(notarium_core::ports::AbilityRef {
                    identity: notarium_core::ports::AbilityIdentity::Note {
                        note: notarium_core::model::NoteRef {
                            space_id: SpaceId::from_bytes([0x61; 16]),
                            note_id: notarium_core::ids::NoteId::from_bytes([129; 16]),
                        },
                    },
                    scope: notarium_core::ports::AbilityScope::Space(SpaceId::from_bytes(
                        [0x62; 16],
                    )),
                    revision: notarium_core::ids::RevisionId::from_bytes([130; 16]),
                }),
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Unscoped,
            },
        ))
        .unwrap();
    let other_space = SpaceId::from_bytes([0x63; 16]);
    let other_proj = FolderRef {
        space_id: space.clone(),
        folder_id: FolderId::from_bytes([0x64; 16]),
    };
    let same_space_valid_role = notarium_core::ports::AbilityRef {
        identity: notarium_core::ports::AbilityIdentity::Note {
            note: notarium_core::model::NoteRef {
                space_id: space.clone(),
                note_id: notarium_core::ids::NoteId::from_bytes([131; 16]),
            },
        },
        scope: notarium_core::ports::AbilityScope::Space(space.clone()),
        revision: notarium_core::ids::RevisionId::from_bytes([131; 16]),
    };
    let same_project_valid_role = notarium_core::ports::AbilityRef {
        identity: notarium_core::ports::AbilityIdentity::Note {
            note: notarium_core::model::NoteRef {
                space_id: space.clone(),
                note_id: notarium_core::ids::NoteId::from_bytes([132; 16]),
            },
        },
        scope: notarium_core::ports::AbilityScope::Project(project.clone()),
        revision: notarium_core::ids::RevisionId::from_bytes([132; 16]),
    };
    let other_space_valid_role = notarium_core::ports::AbilityRef {
        identity: notarium_core::ports::AbilityIdentity::Note {
            note: notarium_core::model::NoteRef {
                space_id: other_space.clone(),
                note_id: notarium_core::ids::NoteId::from_bytes([133; 16]),
            },
        },
        scope: notarium_core::ports::AbilityScope::Space(other_space.clone()),
        revision: notarium_core::ids::RevisionId::from_bytes([133; 16]),
    };
    let other_project_valid_role = notarium_core::ports::AbilityRef {
        identity: notarium_core::ports::AbilityIdentity::Note {
            note: notarium_core::model::NoteRef {
                space_id: space.clone(),
                note_id: notarium_core::ids::NoteId::from_bytes([134; 16]),
            },
        },
        scope: notarium_core::ports::AbilityScope::Project(other_proj.clone()),
        revision: notarium_core::ids::RevisionId::from_bytes([134; 16]),
    };
    let instance_valid_role = notarium_core::ports::AbilityRef {
        identity: notarium_core::ports::AbilityIdentity::Note {
            note: notarium_core::model::NoteRef {
                space_id: other_space.clone(),
                note_id: notarium_core::ids::NoteId::from_bytes([135; 16]),
            },
        },
        scope: notarium_core::ports::AbilityScope::Instance,
        revision: notarium_core::ids::RevisionId::from_bytes([135; 16]),
    };
    let valid_bind_space_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::BindEpisodeRole(
            notarium_core::ports::BindEpisodeRolePlan {
                already_active: true,
                role: same_space_valid_role.clone(),
                project_hint: Some(project.clone()),
                clear_project_hint: false,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ))
        .unwrap();
    let valid_bind_instance_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::BindEpisodeRole(
            notarium_core::ports::BindEpisodeRolePlan {
                already_active: true,
                role: instance_valid_role,
                project_hint: Some(project.clone()),
                clear_project_hint: false,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ))
        .unwrap();
    let bad_bind_other_space_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::BindEpisodeRole(
            notarium_core::ports::BindEpisodeRolePlan {
                already_active: true,
                role: other_space_valid_role.clone(),
                project_hint: Some(project.clone()),
                clear_project_hint: false,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ))
        .unwrap();
    let bad_bind_other_project_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::BindEpisodeRole(
            notarium_core::ports::BindEpisodeRolePlan {
                already_active: true,
                role: other_project_valid_role,
                project_hint: Some(project.clone()),
                clear_project_hint: false,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ))
        .unwrap();
    let bad_bind_contradictory_clear_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::BindEpisodeRole(
            notarium_core::ports::BindEpisodeRolePlan {
                already_active: false,
                role: same_space_valid_role.clone(),
                project_hint: Some(project.clone()),
                clear_project_hint: true,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ))
        .unwrap();
    let bad_bind_expected_mismatch_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::BindEpisodeRole(
            notarium_core::ports::BindEpisodeRolePlan {
                already_active: false,
                role: other_space_valid_role.clone(),
                project_hint: None,
                clear_project_hint: false,
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Project(
                    project.clone(),
                ),
            },
        ))
        .unwrap();
    let bad_start_other_space_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::StartEpisode(
            notarium_core::ports::StartEpisodePlan {
                expected: notarium_core::ids::ControlRevision::new(1).unwrap(),
                requested: notarium_core::ids::EpisodeId::from_bytes([136; 16]),
                project: Some(project.clone()),
                role: Some(other_space_valid_role.clone()),
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Any,
            },
        ))
        .unwrap();
    let bad_start_unscoped_project_role_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::StartEpisode(
            notarium_core::ports::StartEpisodePlan {
                expected: notarium_core::ids::ControlRevision::new(1).unwrap(),
                requested: notarium_core::ids::EpisodeId::from_bytes([137; 16]),
                project: None,
                role: Some(same_project_valid_role.clone()),
                expected_project_hint: notarium_core::ports::ExpectedEpisodeProject::Unscoped,
            },
        ))
        .unwrap();
    let structurally_invalid_skill = notarium_core::ports::AbilityRef {
        identity: notarium_core::ports::AbilityIdentity::Note {
            note: notarium_core::model::NoteRef {
                space_id: other_space.clone(),
                note_id: notarium_core::ids::NoteId::from_bytes([138; 16]),
            },
        },
        scope: notarium_core::ports::AbilityScope::Space(space.clone()),
        revision: notarium_core::ids::RevisionId::from_bytes([138; 16]),
    };
    let valid_sched_receipt_json = serde_json::json!({
        "value": {
            "id": notarium_core::ids::ScheduleId::from_bytes([139; 16]),
            "owner": PrincipalId::parse(&owner).unwrap(),
            "approved_skills": [&same_space_valid_role],
            "paused_reason": null,
            "revision": 1,
            "config_revision": 1,
            "next_slot": notarium_core::value::Timestamp::parse("2026-01-01T00:01:00Z").unwrap(),
        },
        "events": [],
    })
    .to_string();
    let bad_sched_receipt_json = serde_json::json!({
        "value": {
            "id": notarium_core::ids::ScheduleId::from_bytes([139; 16]),
            "owner": PrincipalId::parse(&owner).unwrap(),
            "approved_skills": [&structurally_invalid_skill],
            "paused_reason": null,
            "revision": 1,
            "config_revision": 1,
            "next_slot": notarium_core::value::Timestamp::parse("2026-01-01T00:01:00Z").unwrap(),
        },
        "events": [],
    })
    .to_string();
    let valid_mute_receipt_json = serde_json::json!({
        "value": notarium_core::ports::SetAbilityMute {
            ability: same_space_valid_role.identity.clone(),
            muted: true,
            expected: Some(notarium_core::ports::AbilityVersion {
                scope: notarium_core::ports::AbilityScope::Space(space.clone()),
                revision: notarium_core::ids::RevisionId::from_bytes([140; 16]),
            }),
        },
        "events": [],
    })
    .to_string();
    let bad_mute_cross_space_receipt_json = serde_json::json!({
        "value": notarium_core::ports::SetAbilityMute {
            ability: other_space_valid_role.identity.clone(),
            muted: true,
            expected: Some(notarium_core::ports::AbilityVersion {
                scope: notarium_core::ports::AbilityScope::Space(space.clone()),
                revision: notarium_core::ids::RevisionId::from_bytes([141; 16]),
            }),
        },
        "events": [],
    })
    .to_string();
    let bad_mute_system_name_receipt_json = serde_json::json!({
        "value": notarium_core::ports::SetAbilityMute {
            ability: notarium_core::ports::AbilityIdentity::System {
                name: "Invalid Name!".into(),
            },
            muted: true,
            expected: None,
        },
        "events": [],
    })
    .to_string();
    let bad_create_ability_dest_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::CreateAbility(
            notarium_core::ports::CreateAbilityPlan {
                history: notarium_core::model::HistoryScope {
                    space_id: space.clone(),
                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                },
                scope: notarium_core::ports::AbilityScope::Project(project.clone()),
                destination: notarium_core::ports::NoteDestination::EnsureSuffix {
                    base: Some(other_proj.folder_id.clone()),
                    suffix: ".abilities".into(),
                },
                note_id: notarium_core::ids::NoteId::from_bytes([170; 16]),
                resolved_skills: Vec::new(),
            },
        ))
        .unwrap();
    let bad_move_stripped_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::DirectNoteRoute(
            notarium_core::ports::DirectNoteRoutePlan {
                route: notarium_core::ports::NoteRoutePlan {
                    scope: notarium_core::model::HistoryScope {
                        space_id: space.clone(),
                        incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                    },
                    note: notarium_core::ids::NoteId::from_bytes([171; 16]),
                    revision: notarium_core::ids::RevisionId::from_bytes([171; 16]),
                    class: notarium_core::classes::DocClass::UserDoc,
                    project: None,
                },
                proof: notarium_core::ports::DirectProofPlan::Move {
                    slug_digest: notarium_core::ids::ContentDigest::from_bytes([4; 32]),
                    base: None,
                    stripped_segments: 1,
                    space_metadata_probed: false,
                },
            },
        ))
        .unwrap();
    let link_no_rev_json = serde_json::to_string(&notarium_core::ports::McpJournalEntry::LinkPlan(
        notarium_core::ports::JournaledLinkPlan {
            scope: notarium_core::model::HistoryScope {
                space_id: space.clone(),
                incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
            },
            source: notarium_core::ids::NoteId::from_bytes([172; 16]),
            source_class: notarium_core::classes::DocClass::UserDoc,
            source_project: None,
            expected_revision: None,
            target: notarium_core::ports::JournaledLinkTarget::Authored {
                name_digest: notarium_core::ids::ContentDigest::from_bytes([6; 32]),
            },
        },
    ))
    .unwrap();
    let bad_link_half_alias_json = serde_json::to_string(
        &notarium_core::ports::McpJournalEntry::LinkPlan(notarium_core::ports::JournaledLinkPlan {
            scope: notarium_core::model::HistoryScope {
                space_id: space.clone(),
                incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
            },
            source: notarium_core::ids::NoteId::from_bytes([173; 16]),
            source_class: notarium_core::classes::DocClass::UserDoc,
            source_project: None,
            expected_revision: Some(notarium_core::ids::RevisionId::from_bytes([173; 16])),
            target: notarium_core::ports::JournaledLinkTarget::Stable {
                note: notarium_core::ids::NoteId::from_bytes([174; 16]),
                project: None,
                class: notarium_core::classes::DocClass::UserDoc,
                alias_revision: Some(notarium_core::ids::RevisionId::from_bytes([174; 16])),
                alias_title_digest: None,
            },
        }),
    )
    .unwrap();
    let bad_user_memory_owner_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::MemoryRoute(
            notarium_core::ports::MemoryRoutePlan {
                scope: notarium_core::model::HistoryScope {
                    space_id: space.clone(),
                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                },
                target: notarium_core::ports::MemoryTarget::User {
                    owner: PrincipalId::from_bytes([0xee; 16]),
                },
            },
        ))
        .unwrap();
    let bad_folder_route_planned_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::FolderRoute(
            notarium_core::ports::FolderRoutePlan {
                scope: notarium_core::model::HistoryScope {
                    space_id: space.clone(),
                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                },
                folder: project.folder_id.clone(),
                revision: notarium_core::ids::RevisionId::from_bytes([175; 16]),
                mutation_class: notarium_core::classes::DocClass::UserDoc,
                is_project: false,
                contains_project: false,
                addressed_project: Some(project.folder_id.clone()),
                planned_project: Some(other_proj.folder_id.clone()),
                space_metadata_probed: false,
                operation: notarium_core::ports::FolderOperationPlan::Rename,
                ancestor_revisions: Vec::new(),
            },
        ))
        .unwrap();
    let bad_edit_skill_skills_json =
        serde_json::to_string(&notarium_core::ports::McpJournalEntry::EditAbility(
            notarium_core::ports::EditAbilityPlan {
                identity: same_space_valid_role.identity.clone(),
                history: notarium_core::model::HistoryScope {
                    space_id: space.clone(),
                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                },
                kind: notarium_core::classes::AbilityKind::Skill,
                version: notarium_core::ports::AbilityVersion {
                    scope: notarium_core::ports::AbilityScope::Space(space.clone()),
                    revision: notarium_core::ids::RevisionId::from_bytes([176; 16]),
                },
                resolved_skills: Some(vec![notarium_core::ports::AbilityIdentity::System {
                    name: "helper".into(),
                }]),
                rename_file: false,
                plan_digest: notarium_core::ids::ContentDigest::from_bytes([7; 32]),
            },
        ))
        .unwrap();

    // Positive boundary control: exactly 4,096 unique native v1 SpaceIds in
    // `selected_spaces`, valid typed `McpDedup` plans (including `plan`-first
    // `CreateLinkBindings`), and a valid `AgentSchedules` row must pass
    // validation on both SQLite and PostgreSQL.
    {
        let mut boundary_import = f.store.begin_target_import(restore()).await.unwrap();
        boundary_import
            .append(&[
                TargetRecord::Pats {
                    token_id: "0123456789aa".into(),
                    secret_hash: vec![9; 32],
                    user_id: owner.clone(),
                    name: "max-4096-spaces-pat".into(),
                    scope: "read".into(),
                    selected_spaces: Some(spaces_4096_json),
                    expires_at: None,
                    revoked_at: None,
                    last_used_at: None,
                    created_at: 1,
                    ability_write: 0,
                },
                TargetRecord::McpDedup {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    request_key: CommandKey::from_bytes([115; 16]).to_string(),
                    request_hash: vec![1; 32],
                    operation: "start_session".into(),
                    safe_result: valid_start_plan_json.clone(),
                    effect: "none".into(),
                    expires_at: 100,
                    state: "committed".into(),
                    owner_call: None,
                },
                TargetRecord::McpDedup {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    request_key: CommandKey::from_bytes([116; 16]).to_string(),
                    request_hash: vec![1; 32],
                    operation: "create_notes".into(),
                    safe_result: valid_plan_first_bindings_json,
                    effect: "write".into(),
                    expires_at: 100,
                    state: "committed".into(),
                    owner_call: None,
                },
                TargetRecord::McpDedup {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    request_key: CommandKey::from_bytes([140; 16]).to_string(),
                    request_hash: vec![1; 32],
                    operation: "use_role".into(),
                    safe_result: valid_bind_space_json,
                    effect: "write".into(),
                    expires_at: 100,
                    state: "committed".into(),
                    owner_call: None,
                },
                TargetRecord::McpDedup {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    request_key: CommandKey::from_bytes([141; 16]).to_string(),
                    request_hash: vec![1; 32],
                    operation: "use_role".into(),
                    safe_result: valid_bind_instance_json,
                    effect: "write".into(),
                    expires_at: 100,
                    state: "committed".into(),
                    owner_call: None,
                },
                TargetRecord::McpDedup {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    request_key: CommandKey::from_bytes([145; 16]).to_string(),
                    request_hash: vec![1; 32],
                    operation: "link_many".into(),
                    safe_result: link_no_rev_json.clone(),
                    effect: "write".into(),
                    expires_at: 100,
                    state: "committed".into(),
                    owner_call: None,
                },
                TargetRecord::AgentSessions {
                    session_id: EpisodeId::from_bytes([142; 16]).to_string(),
                    owner_id: owner.clone(),
                    name: Some("valid-bound-ep".into()),
                    project_id: Some(serde_json::to_string(&project).unwrap()),
                    active_role_id: Some(serde_json::to_string(&same_space_valid_role).unwrap()),
                    updated_at: 1,
                },
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: CommandKey::from_bytes([143; 16]).to_string(),
                    request_hash: vec![1; 32],
                    target: "create-schedule".into(),
                    expected: 0,
                    result_revision: Some(1),
                    state: "committed".into(),
                    safe_result: Some(valid_sched_receipt_json),
                    operation_id: None,
                    expires_at: 100,
                },
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: CommandKey::from_bytes([144; 16]).to_string(),
                    request_hash: vec![1; 32],
                    target: "set-ability-mute".into(),
                    expected: 0,
                    result_revision: Some(1),
                    state: "committed".into(),
                    safe_result: Some(valid_mute_receipt_json),
                    operation_id: None,
                    expires_at: 100,
                },
                TargetRecord::AgentSchedules {
                    schedule_id: notarium_core::ids::ScheduleId::from_bytes([117; 16]).to_string(),
                    owner_id: owner.clone(),
                    space_id: space.to_string(),
                    project_folder_id: None,
                    title: "Valid Sched".into(),
                    init_prompt: "hi".into(),
                    config_revision: 1,
                    cron_expr: "0 0 * * * *".into(),
                    timezone: "UTC".into(),
                    approved_role: valid_system_role_json.clone(),
                    approved_skills: "[]".into(),
                    paused_reason: None,
                    write_class_mask: 1,
                    budgets: valid_budgets_json.clone(),
                    misfire_policy: "coalesce_latest".into(),
                    next_slot_utc_ms: None,
                    deleted_at: None,
                    revision: 1,
                    created_at: 1,
                    updated_at: 1,
                },
            ])
            .await
            .expect(
                "4096 selected_spaces, plan-first CreateLinkBindings, and valid schedule must pass",
            );
        // Discard without committing so the main restore state below stays pristine.
        drop(boundary_import);
    }

    // Legacy non-v1 identifiers and recovery-stalling payloads across TargetRecord
    // variants must be rejected at import time on both SQLite and PostgreSQL.
    for (label, bad_record) in [
        ("legacy provider_call_log.call_id", {
            let mut r = base_valid_call(85);
            if let TargetRecord::ProviderCallLog { call_id, .. } = &mut r {
                *call_id = "abcdefghijkl".into();
            }
            r
        }),
        ("legacy provider_call_log.intent_key", {
            let mut r = base_valid_call(86);
            if let TargetRecord::ProviderCallLog { intent_key, .. } = &mut r {
                *intent_key = "abcdefghijkl".into();
            }
            r
        }),
        ("legacy provider_call_log.principal", {
            let mut r = base_valid_call(87);
            if let TargetRecord::ProviderCallLog { principal, .. } = &mut r {
                *principal = "abcdefghijkl".into();
            }
            r
        }),
        ("legacy provider_call_log.participating_spaces", {
            let mut r = base_valid_call(88);
            if let TargetRecord::ProviderCallLog {
                participating_spaces,
                ..
            } = &mut r
            {
                *participating_spaces = "[\"abcdefghijkl\"]".into();
            }
            r
        }),
        ("duplicate provider_call_log.participating_spaces", {
            let mut r = base_valid_call(89);
            if let TargetRecord::ProviderCallLog {
                participating_spaces,
                ..
            } = &mut r
            {
                *participating_spaces = serde_json::to_string(&[&space, &space]).unwrap();
            }
            r
        }),
        ("malformed provider_call_log.participating_spaces", {
            let mut r = base_valid_call(90);
            if let TargetRecord::ProviderCallLog {
                participating_spaces,
                ..
            } = &mut r
            {
                *participating_spaces = "not-json".into();
            }
            r
        }),
        ("legacy provider_call_log.dispatch_owner", {
            let mut r = base_valid_call(91);
            if let TargetRecord::ProviderCallLog { dispatch_owner, .. } = &mut r {
                *dispatch_owner = Some("abcdefghijkl".into());
            }
            r
        }),
        ("empty provider_call_log.bucket_keys", bad_empty_buckets),
        ("legacy provider_call_log.bucket_keys", bad_legacy_buckets),
        (
            "inconsistent provider_call_log.usage_source",
            bad_usage_exact_null,
        ),
        (
            "negative provider_call_log.created_at",
            bad_negative_created_at,
        ),
        (
            "non-canonical provider_call_log.scope_id",
            non_canonical_scope_id,
        ),
        ("legacy provider_call_log.scope_id", bad_scope_id),
        (
            "malformed provider_call_log.policy_epochs",
            bad_policy_epochs,
        ),
        (
            "legacy pats.selected_spaces",
            TargetRecord::Pats {
                token_id: "0123456789ab".into(),
                secret_hash: vec![1; 32],
                user_id: owner.clone(),
                name: "legacy-pat".into(),
                scope: "read".into(),
                selected_spaces: Some("[\"abcdefghijkl\"]".into()),
                expires_at: None,
                revoked_at: None,
                last_used_at: None,
                created_at: 1,
                ability_write: 0,
            },
        ),
        (
            "duplicate pats.selected_spaces",
            TargetRecord::Pats {
                token_id: "0123456789ac".into(),
                secret_hash: vec![1; 32],
                user_id: owner.clone(),
                name: "dup-pat".into(),
                scope: "read".into(),
                selected_spaces: Some(serde_json::to_string(&[&space, &space]).unwrap()),
                expires_at: None,
                revoked_at: None,
                last_used_at: None,
                created_at: 1,
                ability_write: 0,
            },
        ),
        (
            "legacy oauth_grants.selected_spaces",
            TargetRecord::OauthGrants {
                grant_id: OAuthGrantId::from_bytes([107; 16]).to_string(),
                user_id: owner.clone(),
                client_id: "client".into(),
                resource_uri: "https://resource.example/".into(),
                scope: "read".into(),
                selected_spaces: Some("[\"abcdefghijkl\"]".into()),
                revoked_at: None,
                revision: 1,
                created_at: 1,
                ability_write: 0,
            },
        ),
        (
            "legacy oauth_access_tokens.selected_spaces",
            TargetRecord::OauthAccessTokens {
                token_id: "0123456789ad".into(),
                token_hash: vec![1; 32],
                grant_id: OAuthGrantId::from_bytes([108; 16]).to_string(),
                family_id: None,
                refresh_id: None,
                resource_uri: "https://resource.example/".into(),
                scope: "read".into(),
                selected_spaces: Some("[\"abcdefghijkl\"]".into()),
                issued_at: 1,
                expires_at: 2,
                revoked_at: None,
                last_used_at: None,
                ability_write: 0,
            },
        ),
        (
            "malformed oauth_access_tokens.selected_spaces",
            TargetRecord::OauthAccessTokens {
                token_id: "0123456789ae".into(),
                token_hash: vec![1; 32],
                grant_id: OAuthGrantId::from_bytes([108; 16]).to_string(),
                family_id: None,
                refresh_id: None,
                resource_uri: "https://resource.example/".into(),
                scope: "read".into(),
                selected_spaces: Some("not-json".into()),
                issued_at: 1,
                expires_at: 2,
                revoked_at: None,
                last_used_at: None,
                ability_write: 0,
            },
        ),
        (
            "4097 pats.selected_spaces exceeds cap",
            TargetRecord::Pats {
                token_id: "0123456789af".into(),
                secret_hash: vec![1; 32],
                user_id: owner.clone(),
                name: "too-many-spaces-pat".into(),
                scope: "read".into(),
                selected_spaces: Some(spaces_4097_json),
                expires_at: None,
                revoked_at: None,
                last_used_at: None,
                created_at: 1,
                ability_write: 0,
            },
        ),
        (
            "non-hex12 oauth_refresh_tokens.rotated_to",
            TargetRecord::OauthRefreshTokens {
                token_id: "0123456789a0".into(),
                token_hash: vec![1; 32],
                family_id: OAuthFamilyId::from_bytes([108; 16]).to_string(),
                client_id: "client".into(),
                issued_at: 1,
                expires_at: 2,
                used_at: Some(1),
                revoked_at: None,
                rotated_to: Some("Az09_-bcDE12".into()),
            },
        ),
        (
            "non-hex12 oauth_access_tokens.refresh_id",
            TargetRecord::OauthAccessTokens {
                token_id: "0123456789a1".into(),
                token_hash: vec![1; 32],
                grant_id: OAuthGrantId::from_bytes([108; 16]).to_string(),
                family_id: None,
                refresh_id: Some("Az09_-bcDE12".into()),
                resource_uri: "https://resource.example/".into(),
                scope: "read".into(),
                selected_spaces: None,
                issued_at: 1,
                expires_at: 2,
                revoked_at: None,
                last_used_at: None,
                ability_write: 0,
            },
        ),
        (
            "malformed oauth_clients.redirect_uris",
            TargetRecord::OauthClients {
                client_id: "bad-client".into(),
                kind: "dcr".into(),
                redirect_uris: "not-a-json-array".into(),
                client_name: "Bad Client".into(),
                metadata_uri: None,
                metadata_digest: None,
                cache_expires_at: Some(100),
                activated_at: None,
                created_at: 1,
                last_seen_at: Some(1),
            },
        ),
        (
            "legacy oidc_transactions.bound_user",
            TargetRecord::OidcTransactions {
                transaction_id: RequestId::from_bytes([109; 16]).to_string(),
                state_hash: vec![1; 32],
                nonce_hash: vec![1; 32],
                flow_context_hash: vec![1; 32],
                key_id: KeyId::from_derived([1; 12]).to_string(),
                issuer: "https://idp.example/".into(),
                client_id: "client".into(),
                redirect_uri: "https://app.example/cb".into(),
                purpose: "link".into(),
                bound_user: Some("abcdefghijkl".into()),
                browser_binding_hash: vec![1; 32],
                expires_at: 2,
                consumed_at: None,
                created_at: 1,
            },
        ),
        (
            "legacy users.personal_space_id",
            TargetRecord::Users {
                user_id: PrincipalId::from_bytes([109; 16]).to_string(),
                username: "legacyuser".into(),
                email: None,
                display_name: "Legacy User".into(),
                password_hash: None,
                is_admin: 0,
                disabled_at: None,
                personal_space_id: Some("abcdefghijkl".into()),
                revision: 1,
                metadata_revision: 1,
                auth_version: 1,
                created_at: 1,
            },
        ),
        (
            "legacy oidc_transactions.transaction_id",
            TargetRecord::OidcTransactions {
                transaction_id: "abcdefghijkl".into(),
                state_hash: vec![1; 32],
                nonce_hash: vec![1; 32],
                flow_context_hash: vec![1; 32],
                key_id: KeyId::from_derived([1; 12]).to_string(),
                issuer: "https://idp.example/".into(),
                client_id: "client".into(),
                redirect_uri: "https://app.example/cb".into(),
                purpose: "login".into(),
                bound_user: None,
                browser_binding_hash: vec![1; 32],
                expires_at: 2,
                consumed_at: None,
                created_at: 1,
            },
        ),
        (
            "legacy provider_budget_buckets.budget_owner",
            TargetRecord::ProviderBudgetBuckets {
                budget_kind: "space".into(),
                budget_owner: "abcdefghijkl".into(),
                window_start_ms: 0,
                window_end_ms: 60_000,
                rpm_used: 0,
                tpm_reserved: 0,
                tpm_exact: 0,
            },
        ),
        (
            "legacy mcp_dedup.actor",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: "abcdefghijkl".into(),
                request_key: CommandKey::from_bytes([110; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "get_note".into(),
                safe_result: r#"{"kind":"invocation","plan":true}"#.into(),
                effect: "read".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "malformed mcp_dedup.safe_result",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([111; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "start_session".into(),
                safe_result: "not-json".into(),
                effect: "none".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "legacy EpisodeId inside mcp_dedup.safe_result StartEpisode",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([112; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "start_session".into(),
                safe_result: legacy_start_plan_json,
                effect: "none".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "legacy FolderRef inside mcp_dedup.safe_result StartEpisode",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([113; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "start_session".into(),
                safe_result: legacy_start_folder_json,
                effect: "none".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "mismatched operation for mcp_dedup.safe_result StartEpisode",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([114; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_note".into(),
                safe_result: valid_start_plan_json,
                effect: "none".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "duplicate JSON key in mcp_dedup.safe_result CreateLinkBindings",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([118; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_notes".into(),
                safe_result: dup_bindings_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "mismatched inner MemoryTarget for remember_about_project",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([119; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "remember_about_project".into(),
                safe_result: mismatched_memory_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "mismatched inner DirectProofPlan for delete_note",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([120; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "delete_note".into(),
                safe_result: mismatched_delete_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "mismatched inner FolderOperationPlan for rename_folder",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([121; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "rename_folder".into(),
                safe_result: mismatched_folder_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "cross-space AbilityRef inside mcp_dedup.safe_result StartEpisode",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([122; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "start_session".into(),
                safe_result: cross_space_start_role_json,
                effect: "none".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "mismatched Space(B) role with explicit project_hint in mcp_dedup BindEpisodeRole",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([150; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "use_role".into(),
                safe_result: bad_bind_other_space_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "mismatched Project(Q) role with explicit project_hint in mcp_dedup BindEpisodeRole",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([151; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "use_role".into(),
                safe_result: bad_bind_other_project_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "contradictory project_hint + clear_project_hint in mcp_dedup BindEpisodeRole",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([152; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "use_role".into(),
                safe_result: bad_bind_contradictory_clear_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "mismatched Space(B) role with expected Project(A/P) in mcp_dedup BindEpisodeRole",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([153; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "use_role".into(),
                safe_result: bad_bind_expected_mismatch_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "mismatched Space(B) role with explicit project in mcp_dedup StartEpisode",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([154; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "start_session".into(),
                safe_result: bad_start_other_space_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "project-scoped role on unscoped mcp_dedup StartEpisode",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([155; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "start_session".into(),
                safe_result: bad_start_unscoped_project_role_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "cross-space active_role_id vs project_id in AgentSessions",
            TargetRecord::AgentSessions {
                session_id: EpisodeId::from_bytes([156; 16]).to_string(),
                owner_id: owner.clone(),
                name: Some("bad-bound-ep".into()),
                project_id: Some(serde_json::to_string(&project).unwrap()),
                active_role_id: Some(serde_json::to_string(&other_space_valid_role).unwrap()),
                updated_at: 1,
            },
        ),
        (
            "project-scoped active_role_id without project_id in AgentSessions",
            TargetRecord::AgentSessions {
                session_id: EpisodeId::from_bytes([157; 16]).to_string(),
                owner_id: owner.clone(),
                name: Some("bad-unscoped-ep".into()),
                project_id: None,
                active_role_id: Some(serde_json::to_string(&same_project_valid_role).unwrap()),
                updated_at: 1,
            },
        ),
        (
            "cross-space approved_role in AgentSchedules",
            TargetRecord::AgentSchedules {
                schedule_id: notarium_core::ids::ScheduleId::from_bytes([158; 16]).to_string(),
                owner_id: owner.clone(),
                space_id: space.to_string(),
                project_folder_id: None,
                title: "Bad Role Sched".into(),
                init_prompt: "hi".into(),
                config_revision: 1,
                cron_expr: "0 0 * * * *".into(),
                timezone: "UTC".into(),
                approved_role: serde_json::to_string(&other_space_valid_role).unwrap(),
                approved_skills: "[]".into(),
                paused_reason: None,
                write_class_mask: 1,
                budgets: valid_budgets_json.clone(),
                misfire_policy: "coalesce_latest".into(),
                next_slot_utc_ms: None,
                deleted_at: None,
                revision: 1,
                created_at: 1,
                updated_at: 1,
            },
        ),
        (
            "downward project skill attached to space role in AgentSchedules",
            TargetRecord::AgentSchedules {
                schedule_id: notarium_core::ids::ScheduleId::from_bytes([159; 16]).to_string(),
                owner_id: owner.clone(),
                space_id: space.to_string(),
                project_folder_id: Some(project.folder_id.to_string()),
                title: "Bad Skill Sched".into(),
                init_prompt: "hi".into(),
                config_revision: 1,
                cron_expr: "0 0 * * * *".into(),
                timezone: "UTC".into(),
                approved_role: serde_json::to_string(&same_space_valid_role).unwrap(),
                approved_skills: serde_json::to_string(&[&same_project_valid_role]).unwrap(),
                paused_reason: None,
                write_class_mask: 1,
                budgets: valid_budgets_json.clone(),
                misfire_policy: "coalesce_latest".into(),
                next_slot_utc_ms: None,
                deleted_at: None,
                revision: 1,
                created_at: 1,
                updated_at: 1,
            },
        ),
        (
            "structurally invalid AbilityRef inside ControlCommands create-schedule receipt",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([160; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "create-schedule".into(),
                expected: 0,
                result_revision: Some(1),
                state: "committed".into(),
                safe_result: Some(bad_sched_receipt_json),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "mismatched Note/Space inside ControlCommands set-ability-mute receipt",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([161; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "set-ability-mute".into(),
                expected: 0,
                result_revision: Some(1),
                state: "committed".into(),
                safe_result: Some(bad_mute_cross_space_receipt_json),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "invalid System ability name inside ControlCommands set-ability-mute receipt",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([162; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "set-ability-mute".into(),
                expected: 0,
                result_revision: Some(1),
                state: "committed".into(),
                safe_result: Some(bad_mute_system_name_receipt_json),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "CreateAbility destination base mismatch vs Project scope in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([163; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_ability".into(),
                safe_result: bad_create_ability_dest_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "DirectNoteRoute move_note with base=None and stripped_segments=1 in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([164; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "move_note".into(),
                safe_result: bad_move_stripped_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "LinkPlan link with expected_revision=None in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([165; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "link".into(),
                safe_result: link_no_rev_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "LinkPlan Stable half-populated alias witness in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([166; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "link_many".into(),
                safe_result: bad_link_half_alias_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "MemoryRoute remember_about_user owner mismatch vs McpDedup.owner",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([167; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "remember_about_user".into(),
                safe_result: bad_user_memory_owner_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "FolderRoute contradictory addressed_project vs planned_project in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([168; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "rename_folder".into(),
                safe_result: bad_folder_route_planned_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "EditAbility Skill with non-empty resolved_skills in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([169; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "edit_ability".into(),
                safe_result: bad_edit_skill_skills_json,
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "FolderRoute move_folder with empty ancestor_revisions in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([170; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "move_folder".into(),
                safe_result: serde_json::to_string(&notarium_core::ports::McpJournalEntry::FolderRoute(
                    notarium_core::ports::FolderRoutePlan {
                        scope: notarium_core::model::HistoryScope {
                            space_id: space.clone(),
                            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                        },
                        folder: FolderId::from_bytes([170; 16]),
                        revision: notarium_core::ids::RevisionId::from_bytes([170; 16]),
                        mutation_class: notarium_core::classes::DocClass::UserDoc,
                        is_project: false,
                        contains_project: false,
                        addressed_project: None,
                        planned_project: None,
                        space_metadata_probed: false,
                        operation: notarium_core::ports::FolderOperationPlan::Move {
                            parent: FolderId::from_bytes([171; 16]),
                        },
                        ancestor_revisions: Vec::new(),
                    },
                ))
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "FolderRoute move_folder with mismatched ancestor_revisions[0] in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([171; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "move_folder".into(),
                safe_result: serde_json::to_string(&notarium_core::ports::McpJournalEntry::FolderRoute(
                    notarium_core::ports::FolderRoutePlan {
                        scope: notarium_core::model::HistoryScope {
                            space_id: space.clone(),
                            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                        },
                        folder: FolderId::from_bytes([170; 16]),
                        revision: notarium_core::ids::RevisionId::from_bytes([170; 16]),
                        mutation_class: notarium_core::classes::DocClass::UserDoc,
                        is_project: false,
                        contains_project: false,
                        addressed_project: None,
                        planned_project: None,
                        space_metadata_probed: false,
                        operation: notarium_core::ports::FolderOperationPlan::Move {
                            parent: FolderId::from_bytes([171; 16]),
                        },
                        ancestor_revisions: vec![(
                            FolderId::from_bytes([172; 16]),
                            notarium_core::ids::RevisionId::from_bytes([172; 16]),
                        )],
                    },
                ))
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "LinkPlan Stable self-link in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([172; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "link".into(),
                safe_result: serde_json::to_string(&notarium_core::ports::McpJournalEntry::LinkPlan(
                    notarium_core::ports::JournaledLinkPlan {
                        scope: notarium_core::model::HistoryScope {
                            space_id: space.clone(),
                            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                        },
                        source: notarium_core::ids::NoteId::from_bytes([172; 16]),
                        source_class: notarium_core::classes::DocClass::UserDoc,
                        source_project: None,
                        expected_revision: Some(notarium_core::ids::RevisionId::from_bytes([172; 16])),
                        target: notarium_core::ports::JournaledLinkTarget::Stable {
                            note: notarium_core::ids::NoteId::from_bytes([172; 16]),
                            project: None,
                            class: notarium_core::classes::DocClass::UserDoc,
                            alias_revision: None,
                            alias_title_digest: None,
                        },
                    },
                ))
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "ControlCommands bind-oidc mismatched saved account vs row.owner",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: PrincipalId::from_bytes([173; 16]).to_string(),
                command_key: CommandKey::from_bytes([173; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "bind-oidc".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::OidcIdentity {
                            issuer: "https://idp.example/".into(),
                            subject: "sub-173".into(),
                            account: PrincipalId::from_bytes([174; 16]),
                            created_at_ms: 1_000,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands link-oidc owner != actor",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: PrincipalId::from_bytes([175; 16]).to_string(),
                command_key: CommandKey::from_bytes([175; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "link-oidc".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::OidcIdentity {
                            issuer: "https://idp.example/".into(),
                            subject: "sub-175".into(),
                            account: PrincipalId::parse(&owner).unwrap(),
                            created_at_ms: 1_000,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands create-provider-resource mismatched saved owner",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([176; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "create-provider-resource".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::ProviderResourceInfo {
                            id: ProviderResourceId::from_bytes([176; 16]),
                            owner: PrincipalId::from_bytes([177; 16]),
                            name: "Res".into(),
                            wire: notarium_core::ports::ProviderWireKind::OpenaiCompatible,
                            base_url: "https://api.example/v1".into(),
                            credential: None,
                            secret_headers: Vec::new(),
                            timeout_ms: 10_000,
                            limits: notarium_core::ports::ProviderLimits::default(),
                            disabled: false,
                            consent_epoch: 1,
                            revision: notarium_core::ids::ControlRevision::ZERO,
                            default_model: None,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands set-ability-mute owner != actor",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: PrincipalId::from_bytes([178; 16]).to_string(),
                command_key: CommandKey::from_bytes([178; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "set-ability-mute".into(),
                expected: 0,
                result_revision: Some(1),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::SetAbilityMute {
                            ability: notarium_core::ports::AbilityIdentity::System { name: "base".into() },
                            muted: true,
                            expected: None,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands set-ability-mute expected == 0 with result_revision == 0",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([179; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "set-ability-mute".into(),
                expected: 0,
                result_revision: Some(0),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::SetAbilityMute {
                            ability: notarium_core::ports::AbilityIdentity::System { name: "base".into() },
                            muted: true,
                            expected: None,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands set-ability-mute expected == 1 with non-incremented result_revision == 1",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([180; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "set-ability-mute".into(),
                expected: 1,
                result_revision: Some(1),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::SetAbilityMute {
                            ability: notarium_core::ports::AbilityIdentity::System { name: "base".into() },
                            muted: true,
                            expected: None,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "OauthClients empty redirect_uris array",
            TargetRecord::OauthClients {
                client_id: "empty-redirects".into(),
                kind: "dcr".into(),
                redirect_uris: "[]".into(),
                client_name: "Empty Redirects".into(),
                metadata_uri: None,
                metadata_digest: None,
                cache_expires_at: None,
                activated_at: None,
                created_at: 1,
                last_seen_at: None,
            },
        ),
        (
            "OauthClients invalid non-HTTPS non-loopback redirect_uri",
            TargetRecord::OauthClients {
                client_id: "http-redirects".into(),
                kind: "dcr".into(),
                redirect_uris: "[\"http://evil.example/cb\"]".into(),
                client_name: "Insecure Redirect".into(),
                metadata_uri: None,
                metadata_digest: None,
                cache_expires_at: None,
                activated_at: None,
                created_at: 1,
                last_seen_at: None,
            },
        ),
        (
            "ProviderCallLog scope_id account with model_id and participating_spaces",
            TargetRecord::ProviderCallLog {
                call_id: RequestId::from_bytes([181; 16]).to_string(),
                owner_id: owner.clone(),
                principal: owner.clone(),
                run_id: None,
                scope_id: "account".into(),
                intent_key: CommandKey::from_bytes([181; 16]).to_string(),
                request_hash: vec![181; 32],
                resource_id: res_id.clone(),
                credential_id: None,
                policy_epochs: "[2,1,1,null,[],null]".into(),
                participating_spaces: serde_json::to_string(&[&space]).unwrap(),
                model_id: Some(ModelProfileId::from_bytes([181; 16]).to_string()),
                reserved_tokens: 10,
                bucket_keys: valid_call_buckets.clone(),
                delivery_state: "sending".into(),
                outcome: None,
                usage_source: "unknown".into(),
                input_tokens: None,
                output_tokens: None,
                diagnostic: None,
                dispatch_owner: Some(RequestId::from_bytes([182; 16]).to_string()),
                created_at: 1_000,
                settled_at: None,
            },
        ),
        (
            "ProviderCallLog scope_id account with owner_id != principal",
            TargetRecord::ProviderCallLog {
                call_id: RequestId::from_bytes([183; 16]).to_string(),
                owner_id: owner.clone(),
                principal: PrincipalId::from_bytes([184; 16]).to_string(),
                run_id: None,
                scope_id: "account".into(),
                intent_key: CommandKey::from_bytes([183; 16]).to_string(),
                request_hash: vec![183; 32],
                resource_id: res_id.clone(),
                credential_id: None,
                policy_epochs: "[2,1,1,null,[],null]".into(),
                participating_spaces: "[]".into(),
                model_id: None,
                reserved_tokens: 0,
                bucket_keys: serde_json::json!([{
                    "kind": "resource",
                    "owner": res_id,
                    "start": 0,
                    "end": 60_000,
                }])
                .to_string(),
                delivery_state: "settled".into(),
                outcome: Some("completed".into()),
                usage_source: "exact".into(),
                input_tokens: Some(0),
                output_tokens: Some(0),
                diagnostic: None,
                dispatch_owner: None,
                created_at: 1_000,
                settled_at: Some(1_000),
            },
        ),
        (
            "ProviderCallLog scope_id account with positive exact token usage",
            TargetRecord::ProviderCallLog {
                call_id: RequestId::from_bytes([185; 16]).to_string(),
                owner_id: owner.clone(),
                principal: owner.clone(),
                run_id: None,
                scope_id: "account".into(),
                intent_key: CommandKey::from_bytes([185; 16]).to_string(),
                request_hash: vec![185; 32],
                resource_id: res_id.clone(),
                credential_id: None,
                policy_epochs: "[2,1,1,null,[],null]".into(),
                participating_spaces: "[]".into(),
                model_id: None,
                reserved_tokens: 0,
                bucket_keys: serde_json::json!([{
                    "kind": "resource",
                    "owner": res_id,
                    "start": 0,
                    "end": 60_000,
                }])
                .to_string(),
                delivery_state: "settled".into(),
                outcome: Some("completed".into()),
                usage_source: "exact".into(),
                input_tokens: Some(1),
                output_tokens: Some(0),
                diagnostic: None,
                dispatch_owner: None,
                created_at: 1_000,
                settled_at: Some(1_000),
            },
        ),
        (
            "OauthClients more than 10 valid redirect_uris",
            TargetRecord::OauthClients {
                client_id: "eleven-redirects".into(),
                kind: "dcr".into(),
                redirect_uris: serde_json::to_string(
                    &(0..11)
                        .map(|i| format!("https://client.example/cb/{i}"))
                        .collect::<Vec<_>>(),
                )
                .unwrap(),
                client_name: "Eleven Redirects".into(),
                metadata_uri: None,
                metadata_digest: None,
                cache_expires_at: None,
                activated_at: None,
                created_at: 1,
                last_seen_at: None,
            },
        ),
        (
            "FolderRoute move_folder duplicate FolderId in ancestor_revisions in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([186; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "move_folder".into(),
                safe_result: serde_json::to_string(&notarium_core::ports::McpJournalEntry::FolderRoute(
                    notarium_core::ports::FolderRoutePlan {
                        scope: notarium_core::model::HistoryScope {
                            space_id: space.clone(),
                            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                        },
                        folder: FolderId::from_bytes([186; 16]),
                        revision: notarium_core::ids::RevisionId::from_bytes([186; 16]),
                        mutation_class: notarium_core::classes::DocClass::UserDoc,
                        is_project: false,
                        contains_project: false,
                        addressed_project: None,
                        planned_project: None,
                        space_metadata_probed: false,
                        operation: notarium_core::ports::FolderOperationPlan::Move {
                            parent: FolderId::from_bytes([187; 16]),
                        },
                        ancestor_revisions: vec![
                            (
                                FolderId::from_bytes([187; 16]),
                                notarium_core::ids::RevisionId::from_bytes([187; 16]),
                            ),
                            (
                                FolderId::from_bytes([187; 16]),
                                notarium_core::ids::RevisionId::from_bytes([188; 16]),
                            ),
                        ],
                    },
                ))
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "LinkPlan Stable cross-project populated alias in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([189; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "link".into(),
                safe_result: serde_json::to_string(&notarium_core::ports::McpJournalEntry::LinkPlan(
                    notarium_core::ports::JournaledLinkPlan {
                        scope: notarium_core::model::HistoryScope {
                            space_id: space.clone(),
                            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                        },
                        source: notarium_core::ids::NoteId::from_bytes([189; 16]),
                        source_class: notarium_core::classes::DocClass::UserDoc,
                        source_project: Some(FolderId::from_bytes([189; 16])),
                        expected_revision: Some(notarium_core::ids::RevisionId::from_bytes([189; 16])),
                        target: notarium_core::ports::JournaledLinkTarget::Stable {
                            note: notarium_core::ids::NoteId::from_bytes([190; 16]),
                            project: Some(FolderId::from_bytes([190; 16])),
                            class: notarium_core::classes::DocClass::UserDoc,
                            alias_revision: Some(notarium_core::ids::RevisionId::from_bytes([190; 16])),
                            alias_title_digest: Some(ContentDigest::from_bytes([190; 32])),
                        },
                    },
                ))
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "McpDedup mismatched PrincipalId actor != owner",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: PrincipalId::from_bytes([191; 16]).to_string(),
                request_key: CommandKey::from_bytes([191; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_note".into(),
                safe_result: r#"{"kind":"invocation","plan":true}"#.into(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "ControlCommands set-context-pin revision == ZERO",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([192; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "set-context-pin".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::ContextScopeInfo {
                            scope: notarium_core::ports::ContextScope::Personal,
                            revision: notarium_core::ids::ControlRevision::ZERO,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands revoke-oauth-grant owner != actor",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: PrincipalId::from_bytes([193; 16]).to_string(),
                command_key: CommandKey::from_bytes([193; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "revoke-oauth-grant".into(),
                expected: 1,
                result_revision: Some(1),
                state: "committed".into(),
                safe_result: Some(r#"{"value":null,"events":[]}"#.into()),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands request-provider-attachment Space with Approved state",
            {
                let req_key = CommandKey::from_bytes([194; 16]).to_string();
                let req_hash = vec![1; 32];
                let mut h = blake3::Hasher::new();
                h.update(b"notarium:command-revocation-event:v1:");
                let target = "request-provider-attachment";
                h.update(&(target.len() as u64).to_be_bytes());
                h.update(target.as_bytes());
                h.update(&(owner.len() as u64).to_be_bytes());
                h.update(owner.as_bytes());
                h.update(&(owner.len() as u64).to_be_bytes());
                h.update(owner.as_bytes());
                h.update(&(req_key.len() as u64).to_be_bytes());
                h.update(req_key.as_bytes());
                h.update(&(req_hash.len() as u64).to_be_bytes());
                h.update(&req_hash);
                h.update(&0u64.to_be_bytes());
                let mut ev = [0u8; 16];
                ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: req_key,
                    request_hash: req_hash,
                    target: target.into(),
                    expected: 1,
                    result_revision: Some(2),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": notarium_core::ports::ProviderAttachmentInfo {
                                id: RequestId::from_bytes([194; 16]),
                                resource: ProviderResourceId::parse(&res_id).unwrap(),
                                target: notarium_core::ports::ProviderAttachmentTarget::Space(space.clone()),
                                disclosure: notarium_core::ports::ProviderDisclosure {
                                    classes: std::collections::BTreeSet::from([notarium_core::classes::DocClass::UserDoc]),
                                },
                                state: notarium_core::ports::ProviderAttachmentState::Approved,
                                resource_consent_epoch: 1,
                                credential_consent_epoch: None,
                                expires_at_ms: None,
                                revision: notarium_core::ids::ControlRevision::ZERO,
                            },
                            "events": [RequestId::from_bytes(ev)],
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: 100,
                }
            },
        ),
        (
            "ControlCommands approve-provider-attachment with Pending state",
            {
                let req_key = CommandKey::from_bytes([195; 16]).to_string();
                let req_hash = vec![1; 32];
                let mut h = blake3::Hasher::new();
                h.update(b"notarium:command-revocation-event:v1:");
                let target = "approve-provider-attachment";
                h.update(&(target.len() as u64).to_be_bytes());
                h.update(target.as_bytes());
                h.update(&(owner.len() as u64).to_be_bytes());
                h.update(owner.as_bytes());
                h.update(&(owner.len() as u64).to_be_bytes());
                h.update(owner.as_bytes());
                h.update(&(req_key.len() as u64).to_be_bytes());
                h.update(req_key.as_bytes());
                h.update(&(req_hash.len() as u64).to_be_bytes());
                h.update(&req_hash);
                h.update(&0u64.to_be_bytes());
                let mut ev = [0u8; 16];
                ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: req_key,
                    request_hash: req_hash,
                    target: target.into(),
                    expected: 1,
                    result_revision: Some(2),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": notarium_core::ports::ProviderAttachmentInfo {
                                id: RequestId::from_bytes([195; 16]),
                                resource: ProviderResourceId::parse(&res_id).unwrap(),
                                target: notarium_core::ports::ProviderAttachmentTarget::Space(space.clone()),
                                disclosure: notarium_core::ports::ProviderDisclosure {
                                    classes: std::collections::BTreeSet::from([notarium_core::classes::DocClass::UserDoc]),
                                },
                                state: notarium_core::ports::ProviderAttachmentState::Pending,
                                resource_consent_epoch: 1,
                                credential_consent_epoch: None,
                                expires_at_ms: None,
                                revision: notarium_core::ids::ControlRevision::new(1).unwrap(),
                            },
                            "events": [RequestId::from_bytes(ev)],
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: 100,
                }
            },
        ),
        (
            "ControlCommands set-account-disabled self-disable owner == actor",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([196; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "set-account-disabled".into(),
                expected: 1,
                result_revision: Some(1),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::AccountInfo {
                            id: PrincipalId::parse(&owner).unwrap(),
                            username: "owner".into(),
                            email: None,
                            display_name: "Owner".into(),
                            personal_space: Some(space.clone()),
                            is_admin: true,
                            disabled: false,
                            revision: notarium_core::ids::ControlRevision::new(1).unwrap(),
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "LinkPlan link_many Stable with expected_revision Some in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([197; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "link_many".into(),
                safe_result: serde_json::to_string(&notarium_core::ports::McpJournalEntry::LinkPlan(
                    notarium_core::ports::JournaledLinkPlan {
                        scope: notarium_core::model::HistoryScope {
                            space_id: space.clone(),
                            incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                        },
                        source: notarium_core::ids::NoteId::from_bytes([197; 16]),
                        source_class: notarium_core::classes::DocClass::UserDoc,
                        source_project: Some(FolderId::from_bytes([197; 16])),
                        expected_revision: Some(notarium_core::ids::RevisionId::from_bytes([197; 16])),
                        target: notarium_core::ports::JournaledLinkTarget::Stable {
                            note: notarium_core::ids::NoteId::from_bytes([198; 16]),
                            project: Some(FolderId::from_bytes([197; 16])),
                            class: notarium_core::classes::DocClass::UserDoc,
                            alias_revision: None,
                            alias_title_digest: None,
                        },
                    },
                ))
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "CreatePathSuffix stripped_segments 257 in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([198; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_note".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::CreatePathSuffix(
                        notarium_core::ports::CreatePathSuffixPlan {
                            stripped_segments: 257,
                            space_metadata_probed: false,
                            raw_path_digest: ContentDigest::from_bytes([198; 32]),
                        },
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "DirectNoteRoute Move base Some with stripped_segments 257 in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([199; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "move_note".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::DirectNoteRoute(
                        notarium_core::ports::DirectNoteRoutePlan {
                            route: notarium_core::ports::NoteRoutePlan {
                                scope: notarium_core::model::HistoryScope {
                                    space_id: space.clone(),
                                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                                },
                                note: notarium_core::ids::NoteId::from_bytes([199; 16]),
                                revision: notarium_core::ids::RevisionId::from_bytes([199; 16]),
                                class: notarium_core::classes::DocClass::UserDoc,
                                project: None,
                            },
                            proof: notarium_core::ports::DirectProofPlan::Move {
                                slug_digest: ContentDigest::from_bytes([199; 32]),
                                base: Some(FolderId::from_bytes([199; 16])),
                                stripped_segments: 257,
                                space_metadata_probed: false,
                            },
                        },
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "CreateLinkTargets empty targets in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([200; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_note".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::CreateLinkTargets(
                        notarium_core::ports::CreateLinkTargetsPlan {
                            targets: Vec::new(),
                            space_metadata_probed: false,
                        },
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "CreateLinkTargets 101 targets in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([201; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_notes".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::CreateLinkTargets(
                        notarium_core::ports::CreateLinkTargetsPlan {
                            targets: (0u64..101)
                                .map(|i| {
                                    let mut b = [0u8; 16];
                                    b[..8].copy_from_slice(&(i + 1).to_le_bytes());
                                    (
                                        notarium_core::ids::NoteId::from_bytes(b),
                                        None,
                                        notarium_core::classes::DocClass::UserDoc,
                                    )
                                })
                                .collect(),
                            space_metadata_probed: false,
                        },
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "CreateLinkBindings index 100 in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([202; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_notes".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::CreateLinkBindings(
                        std::collections::BTreeMap::from([(
                            100usize,
                            notarium_core::ids::NoteId::from_bytes([202; 16]),
                        )]),
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "ControlCommands request-provider-attachment empty disclosure classes",
            {
                let req_key = CommandKey::from_bytes([203; 16]).to_string();
                let req_hash = vec![1; 32];
                let ev0 = {
                    let mut h = blake3::Hasher::new();
                    h.update(b"notarium:command-revocation-event:v1:");
                    let target = "request-provider-attachment";
                    h.update(&(target.len() as u64).to_be_bytes());
                    h.update(target.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(req_key.len() as u64).to_be_bytes());
                    h.update(req_key.as_bytes());
                    h.update(&(req_hash.len() as u64).to_be_bytes());
                    h.update(&req_hash);
                    h.update(&0u64.to_be_bytes());
                    let mut ev = [0u8; 16];
                    ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
                    RequestId::from_bytes(ev)
                };
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: req_key,
                    request_hash: req_hash,
                    target: "request-provider-attachment".into(),
                    expected: 1,
                    result_revision: Some(2),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": notarium_core::ports::ProviderAttachmentInfo {
                                id: RequestId::from_bytes([203; 16]),
                                resource: ProviderResourceId::parse(&res_id).unwrap(),
                                target: notarium_core::ports::ProviderAttachmentTarget::Space(space.clone()),
                                disclosure: notarium_core::ports::ProviderDisclosure {
                                    classes: std::collections::BTreeSet::new(),
                                },
                                state: notarium_core::ports::ProviderAttachmentState::Pending,
                                resource_consent_epoch: 1,
                                credential_consent_epoch: None,
                                expires_at_ms: None,
                                revision: notarium_core::ids::ControlRevision::ZERO,
                            },
                            "events": [ev0],
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: 100,
                }
            },
        ),
        (
            "ControlCommands approve-provider-attachment EncryptedNote disclosure",
            {
                let req_key = CommandKey::from_bytes([204; 16]).to_string();
                let req_hash = vec![1; 32];
                let ev0 = {
                    let mut h = blake3::Hasher::new();
                    h.update(b"notarium:command-revocation-event:v1:");
                    let target = "approve-provider-attachment";
                    h.update(&(target.len() as u64).to_be_bytes());
                    h.update(target.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(req_key.len() as u64).to_be_bytes());
                    h.update(req_key.as_bytes());
                    h.update(&(req_hash.len() as u64).to_be_bytes());
                    h.update(&req_hash);
                    h.update(&0u64.to_be_bytes());
                    let mut ev = [0u8; 16];
                    ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
                    RequestId::from_bytes(ev)
                };
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: req_key,
                    request_hash: req_hash,
                    target: "approve-provider-attachment".into(),
                    expected: 1,
                    result_revision: Some(2),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": notarium_core::ports::ProviderAttachmentInfo {
                                id: RequestId::from_bytes([204; 16]),
                                resource: ProviderResourceId::parse(&res_id).unwrap(),
                                target: notarium_core::ports::ProviderAttachmentTarget::Space(space.clone()),
                                disclosure: notarium_core::ports::ProviderDisclosure {
                                    classes: std::collections::BTreeSet::from([
                                        notarium_core::classes::DocClass::UserDoc,
                                        notarium_core::classes::DocClass::EncryptedNote,
                                    ]),
                                },
                                state: notarium_core::ports::ProviderAttachmentState::Approved,
                                resource_consent_epoch: 1,
                                credential_consent_epoch: None,
                                expires_at_ms: None,
                                revision: notarium_core::ids::ControlRevision::new(1).unwrap(),
                            },
                            "events": [ev0],
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: 100,
                }
            },
        ),
        (
            "ControlCommands request-provider-attachment Space with 2 events",
            {
                let req_key = CommandKey::from_bytes([205; 16]).to_string();
                let req_hash = vec![1; 32];
                let make_ev = |idx: u64| {
                    let mut h = blake3::Hasher::new();
                    h.update(b"notarium:command-revocation-event:v1:");
                    let target = "request-provider-attachment";
                    h.update(&(target.len() as u64).to_be_bytes());
                    h.update(target.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(req_key.len() as u64).to_be_bytes());
                    h.update(req_key.as_bytes());
                    h.update(&(req_hash.len() as u64).to_be_bytes());
                    h.update(&req_hash);
                    h.update(&idx.to_be_bytes());
                    let mut ev = [0u8; 16];
                    ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
                    RequestId::from_bytes(ev)
                };
                let evs = [make_ev(0), make_ev(1)];
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: req_key,
                    request_hash: req_hash,
                    target: "request-provider-attachment".into(),
                    expected: 1,
                    result_revision: Some(2),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": notarium_core::ports::ProviderAttachmentInfo {
                                id: RequestId::from_bytes([205; 16]),
                                resource: ProviderResourceId::parse(&res_id).unwrap(),
                                target: notarium_core::ports::ProviderAttachmentTarget::Space(space.clone()),
                                disclosure: notarium_core::ports::ProviderDisclosure {
                                    classes: std::collections::BTreeSet::from([
                                        notarium_core::classes::DocClass::UserDoc,
                                    ]),
                                },
                                state: notarium_core::ports::ProviderAttachmentState::Pending,
                                resource_consent_epoch: 1,
                                credential_consent_epoch: None,
                                expires_at_ms: None,
                                revision: notarium_core::ids::ControlRevision::ZERO,
                            },
                            "events": evs,
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: 100,
                }
            },
        ),
        (
            "ControlCommands create-provider-credential consent_epoch 0",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([206; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "create-provider-credential".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::ProviderCredentialInfo {
                            id: CredentialId::from_bytes([206; 16]),
                            name: "Cred".into(),
                            injection: notarium_core::ports::CredentialInjection {
                                header: "Authorization".into(),
                                prefix: "Bearer ".into(),
                            },
                            has_secret: true,
                            disabled: false,
                            limits: notarium_core::ports::ProviderLimits::default(),
                            consent_epoch: 0,
                            revision: notarium_core::ids::ControlRevision::ZERO,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands create-provider-resource consent_epoch 0",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([207; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "create-provider-resource".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::ProviderResourceInfo {
                            id: ProviderResourceId::from_bytes([207; 16]),
                            owner: PrincipalId::parse(&owner).unwrap(),
                            name: "Res".into(),
                            wire: notarium_core::ports::ProviderWireKind::OpenaiCompatible,
                            base_url: "https://provider.example/v1".into(),
                            secret_headers: Vec::new(),
                            credential: None,
                            consent_epoch: 0,
                            default_model: None,
                            timeout_ms: 30_000,
                            limits: notarium_core::ports::ProviderLimits::default(),
                            disabled: false,
                            revision: notarium_core::ids::ControlRevision::ZERO,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands set-account-disabled disabling with 2 events",
            {
                let req_key = CommandKey::from_bytes([208; 16]).to_string();
                let req_hash = vec![1; 32];
                let admin = PrincipalId::from_bytes([208; 16]).to_string();
                let make_ev = |idx: u64| {
                    let mut h = blake3::Hasher::new();
                    h.update(b"notarium:command-revocation-event:v1:");
                    let target = "set-account-disabled";
                    h.update(&(target.len() as u64).to_be_bytes());
                    h.update(target.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(admin.len() as u64).to_be_bytes());
                    h.update(admin.as_bytes());
                    h.update(&(req_key.len() as u64).to_be_bytes());
                    h.update(req_key.as_bytes());
                    h.update(&(req_hash.len() as u64).to_be_bytes());
                    h.update(&req_hash);
                    h.update(&idx.to_be_bytes());
                    let mut ev = [0u8; 16];
                    ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
                    RequestId::from_bytes(ev)
                };
                let evs = [make_ev(0), make_ev(1)];
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: admin,
                    command_key: req_key,
                    request_hash: req_hash,
                    target: "set-account-disabled".into(),
                    expected: 1,
                    result_revision: Some(2),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": notarium_core::ports::AccountInfo {
                                id: PrincipalId::parse(&owner).unwrap(),
                                username: "owner".into(),
                                email: None,
                                display_name: "Owner".into(),
                                personal_space: Some(space.clone()),
                                is_admin: false,
                                disabled: true,
                                revision: notarium_core::ids::ControlRevision::new(2).unwrap(),
                            },
                            "events": evs,
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: 100,
                }
            },
        ),
        (
            "ProviderCallLog HistoryScope with reserved_tokens 0",
            TargetRecord::ProviderCallLog {
                call_id: RequestId::from_bytes([209; 16]).to_string(),
                owner_id: owner.clone(),
                principal: owner.clone(),
                run_id: None,
                scope_id: valid_call_scope.clone(),
                intent_key: CommandKey::from_bytes([209; 16]).to_string(),
                request_hash: vec![209; 32],
                resource_id: res_id.clone(),
                credential_id: None,
                policy_epochs: "[2,1,1,null,[],null]".into(),
                participating_spaces: serde_json::to_string(&[&space]).unwrap(),
                model_id: Some(ModelProfileId::from_bytes([209; 16]).to_string()),
                reserved_tokens: 0,
                bucket_keys: valid_call_buckets.clone(),
                delivery_state: "sending".into(),
                outcome: None,
                usage_source: "unknown".into(),
                input_tokens: None,
                output_tokens: None,
                diagnostic: None,
                dispatch_owner: Some(RequestId::from_bytes([210; 16]).to_string()),
                created_at: 1_000,
                settled_at: None,
            },
        ),
        (
            "CreateProject project_prefix_digest depth 257 in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([211; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "create_note".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::CreateProject(
                        notarium_core::ports::ProjectRoutePlan {
                            reference: project.clone(),
                            scope: notarium_core::model::HistoryScope {
                                space_id: space.clone(),
                                incarnation: notarium_core::ids::HistoryIncarnation::from_bytes(
                                    [3; 16],
                                ),
                            },
                            project_prefix_digest: (
                                notarium_core::model::MAX_FOLDER_DEPTH as u16 + 1,
                                notarium_core::ids::ContentDigest::from_bytes([11; 32]),
                            ),
                            leaf_prefix_digest: notarium_core::ids::ContentDigest::from_bytes(
                                [12; 32],
                            ),
                            space_metadata_probed: false,
                        },
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "FolderRoute rename_folder 257 ancestors in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([212; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "rename_folder".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::FolderRoute(
                        notarium_core::ports::FolderRoutePlan {
                            scope: notarium_core::model::HistoryScope {
                                space_id: space.clone(),
                                incarnation: notarium_core::ids::HistoryIncarnation::from_bytes(
                                    [3; 16],
                                ),
                            },
                            folder: FolderId::from_bytes([212; 16]),
                            revision: notarium_core::ids::RevisionId::from_bytes([212; 16]),
                            mutation_class: notarium_core::classes::DocClass::UserDoc,
                            is_project: false,
                            contains_project: false,
                            addressed_project: None,
                            planned_project: None,
                            space_metadata_probed: false,
                            operation: notarium_core::ports::FolderOperationPlan::Rename,
                            ancestor_revisions: (0usize..=notarium_core::model::MAX_FOLDER_DEPTH)
                                .map(|i| {
                                    let mut b = [0u8; 16];
                                    b[..8].copy_from_slice(&((i as u64) + 1000).to_le_bytes());
                                    (
                                        FolderId::from_bytes(b),
                                        notarium_core::ids::RevisionId::from_bytes(b),
                                    )
                                })
                                .collect(),
                        },
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "FolderRoute rename_project 257 ancestors in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([213; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "rename_project".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::FolderRoute(
                        notarium_core::ports::FolderRoutePlan {
                            scope: notarium_core::model::HistoryScope {
                                space_id: space.clone(),
                                incarnation: notarium_core::ids::HistoryIncarnation::from_bytes(
                                    [3; 16],
                                ),
                            },
                            folder: FolderId::from_bytes([213; 16]),
                            revision: notarium_core::ids::RevisionId::from_bytes([213; 16]),
                            mutation_class: notarium_core::classes::DocClass::UserDoc,
                            is_project: true,
                            contains_project: true,
                            addressed_project: Some(FolderId::from_bytes([213; 16])),
                            planned_project: Some(FolderId::from_bytes([213; 16])),
                            space_metadata_probed: false,
                            operation: notarium_core::ports::FolderOperationPlan::RenameProject,
                            ancestor_revisions: (0usize..=notarium_core::model::MAX_FOLDER_DEPTH)
                                .map(|i| {
                                    let mut b = [0u8; 16];
                                    b[..8].copy_from_slice(&((i as u64) + 2000).to_le_bytes());
                                    (
                                        FolderId::from_bytes(b),
                                        notarium_core::ids::RevisionId::from_bytes(b),
                                    )
                                })
                                .collect(),
                        },
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "FolderRoute move_folder 258 ancestors in mcp_dedup",
            {
                let ancestors: Vec<(FolderId, notarium_core::ids::RevisionId)> = (0usize
                    ..=(notarium_core::model::MAX_FOLDER_DEPTH + 1))
                    .map(|i| {
                        let mut b = [0u8; 16];
                        b[..8].copy_from_slice(&((i as u64) + 3000).to_le_bytes());
                        (
                            FolderId::from_bytes(b),
                            notarium_core::ids::RevisionId::from_bytes(b),
                        )
                    })
                    .collect();
                let parent = ancestors[0].0.clone();
                TargetRecord::McpDedup {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    request_key: CommandKey::from_bytes([214; 16]).to_string(),
                    request_hash: vec![1; 32],
                    operation: "move_folder".into(),
                    safe_result: serde_json::to_string(
                        &notarium_core::ports::McpJournalEntry::FolderRoute(
                            notarium_core::ports::FolderRoutePlan {
                                scope: notarium_core::model::HistoryScope {
                                    space_id: space.clone(),
                                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes(
                                        [3; 16],
                                    ),
                                },
                                folder: FolderId::from_bytes([214; 16]),
                                revision: notarium_core::ids::RevisionId::from_bytes([214; 16]),
                                mutation_class: notarium_core::classes::DocClass::UserDoc,
                                is_project: false,
                                contains_project: false,
                                addressed_project: None,
                                planned_project: None,
                                space_metadata_probed: false,
                                operation: notarium_core::ports::FolderOperationPlan::Move {
                                    parent,
                                },
                                ancestor_revisions: ancestors,
                            },
                        ),
                    )
                    .unwrap(),
                    effect: "write".into(),
                    expires_at: 100,
                    state: "committed".into(),
                    owner_call: None,
                }
            },
        ),
        (
            "ViewSchema mismatched operation in mcp_dedup",
            TargetRecord::McpDedup {
                owner: owner.clone(),
                actor: owner.clone(),
                request_key: CommandKey::from_bytes([215; 16]).to_string(),
                request_hash: vec![1; 32],
                operation: "get_note".into(),
                safe_result: serde_json::to_string(
                    &notarium_core::ports::McpJournalEntry::ViewSchema(
                        notarium_core::ports::ViewSchemaPlan {
                            revision: Some(notarium_core::ids::RevisionId::from_bytes([215; 16])),
                        },
                    ),
                )
                .unwrap(),
                effect: "write".into(),
                expires_at: 100,
                state: "committed".into(),
                owner_call: None,
            },
        ),
        (
            "ControlCommands revoke-provider-attachment Personal unrelated owner",
            {
                let req_key = CommandKey::from_bytes([216; 16]).to_string();
                let req_hash = vec![1; 32];
                let ev0 = {
                    let mut h = blake3::Hasher::new();
                    h.update(b"notarium:command-revocation-event:v1:");
                    let target = "revoke-provider-attachment";
                    h.update(&(target.len() as u64).to_be_bytes());
                    h.update(target.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(req_key.len() as u64).to_be_bytes());
                    h.update(req_key.as_bytes());
                    h.update(&(req_hash.len() as u64).to_be_bytes());
                    h.update(&req_hash);
                    h.update(&0u64.to_be_bytes());
                    let mut ev = [0u8; 16];
                    ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
                    RequestId::from_bytes(ev)
                };
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: req_key,
                    request_hash: req_hash,
                    target: "revoke-provider-attachment".into(),
                    expected: 1,
                    result_revision: Some(2),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": {
                                "target": notarium_core::ports::ProviderAttachmentTarget::Personal {
                                    owner: PrincipalId::from_bytes([217; 16]),
                                    space: space.clone(),
                                },
                                "resource_owner": PrincipalId::from_bytes([218; 16]),
                            },
                            "events": [ev0],
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: 100,
                }
            },
        ),
        (
            "ControlCommands request-provider-attachment Project with 2 events",
            {
                let req_key = CommandKey::from_bytes([219; 16]).to_string();
                let req_hash = vec![1; 32];
                let make_ev = |idx: u64| {
                    let mut h = blake3::Hasher::new();
                    h.update(b"notarium:command-revocation-event:v1:");
                    let target = "request-provider-attachment";
                    h.update(&(target.len() as u64).to_be_bytes());
                    h.update(target.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(owner.len() as u64).to_be_bytes());
                    h.update(owner.as_bytes());
                    h.update(&(req_key.len() as u64).to_be_bytes());
                    h.update(req_key.as_bytes());
                    h.update(&(req_hash.len() as u64).to_be_bytes());
                    h.update(&req_hash);
                    h.update(&idx.to_be_bytes());
                    let mut ev = [0u8; 16];
                    ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
                    RequestId::from_bytes(ev)
                };
                let evs = [make_ev(0), make_ev(1)];
                TargetRecord::ControlCommands {
                    owner: owner.clone(),
                    actor: owner.clone(),
                    command_key: req_key,
                    request_hash: req_hash,
                    target: "request-provider-attachment".into(),
                    expected: 1,
                    result_revision: Some(2),
                    state: "committed".into(),
                    safe_result: Some(
                        serde_json::json!({
                            "value": notarium_core::ports::ProviderAttachmentInfo {
                                id: RequestId::from_bytes([219; 16]),
                                resource: ProviderResourceId::parse(&res_id).unwrap(),
                                target: notarium_core::ports::ProviderAttachmentTarget::Project(
                                    project.clone(),
                                ),
                                disclosure: notarium_core::ports::ProviderDisclosure {
                                    classes: std::collections::BTreeSet::from([
                                        notarium_core::classes::DocClass::UserDoc,
                                    ]),
                                },
                                state: notarium_core::ports::ProviderAttachmentState::Pending,
                                resource_consent_epoch: 1,
                                credential_consent_epoch: None,
                                expires_at_ms: None,
                                revision: notarium_core::ids::ControlRevision::ZERO,
                            },
                            "events": evs,
                        })
                        .to_string(),
                    ),
                    operation_id: None,
                    expires_at: 100,
                }
            },
        ),
        (
            "ControlCommands create-provider-credential consent_epoch 2",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([220; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "create-provider-credential".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::ProviderCredentialInfo {
                            id: CredentialId::from_bytes([220; 16]),
                            name: "Cred2".into(),
                            injection: notarium_core::ports::CredentialInjection {
                                header: "Authorization".into(),
                                prefix: "Bearer ".into(),
                            },
                            has_secret: true,
                            disabled: false,
                            limits: notarium_core::ports::ProviderLimits::default(),
                            consent_epoch: 2,
                            revision: notarium_core::ids::ControlRevision::ZERO,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands create-provider-resource consent_epoch 2",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([221; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "create-provider-resource".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::ProviderResourceInfo {
                            id: ProviderResourceId::from_bytes([221; 16]),
                            owner: PrincipalId::parse(&owner).unwrap(),
                            name: "Res2".into(),
                            wire: notarium_core::ports::ProviderWireKind::OpenaiCompatible,
                            base_url: "https://provider.example/v1".into(),
                            secret_headers: Vec::new(),
                            credential: None,
                            consent_epoch: 2,
                            default_model: None,
                            timeout_ms: 30_000,
                            limits: notarium_core::ports::ProviderLimits::default(),
                            disabled: false,
                            revision: notarium_core::ids::ControlRevision::ZERO,
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands update-provider-credential consent_epoch 0",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([222; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "update-provider-credential".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::ProviderCredentialInfo {
                            id: CredentialId::from_bytes([222; 16]),
                            name: "CredUpd".into(),
                            injection: notarium_core::ports::CredentialInjection {
                                header: "Authorization".into(),
                                prefix: "Bearer ".into(),
                            },
                            has_secret: true,
                            disabled: false,
                            limits: notarium_core::ports::ProviderLimits::default(),
                            consent_epoch: 0,
                            revision: notarium_core::ids::ControlRevision::new(1).unwrap(),
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "ControlCommands update-provider-resource consent_epoch 0",
            TargetRecord::ControlCommands {
                owner: owner.clone(),
                actor: owner.clone(),
                command_key: CommandKey::from_bytes([223; 16]).to_string(),
                request_hash: vec![1; 32],
                target: "update-provider-resource".into(),
                expected: 1,
                result_revision: Some(2),
                state: "committed".into(),
                safe_result: Some(
                    serde_json::json!({
                        "value": notarium_core::ports::ProviderResourceInfo {
                            id: ProviderResourceId::from_bytes([223; 16]),
                            owner: PrincipalId::parse(&owner).unwrap(),
                            name: "ResUpd".into(),
                            wire: notarium_core::ports::ProviderWireKind::OpenaiCompatible,
                            base_url: "https://provider.example/v1".into(),
                            secret_headers: Vec::new(),
                            credential: None,
                            consent_epoch: 0,
                            default_model: None,
                            timeout_ms: 30_000,
                            limits: notarium_core::ports::ProviderLimits::default(),
                            disabled: false,
                            revision: notarium_core::ids::ControlRevision::new(1).unwrap(),
                        },
                        "events": [],
                    })
                    .to_string(),
                ),
                operation_id: None,
                expires_at: 100,
            },
        ),
        (
            "legacy provider_preferences.model_id",
            TargetRecord::ProviderPreferences {
                owner_id: owner.clone(),
                scope_kind: "personal".into(),
                scope_id: owner.clone(),
                model_kind: "completion".into(),
                resource_id: res_id.clone(),
                model_id: "abcdefghijkl".into(),
                revision: 1,
            },
        ),
        (
            "legacy agent_schedules.schedule_id",
            TargetRecord::AgentSchedules {
                schedule_id: "abcdefghijkl".into(),
                owner_id: owner.clone(),
                space_id: space.to_string(),
                project_folder_id: None,
                title: "Valid Sched".into(),
                init_prompt: "hi".into(),
                config_revision: 1,
                cron_expr: "0 0 * * * *".into(),
                timezone: "UTC".into(),
                approved_role: valid_system_role_json,
                approved_skills: "[]".into(),
                paused_reason: None,
                write_class_mask: 1,
                budgets: valid_budgets_json,
                misfire_policy: "coalesce_latest".into(),
                next_slot_utc_ms: None,
                deleted_at: None,
                revision: 1,
                created_at: 1,
                updated_at: 1,
            },
        ),
        (
            "legacy context_sets.set_id",
            TargetRecord::ContextSets {
                set_id: "abcdefghijkl".into(),
                owner_id: owner.clone(),
                home_space: space.to_string(),
                name: "Legacy Set".into(),
                note_refs: "[]".into(),
                revision: 1,
                created_at: 1,
            },
        ),
    ] {
        let mut legacy_import = f.store.begin_target_import(restore()).await.unwrap();
        let err = legacy_import
            .append(&[bad_record])
            .await
            .expect_err(&format!("TargetImport must reject {label}"));
        if label == "legacy agent_schedules.schedule_id" {
            assert!(
                matches!(
                    err,
                    notarium_core::error::PortError::Domain(
                        notarium_core::DomainError::ValidationFailed { ref diagnostic }
                    ) if diagnostic.reason == notarium_core::error::ValidationReason::InvalidId
                ),
                "expected ValidationReason::InvalidId on {label}, got {err:?}"
            );
        } else {
            assert!(
                matches!(
                    err,
                    notarium_core::error::PortError::Domain(
                        notarium_core::DomainError::ValidationFailed { .. }
                    )
                ),
                "expected ValidationFailed on {label}, got {err:?}"
            );
        }
    }
    let mut mixed_import = f.store.begin_target_import(restore()).await.unwrap();
    mixed_import
        .append(&[
            provider_res(),
            space_att(81, "approved"),
            project_att(82, "approved"),
        ])
        .await
        .unwrap();
    let mixed_err = mixed_import.finish().await;
    assert!(
        matches!(
            mixed_err,
            Err(notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ValidationFailed { ref diagnostic }
            )) if diagnostic.reason == notarium_core::error::ValidationReason::ScopeMismatch
        ),
        "mixed non-revoked space+project attachments must fail TargetImport::finish with ScopeMismatch: {mixed_err:?}"
    );
    assert_eq!(
        f.observer
            .count("SELECT count(*) FROM provider_attachments")
            .await,
        0
    );
    let recoverable_call_1 = base_valid_call(92);
    let mut recoverable_call_2 = base_valid_call(94);
    if let TargetRecord::ProviderCallLog {
        delivery_state,
        dispatch_owner,
        created_at,
        ..
    } = &mut recoverable_call_2
    {
        *delivery_state = "intent".into();
        *dispatch_owner = None;
        *created_at = 2_000;
    }
    let make_revoke_personal = |key_byte: u8, target_owner: PrincipalId, res_owner: PrincipalId| {
        let req_key = CommandKey::from_bytes([key_byte; 16]).to_string();
        let req_hash = vec![key_byte; 32];
        let ev0 = {
            let mut h = blake3::Hasher::new();
            h.update(b"notarium:command-revocation-event:v1:");
            let target = "revoke-provider-attachment";
            h.update(&(target.len() as u64).to_be_bytes());
            h.update(target.as_bytes());
            h.update(&(owner.len() as u64).to_be_bytes());
            h.update(owner.as_bytes());
            h.update(&(owner.len() as u64).to_be_bytes());
            h.update(owner.as_bytes());
            h.update(&(req_key.len() as u64).to_be_bytes());
            h.update(req_key.as_bytes());
            h.update(&(req_hash.len() as u64).to_be_bytes());
            h.update(&req_hash);
            h.update(&0u64.to_be_bytes());
            let mut ev = [0u8; 16];
            ev.copy_from_slice(&h.finalize().as_bytes()[..16]);
            RequestId::from_bytes(ev)
        };
        TargetRecord::ControlCommands {
            owner: owner.clone(),
            actor: owner.clone(),
            command_key: req_key,
            request_hash: req_hash,
            target: "revoke-provider-attachment".into(),
            expected: 1,
            result_revision: Some(2),
            state: "committed".into(),
            safe_result: Some(
                serde_json::json!({
                    "value": {
                        "target": notarium_core::ports::ProviderAttachmentTarget::Personal {
                            owner: target_owner,
                            space: space.clone(),
                        },
                        "resource_owner": res_owner,
                    },
                    "events": [ev0],
                })
                .to_string(),
            ),
            operation_id: None,
            expires_at: 100,
        }
    };
    let owner_principal = PrincipalId::parse(&owner).unwrap();
    let other_principal = PrincipalId::from_bytes([224; 16]);
    let valid_revoke_by_resource_owner =
        make_revoke_personal(225, other_principal.clone(), owner_principal.clone());
    let valid_revoke_by_target_owner = make_revoke_personal(226, owner_principal, other_principal);
    let valid_view_schema_dedup = TargetRecord::McpDedup {
        owner: owner.clone(),
        actor: owner.clone(),
        request_key: CommandKey::from_bytes([227; 16]).to_string(),
        request_hash: vec![1; 32],
        operation: "edit_note".into(),
        safe_result: serde_json::to_string(&notarium_core::ports::McpJournalEntry::ViewSchema(
            notarium_core::ports::ViewSchemaPlan {
                revision: Some(notarium_core::ids::RevisionId::from_bytes([227; 16])),
            },
        ))
        .unwrap(),
        effect: "write".into(),
        expires_at: 100,
        state: "committed".into(),
        owner_call: None,
    };
    let valid_create_project_dedup = TargetRecord::McpDedup {
        owner: owner.clone(),
        actor: owner.clone(),
        request_key: CommandKey::from_bytes([228; 16]).to_string(),
        request_hash: vec![1; 32],
        operation: "create_note".into(),
        safe_result: serde_json::to_string(&notarium_core::ports::McpJournalEntry::CreateProject(
            notarium_core::ports::ProjectRoutePlan {
                reference: project.clone(),
                scope: notarium_core::model::HistoryScope {
                    space_id: space.clone(),
                    incarnation: notarium_core::ids::HistoryIncarnation::from_bytes([3; 16]),
                },
                project_prefix_digest: (
                    notarium_core::model::MAX_FOLDER_DEPTH as u16,
                    notarium_core::ids::ContentDigest::from_bytes([11; 32]),
                ),
                leaf_prefix_digest: notarium_core::ids::ContentDigest::from_bytes([12; 32]),
                space_metadata_probed: false,
            },
        ))
        .unwrap(),
        effect: "write".into(),
        expires_at: 100,
        state: "committed".into(),
        owner_call: None,
    };
    let mut revoked_plus_proj = f.store.begin_target_import(restore()).await.unwrap();
    revoked_plus_proj
        .append(&[
            provider_res(),
            space_att(83, "revoked"),
            project_att(84, "approved"),
            recoverable_call_1,
            recoverable_call_2,
            valid_revoke_by_resource_owner,
            valid_revoke_by_target_owner,
            valid_view_schema_dedup,
            valid_create_project_dedup,
        ])
        .await
        .unwrap();
    revoked_plus_proj.finish().await.expect(
        "revoked space + approved project attachments + valid unsettled calls must import cleanly",
    );
    assert_eq!(
        f.observer
            .count("SELECT count(*) FROM provider_attachments")
            .await,
        2
    );

    f.observer
        .execute("UPDATE v1_storage_epoch SET state='ready' WHERE singleton=1")
        .await;
    service
        .get_agent_call(ctx.clone(), RequestId::parse(&call_id_str).unwrap())
        .await
        .unwrap();
    assert_eq!(
        service
            .list_agent_calls(ctx.clone(), ControlPageRequest::new(200, None).unwrap())
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    service
        .get_episode(ctx.clone(), EpisodeId::parse(&episode_id_str).unwrap())
        .await
        .unwrap();
    let entries = service
        .list_context_entries(
            ctx.clone(),
            ContextScope::Project(project),
            ControlPageRequest::new(200, None).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(entries.items.len(), 1);
    assert!(entries.continuation.is_none());
    let keys = provider::keyring(&mut f).await;
    let provider = ProviderService::new(
        service.clone(),
        keys,
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        Arc::new(provider::NoEgress),
        ProviderConfig::default(),
    )
    .unwrap();
    let resources = provider
        .list_resources(ctx.clone(), ControlPageRequest::new(200, None).unwrap())
        .await
        .expect("restored provider resources must decode cleanly via public list_resources");
    assert_eq!(resources.items.len(), 1);
    let attachments = provider
        .list_attachments(
            ctx,
            ProviderResourceId::parse(&res_id).unwrap(),
            ControlPageRequest::new(200, None).unwrap(),
        )
        .await
        .expect("restored provider attachments must decode cleanly via public list_attachments");
    assert_eq!(attachments.items.len(), 2);
    // Positive recovery control: the imported unsettled ProviderCallLog row with
    // strict v1 IDs (`principal`, `participating_spaces`, `dispatch_owner`) must
    // settle cleanly via `recover_calls` without stalling the cursor.
    let recovered = provider
        .recover_calls(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::ProviderRecovery),
                budget: budget(),
            },
            ControlPageRequest::new(100, None).unwrap(),
        )
        .await
        .expect("recover_calls must settle valid imported unsettled provider calls cleanly");
    assert_eq!(recovered.inspected, 2);
    assert_eq!(recovered.settled, 2);
    assert!(recovered.continuation.is_none());
    drop(provider);
    drop(service);
    f.close().await;
}

#[tokio::test]
async fn sqlite_target_state_matches_runtime_contracts() {
    state_import(false).await;
}
#[tokio::test]
async fn postgres_target_state_matches_runtime_contracts() {
    state_import(true).await;
}
