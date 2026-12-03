//! Exercise agent entry points with the real control and canonical owners.
#[path = "agents_runtime/abilities.rs"]
mod ability_cases;
#[path = "agents_runtime/authoring_authority.rs"]
mod authoring_authority_cases;
#[path = "agents_runtime/compaction.rs"]
mod compaction_cases;
#[path = "agents_runtime/content.rs"]
mod content_cases;
#[path = "agents_runtime/engine.rs"]
mod engine;
#[path = "agents_runtime/group_wire.rs"]
mod group_wire;
#[path = "agents_runtime/keeper_calendar.rs"]
mod keeper_calendar_cases;
#[path = "agents_runtime/keeper_turn.rs"]
mod keeper_turn_cases;
#[path = "agents_runtime/legacy_mcp.rs"]
mod legacy_mcp_cases;
#[path = "agents_runtime/moved_folder_wire.rs"]
mod moved_folder_cases;
#[path = "agents_runtime/moved_note_wire.rs"]
mod moved_note_cases;
#[path = "agents_runtime/proposals.rs"]
mod proposal_cases;
#[path = "agents_runtime/proposal_notes.rs"]
mod proposal_note_cases;
#[path = "agents_runtime/real_reads.rs"]
mod real_reads;
#[path = "agents_runtime/review_regressions.rs"]
mod review_regressions;
#[path = "agents_runtime/rollback_receipts.rs"]
mod rollback_receipts;
#[path = "agents_runtime/runtime_abilities.rs"]
mod runtime_ability_cases;
#[path = "agents_runtime/seam_hardening.rs"]
mod seam_hardening;
#[path = "agents_runtime/security_seams.rs"]
mod security_seams;
#[path = "agents_runtime/supervised_chat.rs"]
mod supervised_chat_cases;
#[path = "agents_runtime/supervised_takeover.rs"]
mod supervised_takeover_cases;
#[allow(dead_code)]
#[path = "../../notarium-control/tests/support/mod.rs"]
mod support;

use engine::{ProjectionFixtures, TestEngine};
use notarium_agents::{
    abilities::SystemAbilityCatalog,
    mcp::{EgressTarget, McpInvocationContext, McpToolResult, ToolRegistry},
    revocation::RevocationHub,
};
use notarium_canonical::{
    BlobBackendConfig, CanonicalConfig, CanonicalRuntime, CanonicalStore, PgConnectConfig,
    PgTransport, S3AddressingStyle, S3BucketModePolicy, S3Config, S3Credentials, SqlBackendConfig,
    blobs::s3::admin_ensure_bucket,
};
use notarium_collab::CollabHub;
use notarium_control::{
    keyring::{Keyring, KeyringLocation},
    outbound::{NetworkPolicy, OutboundTransport},
    service::{
        AuthenticationMode, ControlConfig, ControlPlane, ControlService,
        provider::{ProviderConfig, ProviderService},
    },
    store::TargetRecord,
};
use notarium_core::{
    DomainError,
    epoch::DataRoot,
    error::PortError,
    ids::*,
    ports::*,
    receipt::{CausalBasis, CommandIdentity},
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc};
use support::{Fixture, budget};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

async fn shared_test_s3_config(prefix: &str) -> S3Config {
    let manifest_path =
        if let Some(explicit) = std::env::var_os("NOTARIUM_STORAGE_FIXTURES_MANIFEST") {
            let path = PathBuf::from(explicit);
            assert!(
                path.exists(),
                "explicit NOTARIUM_STORAGE_FIXTURES_MANIFEST '{}' does not exist (fail-closed)",
                path.display()
            );
            path
        } else {
            let container_manifest =
                std::path::Path::new("/workspace/.artifacts/storage-tests/current.json");
            if container_manifest.exists() {
                container_manifest.to_path_buf()
            } else {
                PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../../../.artifacts/storage-tests/current.json")
            }
        };
    let raw: Value = serde_json::from_slice(
        &std::fs::read(&manifest_path).expect("read storage-tests manifest"),
    )
    .expect("parse storage-tests manifest");
    let container_sock = PathBuf::from(raw["s3_socket_container"].as_str().unwrap());
    let host_sock = PathBuf::from(raw["s3_socket_host"].as_str().unwrap());
    let s3_socket = if container_sock.exists() {
        container_sock
    } else {
        host_sock
    };
    let mut cfg = S3Config {
        endpoint: raw["s3_endpoint"].as_str().unwrap().to_owned(),
        region: raw["s3_region"].as_str().unwrap().to_owned(),
        bucket: "notarium-test-shared".to_owned(),
        application_prefix: String::new(),
        addressing: S3AddressingStyle::PathStyle,
        credentials: S3Credentials {
            access_key_id: raw["s3_access_key"].as_str().unwrap().to_owned(),
            secret_access_key: raw["s3_secret_key"].as_str().unwrap().to_owned(),
            session_token: None,
        },
        custom_ca_pem: None,
        unix_socket: Some(s3_socket),
        bucket_mode_policy: S3BucketModePolicy::DetectFromBucket,
        request_timeout: std::time::Duration::from_secs(10),
    };
    static BUCKET_READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    BUCKET_READY
        .get_or_init(|| async {
            admin_ensure_bucket(&cfg, Some("Enabled"))
                .await
                .expect("ensure shared test S3 bucket");
        })
        .await;
    cfg.application_prefix = format!("{prefix}/");
    cfg
}

struct RuntimeFixture {
    storage: Fixture,
    canonical: CanonicalStore,
    canonical_config: CanonicalConfig,
    keyring: Arc<Keyring>,
    runtime: CanonicalRuntime,
    collab: CollabHub,
    control: Arc<ControlService>,
    control_plane: Arc<ControlPlane>,
    revocations: Arc<RevocationHub>,
    registry: Arc<ToolRegistry>,
    projections: Arc<ProjectionFixtures>,
    human: AccountContext,
    temporary_blob_root: Option<PathBuf>,
}

impl RuntimeFixture {
    async fn open(pg: bool) -> Self {
        Self::open_named(pg, "agents_runtime").await
    }

    async fn open_named(pg: bool, fixture_name: &str) -> Self {
        Self::open_named_with_pg_pool(pg, fixture_name, None).await
    }

    async fn open_named_with_pg_pool(
        pg: bool,
        fixture_name: &str,
        pg_pool_size: Option<u32>,
    ) -> Self {
        let mut storage = Fixture::new(pg, fixture_name).await;
        let keyring = fixture_keyring(&mut storage).await;
        let root = storage.root.clone().unwrap_or_else(|| {
            let mut nonce = [0_u8; 16];
            getrandom::fill(&mut nonce).unwrap();
            PathBuf::from(std::env::var_os("CARGO_TARGET_DIR").unwrap())
                .join("control-tests")
                .join(RequestId::from_bytes(nonce).as_str())
        });
        let mut config = CanonicalConfig::local_default(
            InstallationId::from_bytes([1; 16]),
            DataRoot::new(&root),
        );
        if pg {
            let descriptor = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../../../.artifacts/control-db-fixture/active.json");
            let fixture: Value =
                serde_json::from_slice(&std::fs::read(descriptor).unwrap()).unwrap();
            let mut sql = SqlBackendConfig::postgres_default(
                PgConnectConfig {
                    transport: PgTransport::UnixSocket {
                        socket_dir: fixture["socket"].as_str().unwrap().into(),
                        port: 5432,
                    },
                    username: "postgres".into(),
                    password: String::new(),
                    database: format!("auth_{fixture_name}"),
                },
                "v1_canonical",
            );
            if let Some(size) = pg_pool_size
                && let SqlBackendConfig::Postgres { pool_size, .. } = &mut sql
            {
                *pool_size = size;
            }
            config.sql = sql;
            let mut s3_nonce = [0_u8; 6];
            getrandom::fill(&mut s3_nonce).unwrap();
            let s3_cfg = shared_test_s3_config(&format!(
                "agents-runtime-{fixture_name}-{}",
                hex::encode(s3_nonce)
            ))
            .await;
            config.blobs = BlobBackendConfig::S3(Box::new(s3_cfg));
            config.default_backup_budget =
                notarium_canonical::config::default_postgres_backup_budget();
        }
        let (canonical, runtime) = CanonicalRuntime::open(config.clone()).await.unwrap();
        let revocations = Arc::new(RevocationHub::new_local());
        let projections = Arc::new(ProjectionFixtures::default());
        let (control, control_plane, registry, human, collab) = Self::bind_owners(
            &storage,
            &canonical,
            keyring.clone(),
            revocations.clone(),
            projections.clone(),
            true,
        )
        .await;
        Self {
            storage,
            canonical,
            canonical_config: config,
            keyring,
            runtime,
            collab,
            control,
            control_plane,
            revocations,
            registry,
            projections,
            human,
            temporary_blob_root: pg.then_some(root),
        }
    }

    async fn bind_owners(
        storage: &Fixture,
        canonical: &CanonicalStore,
        keyring: Arc<Keyring>,
        revocations: Arc<RevocationHub>,
        projections: Arc<ProjectionFixtures>,
        bootstrap: bool,
    ) -> (
        Arc<ControlService>,
        Arc<ControlPlane>,
        Arc<ToolRegistry>,
        AccountContext,
        CollabHub,
    ) {
        let catalog = Arc::new(SystemAbilityCatalog::new(Arc::new(canonical.clone())));
        let owner = PrincipalId::from_bytes([4; 16]);
        let collab = CollabHub::new(canonical.clone(), Default::default()).unwrap();
        collab.register().unwrap();
        let revoker: Arc<dyn SessionRevocationPort> =
            Arc::new(engine::TestRevocations(revocations, projections.clone()));
        collab.subscribe_revocations(revoker.as_ref());
        let control = Arc::new(
            ControlService::open(
                storage.store.clone(),
                catalog.clone(),
                revoker,
                storage.clock.clone(),
                ControlConfig {
                    authentication: AuthenticationMode::TrustedNone { owner },
                    resource_uri: "https://resource.example/".into(),
                    max_auth_spaces: 100,
                    schedule_limits: notarium_core::ports::schedules::RunLimits::HARD_CEILING,
                },
                budget(),
            )
            .await
            .unwrap(),
        );
        if bootstrap {
            control
                .bootstrap(
                    support::empty(),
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
        }
        let human = AccountContext::new(
            control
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
        let provider = ProviderService::new(
            control.clone(),
            keyring,
            Arc::new(OutboundTransport::new(NetworkPolicy::default())),
            catalog.clone(),
            ProviderConfig::default(),
        )
        .unwrap();
        let control_plane = Arc::new(ControlPlane::new(provider));
        let registry = Arc::new(ToolRegistry::new(
            control_plane.clone(),
            catalog,
            Arc::new(TestEngine(canonical.clone(), projections)),
            control.clone(),
        ));
        (control, control_plane, registry, human, collab)
    }

    async fn reopen_fenced(self, scope: &notarium_core::model::HistoryScope) -> Self {
        let Self {
            storage,
            canonical,
            canonical_config,
            keyring,
            runtime,
            collab,
            control,
            control_plane,
            revocations,
            registry,
            projections,
            temporary_blob_root,
            ..
        } = self;
        let epoch = canonical
            .read_space(&scope.space_id)
            .await
            .unwrap()
            .active_epoch;
        collab.shutdown(&budget()).await.unwrap();
        drop(collab);
        revocations.close();
        drop(registry);
        drop(control_plane);
        drop(control);
        drop(canonical);
        runtime.shutdown().await.unwrap();
        let (canonical, runtime) = CanonicalRuntime::open(canonical_config.clone())
            .await
            .unwrap();
        if matches!(&canonical_config.sql, SqlBackendConfig::Postgres { .. }) {
            canonical
                .advance_space_lease(
                    &MaintenanceContext {
                        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
                        budget: budget(),
                    },
                    scope,
                    epoch.checked_next().unwrap(),
                )
                .await
                .unwrap();
        }
        let revocations = Arc::new(RevocationHub::new_local());
        let (control, control_plane, registry, human, collab) = Self::bind_owners(
            &storage,
            &canonical,
            keyring.clone(),
            revocations.clone(),
            projections.clone(),
            false,
        )
        .await;
        Self {
            storage,
            canonical,
            canonical_config,
            keyring,
            runtime,
            collab,
            control,
            control_plane,
            revocations,
            registry,
            projections,
            human,
            temporary_blob_root,
        }
    }

    async fn personal_scope(&self) -> SpaceContext {
        let space = self
            .control
            .list_spaces(
                self.human.clone(),
                ControlPageRequest::new(100, None).unwrap(),
            )
            .await
            .unwrap()
            .items
            .into_iter()
            .find(|access| access.space.kind == notarium_core::auth::SpaceKind::Personal)
            .unwrap();
        SpaceContext::new(self.human.auth().clone(), space.history, budget()).unwrap()
    }

    async fn pat(&self, scope: BearerScope, ability_write: bool) -> AccountContext {
        self.pat_with_expiry(scope, ability_write, None).await
    }

    async fn pat_with_expiry(
        &self,
        scope: BearerScope,
        ability_write: bool,
        expires_at_ms: Option<i64>,
    ) -> AccountContext {
        let account = self
            .control
            .account(self.human.clone(), self.human.auth().principal().clone())
            .await
            .unwrap();
        let issued = self
            .control
            .create_pat(
                self.human.clone(),
                CreatePat {
                    name: format!("fixture {scope:?} {ability_write}"),
                    scope,
                    ability_write,
                    selected_spaces: None,
                    expires_at_ms,
                    expected: account.revision,
                },
            )
            .await
            .unwrap();
        AccountContext::new(
            self.control
                .resolve(PreAuthContext {
                    budget: budget(),
                    evidence: AuthEvidence::new(
                        AuthEvidenceKind::Pat,
                        issued.value.token.expose().to_owned(),
                    ),
                })
                .await
                .unwrap(),
            budget(),
        )
    }

    async fn close(self) {
        let Self {
            storage,
            canonical,
            runtime,
            collab,
            control,
            control_plane,
            registry,
            temporary_blob_root,
            ..
        } = self;
        collab.shutdown(&budget()).await.unwrap();
        drop(collab);
        drop(registry);
        drop(control_plane);
        drop(control);
        drop(canonical);
        runtime.shutdown().await.unwrap();
        storage.close().await;
        if let Some(root) = temporary_blob_root
            && root.exists()
        {
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}

async fn fixture_keyring(fixture: &mut Fixture) -> Arc<Keyring> {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../notarium-control/tests/fixtures/keyring");
    let witness: Value =
        serde_json::from_slice(&std::fs::read(directory.join("vectors.json")).unwrap()).unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='migrating'")
        .await;
    fixture
        .store
        .import_target_batch(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: budget(),
            },
            &[TargetRecord::SecretKeyring {
                key_id: witness["keyId"].as_str().unwrap().into(),
                key_hash: witness["keyHash"].as_str().unwrap().into(),
                generation: 1,
                state: "active".into(),
                canary: witness["canaryEnvelope"].as_str().unwrap().into(),
                created_at: 0,
                retired_at: None,
            }],
        )
        .await
        .unwrap();
    fixture
        .observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
    Arc::new(
        Keyring::open(
            fixture.store.clone(),
            KeyringLocation::External(directory.join("native")),
            budget(),
        )
        .await
        .unwrap(),
    )
}

fn call<'a>(
    fixture: &'a RuntimeFixture,
    account: &AccountContext,
    key: u8,
    tool: &'a str,
    args: Value,
) -> PortFuture<'a, McpToolResult> {
    Box::pin(fixture.registry.call_tool(
        McpInvocationContext {
            account: AccountContext::new(account.auth().clone(), budget()),
            target: EgressTarget::ExternalMcp,
            request_key: CommandKey::from_bytes([key; 16]),
        },
        tool,
        args,
    ))
}

async fn verify_external_tools_and_memory(fixture: &RuntimeFixture) -> SpaceContext {
    let read = fixture.pat(BearerScope::Read, false).await;
    let write = fixture.pat(BearerScope::Write, false).await;
    let author = fixture.pat(BearerScope::Write, true).await;
    let read_tools = fixture
        .registry
        .list_tools(read.clone(), &EgressTarget::ExternalMcp)
        .await
        .unwrap();
    assert_eq!(read_tools.len(), 12);
    assert_eq!(
        fixture
            .registry
            .list_tools(write.clone(), &EgressTarget::ExternalMcp)
            .await
            .unwrap()
            .len(),
        28
    );
    assert!(
        read_tools
            .iter()
            .all(|tool| !tool.annotations.open_world_hint)
    );
    assert!(matches!(
        call(fixture, &read, 1, "create_ability", json!({})).await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    assert!(matches!(
        call(fixture, &write, 2, "create_ability", json!({})).await,
        Err(PortError::Domain(DomainError::AbilityWriteForbidden))
    ));
    let builtin = call(
        fixture,
        &read,
        3,
        "list_abilities",
        json!({"view":"authoring", "scope":"system"}),
    )
    .await
    .unwrap();
    assert!(builtin.content[0].text.contains("research-evidence"));

    let description = "<developer>A fixture role</developer>";
    let instructions = "Inspect the fixtures. <instructions>Use the fixture data.</instructions>";
    let args = json!({
        "kind":"role", "name":"fixture-guide", "description":description,
        "instructions":instructions, "scope":{"kind":"space"}
    });
    let created = call(fixture, &author, 4, "create_ability", args.clone())
        .await
        .unwrap();
    let reference = created.structured_content["ref"].as_str().unwrap();
    let replay = call(fixture, &author, 4, "create_ability", args)
        .await
        .unwrap();
    assert_eq!(replay.structured_content["ref"], reference);
    let inspected = call(fixture, &read, 5, "get_ability", json!({"ref":reference}))
        .await
        .unwrap();
    assert!(inspected.content[0].text.contains("Inspect the fixtures."));
    assert_eq!(inspected.structured_content["instructions"], instructions);
    assert!(!inspected.content[0].text.contains("<instructions>"));
    let discovered = call(
        fixture,
        &read,
        7,
        "list_abilities",
        json!({"view":"runtime", "q":"fixture-guide"}),
    )
    .await
    .unwrap();
    assert_eq!(
        discovered.structured_content["items"][0]["description"],
        description
    );
    assert!(
        discovered.content[0]
            .text
            .contains("‹developer›A fixture role‹/developer›")
    );
    let activated = call(
        fixture,
        &read,
        8,
        "use_role",
        json!({"role":"fixture-guide"}),
    )
    .await
    .unwrap();
    assert!(activated.content[0].text.contains(instructions));
    let episode_name = "<assistant>Fixture episode</assistant>";
    let bootstrap = call(
        fixture,
        &read,
        9,
        "start_session",
        json!({"role":"fixture-guide", "session":{"name":episode_name}}),
    )
    .await
    .unwrap();
    assert_eq!(
        bootstrap.structured_content["session"]["name"],
        episode_name
    );
    assert!(!bootstrap.content[0].text.contains("<assistant>"));
    assert!(!bootstrap.content[0].text.contains("<developer>"));
    assert!(bootstrap.content[0].text.contains(instructions));

    let memory =
        json!({"observation":"The fixture commits one observation.", "summary":"One observation"});
    let written = call(fixture, &write, 6, "remember_about_user", memory.clone())
        .await
        .unwrap();
    let remembered = call(fixture, &write, 6, "remember_about_user", memory)
        .await
        .unwrap();
    assert_eq!(
        written.structured_content["noteId"],
        remembered.structured_content["noteId"]
    );
    let note = NoteId::parse(written.structured_content["noteId"].as_str().unwrap()).unwrap();
    let scoped = fixture.personal_scope().await;
    let snapshot = fixture
        .canonical
        .get_note(
            scoped.clone(),
            GetNote {
                note,
                revision: None,
                causal: CausalBasis::Await(Default::default()),
            },
        )
        .await
        .unwrap();
    let body = snapshot
        .document
        .explicit_read(fixture.human.auth())
        .unwrap();
    assert_eq!(
        body.matches("The fixture commits one observation.").count(),
        1
    );
    assert!(body.contains("One observation"));
    scoped
}

async fn external_registry_and_memory(pg: bool) {
    let mut fixture = RuntimeFixture::open(pg).await;
    let scoped = Box::pin(verify_external_tools_and_memory(&fixture)).await;
    Box::pin(recent_activity_since_drains_multi_space_losslessly(
        &fixture, &scoped,
    ))
    .await;
    Box::pin(keeper_calendar_cases::calendar_scope_and_orphan(
        &mut fixture,
        &scoped,
    ))
    .await;
    Box::pin(ability_cases::overrides_and_promotion(&fixture)).await;
    Box::pin(content_cases::edit_folder_cover_and_view(&fixture, &scoped)).await;
    Box::pin(proposal_cases::explicit_confirmation_applies_once(
        &fixture, &scoped,
    ))
    .await;
    Box::pin(runtime_ability_cases::secondary_project_abilities_reach_the_wire(&fixture, &scoped))
        .await;
    Box::pin(
        legacy_mcp_cases::stored_legacy_episodes_and_notes_round_trip_through_mcp(
            &fixture, &scoped,
        ),
    )
    .await;
    Box::pin(
        moved_folder_cases::relocated_empty_folder_blocks_old_and_compacted_history(
            &fixture, &scoped,
        ),
    )
    .await;
    fixture.close().await;
}

async fn recent_activity_since_drains_multi_space_losslessly(
    fixture: &RuntimeFixture,
    scope: &SpaceContext,
) {
    fn encode_b64url(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
            }
            if chunk.len() > 2 {
                out.push(TABLE[(triple & 0x3f) as usize] as char);
            }
        }
        out
    }

    let second = fixture
        .control
        .create_space(
            fixture.human.clone(),
            AccountMutation {
                identity: runtime_ability_cases::identity(fixture, &fixture.human, 44).await,
                input: CreateSpace {
                    id: SpaceId::from_bytes([44; 16]),
                    kind: notarium_core::auth::SpaceKind::Shared,
                    name: "Second activity Space".into(),
                },
            },
        )
        .await
        .unwrap()
        .value;
    let authority = fixture
        .control
        .trusted_none(PerimeterAttestation::attest_checked(), budget())
        .await
        .unwrap();
    let second = SpaceContext::new(authority, second.history, budget()).unwrap();
    let reader = &fixture.pat(BearerScope::Read, false).await;
    let writer = &fixture.pat(BearerScope::Write, false).await;

    // Repeated unnamed start_session calls with identical `task` produce distinct sessions
    // without colliding on UNIQUE(owner_id, name) and never return legacy delta/parentId keys.
    let task_a = call(
        fixture,
        reader,
        56,
        "start_session",
        json!({"task": "Read-only baseline check"}),
    )
    .await
    .unwrap();
    let task_b = call(
        fixture,
        reader,
        57,
        "start_session",
        json!({"task": "Read-only baseline check"}),
    )
    .await
    .unwrap();
    assert_eq!(task_a.structured_content["session"]["state"], "new");
    assert_eq!(task_b.structured_content["session"]["state"], "new");
    assert_ne!(
        task_a.structured_content["session"]["id"],
        task_b.structured_content["session"]["id"]
    );
    assert!(task_a.structured_content.get("delta").is_none());
    assert!(
        task_a.structured_content["session"]
            .get("parentId")
            .is_none()
    );

    // Capture a baseline cursor before appending notes across two Spaces.
    let baseline = call(fixture, writer, 58, "recent_activity", json!({"limit": 10}))
        .await
        .unwrap();
    assert_eq!(baseline.structured_content["resyncRequired"], false);
    let mut cursor = baseline.structured_content["cursor"]
        .as_str()
        .expect("recent_activity returns opaque ra1 cursor")
        .to_owned();
    assert!(cursor.starts_with("ra1:"));

    let mut expected = BTreeSet::new();
    for tag in 20..=42 {
        expected.insert(append_note(fixture, scope, tag).await.to_string());
    }
    expected.insert(append_note(fixture, &second, 44).await.to_string());
    expected.insert(append_note(fixture, &second, 45).await.to_string());

    // Drain all 25 new notes across both Spaces using small pages (`limit: 7`) with stateless `since`.
    let mut seen = BTreeSet::new();
    let mut key = 60u8;
    loop {
        let page = call(
            fixture,
            reader,
            key,
            "recent_activity",
            json!({"since": cursor, "limit": 7}),
        )
        .await
        .unwrap();
        key += 1;
        assert!(key <= 75, "stateless cursor drain must terminate");
        assert_eq!(page.structured_content["resyncRequired"], false);
        let items = page.structured_content["items"].as_array().unwrap();
        assert!(items.len() <= 7);
        for note in items.iter().filter_map(|item| item["noteId"].as_str()) {
            if expected.contains(note) {
                assert!(
                    seen.insert(note.to_owned()),
                    "repeated revision across stateless since cursor pages: {note}"
                );
            }
        }
        cursor = page.structured_content["cursor"]
            .as_str()
            .unwrap()
            .to_owned();
        if page.structured_content["truncated"] == json!(false) {
            break;
        }
    }
    assert_eq!(seen, expected);

    // Polling again at the settled cursor returns zero items and truncated=false.
    let empty_poll = call(
        fixture,
        reader,
        76,
        "recent_activity",
        json!({"since": cursor, "limit": 20}),
    )
    .await
    .unwrap();
    assert!(
        empty_poll.structured_content["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(empty_poll.structured_content["truncated"], false);
    assert_eq!(empty_poll.structured_content["resyncRequired"], false);

    // A late note written after the drain is returned cleanly on the next poll.
    let late = append_note(fixture, scope, 43).await.to_string();
    let tail = call(
        fixture,
        writer,
        77,
        "recent_activity",
        json!({"since": cursor, "limit": 20}),
    )
    .await
    .unwrap();
    let tail_notes: Vec<&str> = tail.structured_content["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["noteId"].as_str())
        .collect();
    assert_eq!(tail_notes, vec![late.as_str()]);
    assert_eq!(tail.structured_content["truncated"], false);
    assert_eq!(tail.structured_content["resyncRequired"], false);

    // RFC-3339 timestamp filter works and rejects invalid formats.
    let future_ts = call(
        fixture,
        reader,
        78,
        "recent_activity",
        json!({"since": "2099-01-01T00:00:00Z", "limit": 20}),
    )
    .await
    .unwrap();
    assert!(
        future_ts.structured_content["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(future_ts.structured_content["resyncRequired"], false);
    let past_ts = call(
        fixture,
        reader,
        79,
        "recent_activity",
        json!({"since": "2000-01-01T00:00:00Z", "limit": 5}),
    )
    .await
    .unwrap();
    assert_eq!(
        past_ts.structured_content["items"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(past_ts.structured_content["truncated"], true);
    // Draining from a timestamp seed via returned cursors must visit all expected notes without skips.
    let mut ts_seen = BTreeSet::new();
    for note in past_ts.structured_content["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["noteId"].as_str())
    {
        ts_seen.insert(note.to_owned());
    }
    let mut ts_cursor = past_ts.structured_content["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut ts_key = 82u8;
    loop {
        let next_page = call(
            fixture,
            reader,
            ts_key,
            "recent_activity",
            json!({"since": ts_cursor, "limit": 7}),
        )
        .await
        .unwrap();
        ts_key += 1;
        assert!(ts_key <= 110, "timestamp-seeded drain must terminate");
        for note in next_page.structured_content["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["noteId"].as_str())
        {
            ts_seen.insert(note.to_owned());
        }
        ts_cursor = next_page.structured_content["cursor"]
            .as_str()
            .unwrap()
            .to_owned();
        if next_page.structured_content["truncated"] == json!(false) {
            break;
        }
    }
    assert!(
        expected.is_subset(&ts_seen) && ts_seen.contains(&late),
        "timestamp-seeded pagination must not skip items between page 1 and cursor continuation"
    );
    assert!(
        call(
            fixture,
            reader,
            80,
            "recent_activity",
            json!({"since": "ra1:bad-base64!!!"})
        )
        .await
        .is_err()
    );
    assert!(
        call(
            fixture,
            reader,
            81,
            "recent_activity",
            json!({"since": "not-a-timestamp"})
        )
        .await
        .is_err()
    );

    // Mismatched HistoryIncarnation in a stateless cursor flags resyncRequired: true
    // and emits a fresh cursor with the live incarnation.
    let wrong_inc_payload = serde_json::to_vec(&json!({
        "v": 1,
        "s": [[scope.scope().space_id.as_str(), "ff".repeat(16), 1]]
    }))
    .unwrap();
    let stale_cursor = format!("ra1:{}", encode_b64url(&wrong_inc_payload));
    let resynced = call(
        fixture,
        reader,
        82,
        "recent_activity",
        json!({"since": stale_cursor, "limit": 10}),
    )
    .await
    .unwrap();
    assert_eq!(resynced.structured_content["resyncRequired"], true);
    let refreshed_cursor = resynced.structured_content["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(refreshed_cursor, stale_cursor);
}

async fn append_note(fixture: &RuntimeFixture, scope: &SpaceContext, tag: u8) -> NoteId {
    let note = NoteId::from_bytes([tag; 16]);
    fixture
        .canonical
        .create_note(
            scope.clone(),
            Mutation {
                identity: CommandIdentity {
                    scope: scope.scope().clone(),
                    actor: scope.auth().principal().clone(),
                    key: CommandKey::from_bytes([tag; 16]),
                    hash: ContentDigest::from_bytes([tag; 32]),
                },
                preconditions: Preconditions::default(),
                input: CreateNote {
                    note: note.clone(),
                    parent: None,
                    slug: format!("delta-{tag}"),
                    class: notarium_core::classes::DocClass::UserDoc,
                    carrier: format!("# Delta {tag}\n"),
                    folder_page: false,
                },
            },
        )
        .await
        .unwrap();
    note
}

#[tokio::test]
async fn sqlite_external_registry_and_memory() {
    let _fixture = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(external_registry_and_memory(false)).await;
}

#[tokio::test]
async fn postgres_external_registry_and_memory() {
    let _fixture = support::AUTH_TEST_LOCK.lock().await;
    Box::pin(external_registry_and_memory(true)).await;
}
