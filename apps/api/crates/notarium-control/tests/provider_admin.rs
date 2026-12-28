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
    error::PortError,
    ids::*,
    ports::{control::*, *},
};
use provider::*;
use std::sync::Arc;
use support::*;

async fn administration(pg: bool) {
    let _serial = AUTH_TEST_LOCK.lock().await;
    let mut fixture = Fixture::new(pg, "provider_admin").await;
    let keys = keyring(&mut fixture).await;
    let control = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(SecretString::new("initial password".into())),
            },
        )
        .await
        .unwrap();
    let owner = bootstrap.account.id;
    let personal = bootstrap.account.personal_space.unwrap();
    let session = bootstrap.session.unwrap();
    let ctx = AccountContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await
            .unwrap(),
        budget(),
    );
    let provider = ProviderService::new(
        control.clone(),
        keys.clone(),
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        Arc::new(NoEgress),
        ProviderConfig::default(),
    )
    .unwrap();
    // Legacy 12-char and 16-hex CredentialIds must be rejected on create_credential.
    for (legacy_id, key_byte) in [("abcdefghijkl", 101u8), ("0123456789abcdef", 102u8)] {
        let mut legacy_input = credential_input("provider-secret");
        legacy_input.id = CredentialId::parse(legacy_id).unwrap();
        let err = provider
            .create_credential(
                ctx.clone(),
                AccountMutation {
                    identity: command(&owner, &owner, key_byte, bootstrap.account.revision),
                    input: legacy_input,
                },
            )
            .await
            .expect_err("legacy CredentialId must be rejected by create_credential");
        assert!(
            matches!(err, PortError::Domain(DomainError::ValidationFailed { .. })),
            "expected ValidationFailed for legacy CredentialId {legacy_id}, got {err:?}"
        );
    }
    let first = command(&owner, &owner, 1, bootstrap.account.revision);
    let created = provider
        .create_credential(
            ctx.clone(),
            AccountMutation {
                identity: first.clone(),
                input: credential_input("provider-secret"),
            },
        )
        .await
        .unwrap();
    assert!(created.value.has_secret);
    assert_eq!(created.value.injection.header, "authorization");
    let mut revision = created.revision;
    let replay = provider
        .create_credential(
            ctx.clone(),
            AccountMutation {
                identity: first.clone(),
                input: credential_input("provider-secret"),
            },
        )
        .await
        .unwrap();
    assert_eq!(replay.revision, revision);
    assert!(matches!(
        provider
            .create_credential(
                ctx.clone(),
                AccountMutation {
                    identity: first,
                    input: credential_input("different-secret")
                }
            )
            .await,
        Err(PortError::Domain(DomainError::IdempotencyKeyReused))
    ));
    let encrypted = fixture
        .observer
        .text("SELECT secret FROM credentials")
        .await;
    assert!(encrypted.starts_with("v1."));
    assert!(!encrypted.contains("provider-secret"));
    let resource = provider
        .create_resource(
            ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 2, revision),
                input: resource_input(),
            },
        )
        .await
        .unwrap();
    revision = resource.revision;
    assert_eq!(resource.value.secret_headers, ["x-tenant-key"]);
    assert!(
        !serde_json::to_string(&resource.value)
            .unwrap()
            .contains("tenant-secret")
    );
    let stored = fixture
        .observer
        .text("SELECT headers FROM provider_resources")
        .await;
    assert!(!stored.contains("tenant-secret"));
    let model = ProviderModelSpec {
        id: ModelProfileId::from_bytes([3; 16]),
        wire_name: "model-one".into(),
        kind: ProviderModelKind::Completion,
        accounting: TokenAccountingProfile::ConservativeModelCapV1,
        max_input_tokens: 8192,
        max_output_tokens: 512,
        tools: true,
    };
    let saved = provider
        .put_model(
            ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 3, revision),
                input: PutProviderModel {
                    resource: resource.value.id.clone(),
                    expected: resource.value.revision,
                    model: model.clone(),
                    default: true,
                },
            },
        )
        .await
        .unwrap();
    revision = saved.revision;
    let resource = current_resource(&provider, &ctx).await;
    assert_eq!(resource.consent_epoch, 2);
    let id = RequestId::from_bytes([4; 16]);
    let confirmation =
        |resource_consent_epoch, credential_consent_epoch| RequestProviderAttachment {
            id: id.clone(),
            expected: None,
            resource: resource.id.clone(),
            resource_consent_epoch,
            credential_consent_epoch,
            target: ProviderAttachmentTarget::Personal {
                owner: owner.clone(),
                space: personal.clone(),
            },
            consent: consent(),
            expires_at_ms: None,
        };
    let attachment_command = command(&owner, &owner, 4, revision);
    // A valid account revision must not turn a stale configuration confirmation
    // into new consent. Each version, including credential absence, is binding.
    for (resource_epoch, credential_epoch) in [(1, Some(1)), (2, None), (2, Some(2))] {
        assert!(matches!(
            provider
                .request_attachment(
                    ctx.clone(),
                    AccountMutation {
                        identity: attachment_command.clone(),
                        input: confirmation(resource_epoch, credential_epoch),
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ));
        assert_eq!(
            fixture
                .observer
                .count("SELECT count(*) FROM provider_attachments")
                .await,
            0
        );
    }
    let attached = provider
        .request_attachment(
            ctx.clone(),
            AccountMutation {
                identity: attachment_command.clone(),
                input: confirmation(resource.consent_epoch, Some(created.value.consent_epoch)),
            },
        )
        .await
        .unwrap();
    revision = attached.revision;
    assert_eq!(attached.value.state, ProviderAttachmentState::Approved);
    assert_eq!(attached.value.credential_consent_epoch, Some(1));
    for (resource_epoch, credential_epoch) in [(1, Some(1)), (2, None), (2, Some(2))] {
        assert!(matches!(
            provider
                .request_attachment(
                    ctx.clone(),
                    AccountMutation {
                        identity: attachment_command.clone(),
                        input: confirmation(resource_epoch, credential_epoch),
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::IdempotencyKeyReused))
        ));
    }
    let scope = fixture
        .catalog
        .space(budget(), personal.clone())
        .await
        .unwrap()
        .history;
    let space_ctx = SpaceContext::new(ctx.auth().clone(), scope, budget()).unwrap();
    let select = SelectProvider {
        kind: PreferenceModelKind::Completion,
        resource: Some(resource.id.clone()),
        model: Some(model.id.clone()),
        project: None,
    };
    assert_eq!(
        provider
            .select_provider(space_ctx.clone(), select.clone())
            .await
            .unwrap()
            .model,
        model.id
    );
    assert!(
        provider
            .select_provider(
                space_ctx.clone(),
                SelectProvider {
                    kind: PreferenceModelKind::Completion,
                    resource: None,
                    model: None,
                    project: None
                }
            )
            .await
            .is_err()
    );
    let pref_identity = command(&owner, &owner, 30, revision);
    let pref_input = SetProviderPreference {
        scope: ProviderPreferenceScope::Personal,
        kind: PreferenceModelKind::Completion,
        resource: resource.id.clone(),
        model: model.id.clone(),
    };
    let preferred = provider
        .set_preference(
            ctx.clone(),
            AccountMutation {
                identity: pref_identity.clone(),
                input: pref_input.clone(),
            },
        )
        .await
        .unwrap();
    revision = preferred.revision;
    // Tampering saved.value in control_commands.safe_result must fail replay
    // closed with InvalidState BEFORE returning or flushing events.
    let (select_pref_sql, restore_pref_sql_prefix) = if pg {
        (
            "SELECT safe_result FROM v1_control.control_commands WHERE target='set-provider-preference'",
            "UPDATE v1_control.control_commands SET safe_result=",
        )
    } else {
        (
            "SELECT safe_result FROM control_commands WHERE target='set-provider-preference'",
            "UPDATE control_commands SET safe_result=",
        )
    };
    let orig_pref_json = fixture.observer.text(select_pref_sql).await;
    let mut tampered_pref: serde_json::Value = serde_json::from_str(&orig_pref_json).unwrap();
    tampered_pref["value"]["model"] = serde_json::json!(ModelProfileId::from_bytes([0xee; 16]));
    let tampered_pref_sql: &'static str = Box::leak(
        format!(
            "{restore_pref_sql_prefix}'{}' WHERE target='set-provider-preference'",
            tampered_pref.to_string().replace('\'', "''")
        )
        .into_boxed_str(),
    );
    fixture.observer.execute(tampered_pref_sql).await;
    let tampered_err = provider
        .set_preference(
            ctx.clone(),
            AccountMutation {
                identity: pref_identity.clone(),
                input: pref_input.clone(),
            },
        )
        .await
        .expect_err("tampered set-provider-preference safe_result must fail replay closed");
    assert!(
        matches!(
            tampered_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidState
        ),
        "expected ValidationReason::InvalidState on tampered set-provider-preference replay, got {tampered_err:?}"
    );
    let restore_pref_sql: &'static str = Box::leak(
        format!(
            "{restore_pref_sql_prefix}'{}' WHERE target='set-provider-preference'",
            orig_pref_json.replace('\'', "''")
        )
        .into_boxed_str(),
    );
    fixture.observer.execute(restore_pref_sql).await;
    let replayed_pref = provider
        .set_preference(
            ctx.clone(),
            AccountMutation {
                identity: pref_identity,
                input: pref_input,
            },
        )
        .await
        .unwrap();
    assert!(replayed_pref.replayed);
    assert_eq!(replayed_pref.revision, revision);
    assert_eq!(
        provider
            .select_provider(
                space_ctx.clone(),
                SelectProvider {
                    kind: PreferenceModelKind::Completion,
                    resource: None,
                    model: None,
                    project: None
                }
            )
            .await
            .unwrap()
            .provider,
        resource.id
    );

    let rotated_identity = command(&owner, &owner, 5, revision);
    let rotated = provider
        .update_credential(
            ctx.clone(),
            AccountMutation {
                identity: rotated_identity.clone(),
                input: UpdateProviderCredential {
                    id: created.value.id.clone(),
                    expected: created.value.revision,
                    name: "Primary credential".into(),
                    injection: created.value.injection.clone(),
                    secret: Some(SecretString::new("rotated-secret".into())),
                    limits: created.value.limits,
                    disabled: false,
                },
            },
        )
        .await
        .unwrap();
    revision = rotated.revision;
    let review = provider
        .inspect_attachment(ctx.clone(), id.clone())
        .await
        .unwrap();
    assert_eq!(review.current_credential_consent_epoch, Some(1));
    assert_eq!(review.attachment.credential_consent_epoch, Some(1));
    let changed = provider
        .update_credential(
            ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 6, revision),
                input: UpdateProviderCredential {
                    id: created.value.id.clone(),
                    expected: rotated.value.revision,
                    name: "Primary credential".into(),
                    injection: CredentialInjection {
                        header: "x-api-key".into(),
                        prefix: String::new(),
                    },
                    secret: None,
                    limits: created.value.limits,
                    disabled: false,
                },
            },
        )
        .await
        .unwrap();
    revision = changed.revision;
    let review = provider
        .inspect_attachment(ctx.clone(), id.clone())
        .await
        .unwrap();
    assert!(
        provider
            .select_provider(space_ctx.clone(), select.clone())
            .await
            .is_err()
    );
    assert_eq!(review.current_credential_consent_epoch, Some(2));
    assert_eq!(review.attachment.credential_consent_epoch, Some(1));
    for (resource_epoch, credential_epoch) in [(1, Some(2)), (2, Some(1)), (2, None)] {
        assert!(matches!(
            provider
                .request_attachment(
                    ctx.clone(),
                    AccountMutation {
                        identity: command(&owner, &owner, 7, revision),
                        input: RequestProviderAttachment {
                            expected: Some(attached.value.revision),
                            ..confirmation(resource_epoch, credential_epoch)
                        },
                    },
                )
                .await,
            Err(PortError::Domain(DomainError::AccessDenied))
        ));
        let unchanged = provider
            .inspect_attachment(ctx.clone(), id.clone())
            .await
            .unwrap();
        assert_eq!(unchanged.attachment.revision, attached.value.revision);
        assert_eq!(unchanged.attachment.credential_consent_epoch, Some(1));
        assert_eq!(
            fixture
                .observer
                .count("SELECT count(*) FROM provider_call_log")
                .await,
            0
        );
    }
    let attached = provider
        .request_attachment(
            ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 7, revision),
                input: RequestProviderAttachment {
                    id: id.clone(),
                    expected: Some(attached.value.revision),
                    resource: resource.id.clone(),
                    resource_consent_epoch: review.resource.consent_epoch,
                    credential_consent_epoch: review.current_credential_consent_epoch,
                    target: ProviderAttachmentTarget::Personal {
                        owner: owner.clone(),
                        space: personal.clone(),
                    },
                    consent: consent(),
                    expires_at_ms: None,
                },
            },
        )
        .await
        .unwrap();
    revision = attached.revision;
    assert_eq!(attached.value.credential_consent_epoch, Some(2));
    assert!(
        provider
            .select_provider(space_ctx.clone(), select.clone())
            .await
            .is_ok()
    );
    let resource = current_resource(&provider, &ctx).await;
    let mut changed_resource = resource_input();
    changed_resource.base_url = "https://another.example/v2".into();
    let changed = provider
        .update_resource(
            ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 8, revision),
                input: UpdateProviderResource {
                    expected: resource.revision,
                    spec: changed_resource,
                    disabled: false,
                },
            },
        )
        .await
        .unwrap();
    revision = changed.revision;
    assert_eq!(changed.value.consent_epoch, 3);
    assert!(provider.select_provider(space_ctx, select).await.is_err());
    assert_eq!(
        provider
            .inspect_attachment(ctx.clone(), id.clone())
            .await
            .unwrap()
            .attachment
            .resource_consent_epoch,
        2
    );
    let mut invalid = resource_input();
    invalid.id = ProviderResourceId::from_bytes([9; 16]);
    invalid.name = "Forbidden headers".into();
    invalid.headers[0].name = "Host".into();
    assert!(
        provider
            .create_resource(
                ctx.clone(),
                AccountMutation {
                    identity: command(&owner, &owner, 9, revision),
                    input: invalid
                }
            )
            .await
            .is_err()
    );
    assert!(
        provider
            .delete_credential(
                ctx.clone(),
                AccountMutation {
                    identity: command(&owner, &owner, 10, revision),
                    input: DeleteProviderCredential {
                        credential: created.value.id.clone(),
                        expected: changed_credential_revision()
                    }
                }
            )
            .await
            .is_err()
    );
    // Resource deletion removes dependent preferences/models/consents while
    // leaving audit records independent of mutable configuration.
    let deleted = provider
        .delete_resource(
            ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 11, revision),
                input: DeleteProviderResource {
                    resource: resource.id,
                    expected: changed.value.revision,
                },
            },
        )
        .await
        .unwrap();
    revision = deleted.revision;
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM provider_models")
            .await,
        0
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM provider_attachments")
            .await,
        0
    );
    let del_cred_identity = command(&owner, &owner, 12, revision);
    let del_cred_input = DeleteProviderCredential {
        credential: created.value.id.clone(),
        expected: changed_credential_revision(),
    };
    provider
        .delete_credential(
            ctx.clone(),
            AccountMutation {
                identity: del_cred_identity.clone(),
                input: del_cred_input.clone(),
            },
        )
        .await
        .unwrap();
    // Tampering delete-provider-credential saved.events (empty, legacy ID, or mismatched v1 ID)
    // must fail replay closed with InvalidState.
    let bogus_v1_event = notarium_core::ids::RequestId::from_bytes([0xee; 16]);
    let del_sql = if pg {
        "UPDATE v1_control.control_commands SET safe_result=$1 WHERE target='delete-provider-credential'"
    } else {
        "UPDATE control_commands SET safe_result=$1 WHERE target='delete-provider-credential'"
    };
    for (case_label, safe_result_json) in [
        ("empty events", "{\"value\":null,\"events\":[]}".to_string()),
        (
            "legacy 12-char RequestId event",
            "{\"value\":null,\"events\":[\"abcdefghijkl\"]}".to_string(),
        ),
        (
            "mismatched v1 RequestId event",
            format!("{{\"value\":null,\"events\":[\"{bogus_v1_event}\"]}}"),
        ),
    ] {
        fixture
            .observer
            .execute_with_arg(del_sql, &safe_result_json)
            .await;
        let del_tampered = provider
            .delete_credential(
                ctx.clone(),
                AccountMutation {
                    identity: del_cred_identity.clone(),
                    input: del_cred_input.clone(),
                },
            )
            .await
            .expect_err(&format!(
                "delete-provider-credential replay with {case_label} must fail closed"
            ));
        assert!(
            matches!(
                del_tampered,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == notarium_core::error::ValidationReason::InvalidState
            ),
            "expected InvalidState on delete-provider-credential replay ({case_label}), got {del_tampered:?}"
        );
    }
    // Tampering a revoking sibling (`update-provider-credential`) by replacing its
    // single event ID with another valid v1 ID (preserving array length == 1) must
    // still fail closed, proving exact deterministic event-ID validation rather than
    // a mere length check.
    let upd_select = if pg {
        "SELECT safe_result FROM v1_control.control_commands WHERE target='update-provider-credential'"
    } else {
        "SELECT safe_result FROM control_commands WHERE target='update-provider-credential'"
    };
    let mut upd_json: serde_json::Value =
        serde_json::from_str(&fixture.observer.text(upd_select).await).unwrap();
    assert_eq!(
        upd_json["events"].as_array().map(Vec::len),
        Some(1),
        "update-provider-credential must store exactly one revocation event"
    );
    upd_json["events"] = serde_json::json!([bogus_v1_event.to_string()]);
    let upd_sql = if pg {
        "UPDATE v1_control.control_commands SET safe_result=$1 WHERE target='update-provider-credential'"
    } else {
        "UPDATE control_commands SET safe_result=$1 WHERE target='update-provider-credential'"
    };
    fixture
        .observer
        .execute_with_arg(upd_sql, &upd_json.to_string())
        .await;
    let upd_tampered = provider
        .update_credential(
            ctx.clone(),
            AccountMutation {
                identity: rotated_identity,
                input: UpdateProviderCredential {
                    id: created.value.id.clone(),
                    expected: created.value.revision,
                    name: "Primary credential".into(),
                    injection: created.value.injection.clone(),
                    secret: Some(SecretString::new("rotated-secret".into())),
                    limits: created.value.limits,
                    disabled: false,
                },
            },
        )
        .await
        .expect_err("update-provider-credential replay with tampered events must fail closed");
    assert!(
        matches!(
            upd_tampered,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if diagnostic.reason == notarium_core::error::ValidationReason::InvalidState
        ),
        "expected InvalidState on update-provider-credential replay with tampered events, got {upd_tampered:?}"
    );
    // Reject legacy non-v1 CredentialId on v1 provider boundaries.
    let legacy_cred = notarium_core::ids::CredentialId::parse("abcdefghijkl").unwrap();
    let legacy_err = provider
        .delete_credential(
            ctx.clone(),
            AccountMutation {
                identity: command(&owner, &owner, 19, revision),
                input: DeleteProviderCredential {
                    credential: legacy_cred,
                    expected: changed_credential_revision(),
                },
            },
        )
        .await
        .expect_err("legacy CredentialId must be rejected on delete_credential");
    assert!(
        matches!(
            legacy_err,
            PortError::Domain(DomainError::ValidationFailed { .. })
        ),
        "expected ValidationFailed for legacy CredentialId, got {legacy_err:?}"
    );
    assert!(
        provider
            .list_credentials(ctx.clone(), ControlPageRequest::new(10, None).unwrap())
            .await
            .unwrap()
            .items
            .is_empty()
    );
    // Restricted callers (tainted, ProposalRead, un-narrowed InAppProvider) must be rejected from `inspect_call`.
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
    let mut all_consented = std::collections::BTreeMap::new();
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
    let iap_ctx = AccountContext::new(
        ctx.auth()
            .for_agent_run(
                AgentRunId::from_bytes([0x65; 16]),
                personal.clone(),
                notarium_core::auth::ChatAudience::Personal,
                ctx.auth().spaces().clone(),
            )
            .unwrap()
            .for_in_app_provider(
                InAppProviderScope {
                    provider: ProviderResourceId::from_bytes([0x66; 16]),
                    model: ModelProfileId::from_bytes([0x67; 16]),
                    primary_space: personal,
                    primary_project: None,
                    primary_classes: std::collections::BTreeSet::from([
                        notarium_core::classes::DocClass::UserDoc,
                        notarium_core::classes::DocClass::Skill,
                    ]),
                },
                all_consented,
            )
            .unwrap(),
        budget(),
    );
    assert!(!iap_ctx.auth().is_space_narrowed());
    for restricted in [&tainted_ctx, &proposal_ro, &iap_ctx] {
        assert!(matches!(
            provider
                .inspect_call(restricted.clone(), RequestId::from_bytes([1; 16]))
                .await,
            Err(notarium_core::error::PortError::Domain(
                notarium_core::DomainError::AccessDenied
            ))
        ));
    }
    drop(provider);
    drop(control);
    drop(keys);
    fixture.close().await;
}
fn changed_credential_revision() -> ControlRevision {
    ControlRevision::new(2).unwrap()
}
#[tokio::test]
async fn sqlite_provider_admin_encrypts_versions_and_invalidates_consent() {
    administration(false).await;
}
#[tokio::test]
async fn postgres_provider_admin_encrypts_versions_and_invalidates_consent() {
    administration(true).await;
}
