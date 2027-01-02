#[allow(dead_code)]
#[path = "support/provider.rs"]
mod provider;
#[allow(dead_code)]
mod support;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use notarium_control::{
    auth::token,
    keyring::{Keyring, KeyringLocation},
    outbound::{NetworkPolicy, OutboundTransport},
    service::{
        AuthenticationMode, ControlService,
        oauth::{OAuthConfig, OAuthService},
        oidc::{OidcClientAuthentication, OidcProviderConfig, OidcService},
    },
    store::TargetRecord,
};
use notarium_core::{
    DomainError,
    auth::{Cap, ResourceFacts, SecretString, Space},
    classes::{AbilityKind, DocClass},
    error::{CommitEffect, PortError},
    ids::*,
    model::{Lifecycle, NoteRef},
    ports::{control::*, *},
};
use provider::keyring;
use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
};
use support::*;

const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const BROWSER: &str = "a-random-browser-binding-with-at-least-32-bytes";
fn secret(v: &str) -> SecretString {
    SecretString::new(v.into())
}
fn oauth_error<T: std::fmt::Debug>(result: Result<T, PortError>, code: OAuthErrorCode) {
    assert!(
        matches!(result,Err(PortError::Domain(DomainError::OAuth {error})) if error==code),
        "{result:?}"
    );
}
async fn context(control: &ControlService, session: &str) -> AccountContext {
    AccountContext::new(
        control
            .resolve(evidence(AuthEvidenceKind::Session, session))
            .await
            .unwrap(),
        budget(),
    )
}
async fn authoring_context(control: &ControlService, session: &str) -> AccountContext {
    let mut ev = evidence(AuthEvidenceKind::Session, session);
    ev.evidence = ev.evidence.with_ability_write();
    AccountContext::new(control.resolve(ev).await.unwrap(), budget())
}
async fn service(f: &mut Fixture) -> (Arc<ControlService>, Arc<OAuthService>, IssuedSession) {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/keyring/vectors.json")).unwrap();
    f.observer.execute("DELETE FROM v1_storage_epoch").await;
    f.store
        .import_target_batch(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Restore),
                budget: budget(),
            },
            &[
                TargetRecord::V1StorageEpoch {
                    singleton: 1,
                    epoch_version: 1,
                    state: "migrating".into(),
                    installation_id: InstallationId::from_bytes([1; 16]).to_string(),
                    receipt_sha256: None,
                    receipt_json: None,
                },
                TargetRecord::SecretKeyring {
                    key_id: v["keyId"].as_str().unwrap().into(),
                    key_hash: v["keyHash"].as_str().unwrap().into(),
                    generation: 1,
                    state: "active".into(),
                    canary: v["canaryEnvelope"].as_str().unwrap().into(),
                    created_at: 0,
                    retired_at: None,
                },
            ],
        )
        .await
        .unwrap();
    f.observer
        .execute("UPDATE v1_storage_epoch SET state='ready'")
        .await;
    let control = f.service(AuthenticationMode::Password).await.unwrap();
    let session = control
        .bootstrap(
            empty(),
            budget(),
            BootstrapAccount {
                username: "owner".into(),
                email: None,
                display_name: "Owner".into(),
                password: Some(secret("a test password")),
            },
        )
        .await
        .unwrap()
        .session
        .unwrap();
    let keys = Keyring::open(
        f.store.clone(),
        KeyringLocation::External(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/keyring/native"),
        ),
        budget(),
    )
    .await
    .unwrap();
    let oauth = OAuthService::new(
        control.clone(),
        Arc::new(keys),
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        OAuthConfig {
            issuer: "https://auth.example/".into(),
            authorization_endpoint: "https://auth.example/authorize".into(),
            token_endpoint: "https://auth.example/token".into(),
            registration_endpoint: "https://auth.example/register".into(),
            revocation_endpoint: "https://auth.example/revoke".into(),
        },
    )
    .unwrap();
    (control, Arc::new(oauth), session)
}
fn authorization(client: &str, offline: bool) -> PrepareOAuthAuthorization {
    PrepareOAuthAuthorization {
        client_id: client.into(),
        redirect_uri: "http://127.0.0.1:54321/callback".into(),
        resource: "https://resource.example/".into(),
        scope: if offline {
            "read offline_access"
        } else {
            "read"
        }
        .into(),
        selected_spaces: Some(vec![]),
        code_challenge: URL_SAFE_NO_PAD.encode(token::digest(VERIFIER.as_bytes())),
        code_challenge_method: "S256".into(),
        browser_binding: secret(BROWSER),
    }
}
fn exchange(client: &str, code: &str) -> ExchangeOAuthCode {
    ExchangeOAuthCode {
        client_id: client.into(),
        code: secret(code),
        redirect_uri: "http://127.0.0.1:54321/callback".into(),
        resource: "https://resource.example/".into(),
        code_verifier: secret(VERIFIER),
    }
}
fn refresh(client: &str, token: &str) -> RefreshOAuthToken {
    RefreshOAuthToken {
        client_id: client.into(),
        refresh_token: secret(token),
        resource: "https://resource.example/".into(),
        scope: None,
    }
}
fn copy_intent(intent: &OAuthAuthorizationIntent) -> OAuthAuthorizationIntent {
    OAuthAuthorizationIntent {
        id: intent.id.clone(),
        protected: secret(intent.protected.expose()),
    }
}
async fn issue(
    oauth: &OAuthService,
    ctx: AccountContext,
    client: &str,
    offline: bool,
) -> IssuedOAuthTokens {
    let prepared = oauth
        .prepare_authorization(ctx.clone(), authorization(client, offline))
        .await
        .unwrap();
    let code = oauth
        .approve_authorization(
            ctx,
            OAuthConsent::attest_checked(prepared.intent, secret(BROWSER)),
        )
        .await
        .unwrap();
    oauth
        .exchange_code(budget(), exchange(client, code.code.expose()))
        .await
        .unwrap()
}

async fn issue_authoring(
    oauth: &OAuthService,
    actor: AccountContext,
    client: &str,
    space: SpaceId,
) -> IssuedOAuthTokens {
    let mut request = authorization(client, true);
    request.scope = "write offline_access mcp:ability-write".into();
    request.selected_spaces = Some(vec![space]);
    let prepared = oauth
        .prepare_authorization(actor.clone(), request)
        .await
        .unwrap();
    assert!(prepared.scope.ability_write);
    let code = oauth
        .approve_authorization(
            actor,
            OAuthConsent::attest_checked(prepared.intent, secret(BROWSER)),
        )
        .await
        .unwrap();
    oauth
        .exchange_code(budget(), exchange(client, code.code.expose()))
        .await
        .unwrap()
}

async fn oauth_authoring(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "oauth_authoring").await;
    let (control, oauth, session) = service(&mut fixture).await;
    let actor_no_aw = context(&control, session.token.expose()).await;
    let actor = authoring_context(&control, session.token.expose()).await;
    let client = oauth
        .register_client(
            budget(),
            RegisterOAuthClient {
                client_name: "Authoring client".into(),
                redirect_uris: vec!["http://127.0.0.1:1234/callback".into()],
            },
        )
        .await
        .unwrap();
    let id = &client.client_id;
    let personal_space = session.account.personal_space.clone().unwrap();
    // Without Cap::AbilityWrite on the authorizing context, requesting mcp:ability-write fails closed.
    let mut denied_request = authorization(id, true);
    denied_request.scope = "write offline_access mcp:ability-write".into();
    denied_request.selected_spaces = Some(vec![personal_space.clone()]);
    oauth_error(
        oauth
            .prepare_authorization(actor_no_aw, denied_request)
            .await,
        OAuthErrorCode::AccessDenied,
    );
    let tokens = issue_authoring(&oauth, actor, id, personal_space).await;
    let rotated = oauth
        .refresh(
            budget(),
            refresh(id, tokens.refresh_token.as_ref().unwrap().expose()),
        )
        .await
        .unwrap();
    for issued in [&tokens, &rotated] {
        assert!(issued.scope.ability_write);
        let auth = control
            .resolve(evidence(
                AuthEvidenceKind::OAuth,
                issued.access_token.expose(),
            ))
            .await
            .unwrap();
        assert_eq!(auth.bearer_scope(), Some(BearerScope::Write));
        assert!(auth.has_cap(Cap::AbilityWrite));
        assert!(!auth.human_management());
    }
    fixture
        .observer
        .execute("UPDATE oauth_grants SET ability_write=0")
        .await;
    let auth = control
        .resolve(evidence(
            AuthEvidenceKind::OAuth,
            rotated.access_token.expose(),
        ))
        .await
        .unwrap();
    assert_eq!(auth.bearer_scope(), Some(BearerScope::Write));
    assert!(
        !auth.has_cap(Cap::AbilityWrite),
        "access token cannot outlive consent to author"
    );
    fixture
        .observer
        .execute("UPDATE oauth_refresh_families SET revoked_at=1")
        .await;
    assert!(matches!(
        control
            .resolve(evidence(
                AuthEvidenceKind::OAuth,
                rotated.access_token.expose()
            ))
            .await,
        Err(PortError::Domain(DomainError::AuthenticationFailed))
    ));
    drop(oauth);
    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_oauth_opt_in_survives_refresh_and_respects_live_grant() {
    oauth_authoring(false).await;
}

#[tokio::test]
async fn postgres_oauth_opt_in_survives_refresh_and_respects_live_grant() {
    oauth_authoring(true).await;
}

fn personal_ability(fixture: &Fixture, space: &Space, tag: u8) -> AbilityRef {
    let note = NoteRef {
        space_id: space.id.clone(),
        note_id: NoteId::from_bytes([tag; 16]),
    };
    let reference = AbilityRef {
        identity: AbilityIdentity::Note { note: note.clone() },
        scope: AbilityScope::Space(space.id.clone()),
        revision: RevisionId::from_bytes([tag; 16]),
    };
    fixture
        .catalog
        .ability_entries
        .lock()
        .unwrap()
        .push(AbilitySummary {
            reference: reference.clone(),
            name: format!("guide-{tag}"),
            description: None,
            kind: AbilityKind::Role,
            healthy: true,
            lifecycle: Lifecycle::Active,
            skill_links: vec![],
            metadata: None,
        });
    fixture.catalog.note_entries.lock().unwrap().insert(
        (space.id.clone(), note.note_id.clone()),
        CatalogNote {
            reference: note.clone(),
            lifecycle: Lifecycle::Active,
            facts: ResourceFacts {
                space: space.clone(),
                class: DocClass::Skill,
                project: None,
                ancestor_folders: vec![],
                space_ability: false,
                folder_write_locked: false,
                note: Some(note.note_id),
            },
            fixed_memory: false,
        },
    );
    reference
}

async fn authoring_rows(observer: &mut Observer) -> [i64; 3] {
    [
        observer.count("SELECT COUNT(*) FROM ability_mutes").await,
        observer
            .count("SELECT COUNT(*) FROM control_commands")
            .await,
        observer.count("SELECT MAX(revision) FROM users").await,
    ]
}

async fn oauth_authoring_concurrent_family_revocation(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "oauth_authoring_revocation").await;
    let (control, oauth, session) = service(&mut fixture).await;
    let actor = authoring_context(&control, session.token.expose()).await;
    let owner = &session.account.id;
    let space_id = session.account.personal_space.clone().unwrap();
    let space = fixture.catalog.entries.lock().unwrap()[&space_id]
        .2
        .space
        .clone();
    let ability = personal_ability(&fixture, &space, 70);
    let client = oauth
        .register_client(
            budget(),
            RegisterOAuthClient {
                client_name: "Authoring client".into(),
                redirect_uris: vec!["http://127.0.0.1:54321/callback".into()],
            },
        )
        .await
        .unwrap();
    let id = &client.client_id;
    for (key, replay) in [(73, false), (74, true)] {
        let initial = issue_authoring(&oauth, actor.clone(), id, space_id.clone()).await;
        let rotated = oauth
            .refresh(
                budget(),
                refresh(id, initial.refresh_token.as_ref().unwrap().expose()),
            )
            .await
            .unwrap();
        assert_eq!(rotated.family, initial.family);
        let auth = control
            .resolve(evidence(
                AuthEvidenceKind::OAuth,
                rotated.access_token.expose(),
            ))
            .await
            .unwrap();
        assert!(auth.has_cap(Cap::AbilityWrite));
        let account = AccountContext::new(auth, budget());
        let revision = control
            .whoami(actor.clone())
            .await
            .unwrap()
            .account_revision;
        let request = AccountMutation {
            identity: command(owner, owner, key, revision),
            input: SetAbilityMute {
                ability: ability.identity.clone(),
                muted: true,
                expected: None,
            },
        };
        if replay {
            let saved = control
                .set_ability_mute(account.clone(), request.clone())
                .await
                .unwrap();
            assert!(saved.value.muted);
        }
        let before = authoring_rows(&mut fixture.observer).await;
        oauth
            .revoke(
                budget(),
                RevokeOAuthToken {
                    client_id: id.to_owned(),
                    token: secret(rotated.refresh_token.as_ref().unwrap().expose()),
                },
            )
            .await
            .unwrap();
        assert!(matches!(
            control.set_ability_mute(account, request).await,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ));
        assert_eq!(authoring_rows(&mut fixture.observer).await, before);
    }
    drop(oauth);
    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_revoked_oauth_family_cannot_bind_or_publish_a_trail() {
    oauth_authoring_concurrent_family_revocation(false).await;
}

#[tokio::test]
async fn postgres_revoked_oauth_family_cannot_bind_or_publish_a_trail() {
    oauth_authoring_concurrent_family_revocation(true).await;
}

async fn lifecycle(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut f = Fixture::new(pg, "oauth_lifecycle").await;
    let (control, oauth, session) = service(&mut f).await;
    let ctx = context(&control, session.token.expose()).await;
    assert_eq!(oauth.metadata().resource, "https://resource.example/");
    assert_eq!(
        oauth.metadata().token_endpoint_auth_methods_supported,
        ["none"]
    );
    let client = oauth
        .register_client(
            budget(),
            RegisterOAuthClient {
                client_name: "Native app".into(),
                redirect_uris: vec!["http://127.0.0.1:1234/callback".into()],
            },
        )
        .await
        .unwrap();
    let id = &client.client_id;
    let prepared = oauth
        .prepare_authorization(ctx.clone(), authorization(id, true))
        .await
        .unwrap();
    let replay = copy_intent(&prepared.intent);
    let bad_browser = copy_intent(&prepared.intent);
    oauth_error(
        oauth
            .approve_authorization(
                ctx.clone(),
                OAuthConsent::attest_checked(
                    bad_browser,
                    secret("a different browser binding of sufficient length"),
                ),
            )
            .await,
        OAuthErrorCode::InvalidGrant,
    );
    assert_eq!(
        f.observer.count("SELECT COUNT(*) FROM oauth_grants").await,
        0
    );
    let code = oauth
        .approve_authorization(
            ctx.clone(),
            OAuthConsent::attest_checked(prepared.intent, secret(BROWSER)),
        )
        .await
        .unwrap();
    oauth_error(
        oauth
            .approve_authorization(
                ctx.clone(),
                OAuthConsent::attest_checked(replay, secret(BROWSER)),
            )
            .await,
        OAuthErrorCode::InvalidGrant,
    );
    for field in 0..4 {
        let mut bad = exchange(id, code.code.expose());
        match field {
            0 => bad.code_verifier = secret(&"x".repeat(43)),
            1 => bad.client_id = "another-client".into(),
            2 => bad.redirect_uri = "http://127.0.0.1:1234/callback".into(),
            _ => bad.resource = "https://elsewhere.example/".into(),
        }
        oauth_error(
            oauth.exchange_code(budget(), bad).await,
            OAuthErrorCode::InvalidGrant,
        );
    }
    assert_eq!(
        f.observer
            .count("SELECT COUNT(*) FROM oauth_auth_codes WHERE used_at IS NOT NULL")
            .await,
        0
    );
    let (a, b) = tokio::join!(
        oauth.exchange_code(budget(), exchange(id, code.code.expose())),
        oauth.exchange_code(budget(), exchange(id, code.code.expose()))
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let tokens = a.or(b).unwrap();
    let resolved = control
        .resolve(evidence(
            AuthEvidenceKind::OAuth,
            tokens.access_token.expose(),
        ))
        .await
        .unwrap();
    assert!(
        resolved.spaces().is_empty(),
        "an empty selection must never become all memberships"
    );
    let raw = tokens.refresh_token.as_ref().unwrap().expose();
    let mut wrong = raw.to_string();
    wrong.pop();
    wrong.push(if raw.ends_with('0') { '1' } else { '0' });
    oauth_error(
        oauth.refresh(budget(), refresh(id, &wrong)).await,
        OAuthErrorCode::InvalidGrant,
    );
    assert_eq!(
        f.observer
            .count("SELECT COUNT(*) FROM oauth_refresh_families WHERE revoked_at IS NOT NULL")
            .await,
        0
    );
    let mut widening = refresh(id, raw);
    widening.scope = Some("write offline_access".into());
    oauth_error(
        oauth.refresh(budget(), widening).await,
        OAuthErrorCode::InvalidScope,
    );
    let rotated = oauth.refresh(budget(), refresh(id, raw)).await.unwrap();
    assert_ne!(rotated.refresh_token.as_ref().unwrap().expose(), raw);
    assert_eq!(f.observer.count("SELECT COUNT(*) FROM oauth_refresh_tokens WHERE used_at IS NOT NULL AND rotated_to IS NOT NULL").await,1);
    control
        .resolve(evidence(
            AuthEvidenceKind::OAuth,
            rotated.access_token.expose(),
        ))
        .await
        .unwrap();
    f.revoker.fail.store(true, Ordering::SeqCst);
    let failed = oauth.refresh(budget(), refresh(id, raw)).await.unwrap_err();
    assert!(matches!(failed,PortError::Unavailable(f) if f.effect()==CommitEffect::Unknown));
    assert!(
        control
            .resolve(evidence(
                AuthEvidenceKind::OAuth,
                rotated.access_token.expose()
            ))
            .await
            .is_err()
    );
    assert!(
        control
            .resolve(evidence(
                AuthEvidenceKind::OAuth,
                tokens.access_token.expose()
            ))
            .await
            .is_err()
    );
    assert_eq!(
        f.observer
            .count("SELECT COUNT(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        1
    );
    let delivered_id = f.revoker.calls.lock().unwrap().last().unwrap().clone();
    f.revoker.fail.store(false, Ordering::SeqCst);
    oauth_error(
        oauth.refresh(budget(), refresh(id, raw)).await,
        OAuthErrorCode::InvalidGrant,
    );
    assert_eq!(f.revoker.calls.lock().unwrap().last(), Some(&delivered_id));
    assert_eq!(
        f.observer
            .count("SELECT COUNT(*) FROM revocation_events WHERE delivered_at IS NULL")
            .await,
        0
    );

    let racing = issue(&oauth, ctx.clone(), id, true).await;
    let raw = racing.refresh_token.as_ref().unwrap().expose();
    let (a, b) = tokio::join!(
        oauth.refresh(budget(), refresh(id, raw)),
        oauth.refresh(budget(), refresh(id, raw))
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let winner = a.or(b).unwrap();
    assert!(
        control
            .resolve(evidence(
                AuthEvidenceKind::OAuth,
                winner.access_token.expose()
            ))
            .await
            .is_err()
    );

    let standalone = issue(&oauth, ctx.clone(), id, false).await;
    assert!(standalone.refresh_token.is_none() && standalone.family.is_none());
    oauth
        .revoke(
            budget(),
            RevokeOAuthToken {
                client_id: "wrong-client".into(),
                token: secret(standalone.access_token.expose()),
            },
        )
        .await
        .unwrap();
    control
        .resolve(evidence(
            AuthEvidenceKind::OAuth,
            standalone.access_token.expose(),
        ))
        .await
        .unwrap();
    oauth
        .revoke(
            budget(),
            RevokeOAuthToken {
                client_id: id.clone(),
                token: secret(standalone.access_token.expose()),
            },
        )
        .await
        .unwrap();
    assert!(
        control
            .resolve(evidence(
                AuthEvidenceKind::OAuth,
                standalone.access_token.expose()
            ))
            .await
            .is_err()
    );

    let grant = issue(&oauth, ctx.clone(), id, true).await;
    let account = control
        .account(ctx.clone(), ctx.auth().principal().clone())
        .await
        .unwrap();
    let identity = command(
        ctx.auth().principal(),
        ctx.auth().principal(),
        30,
        account.revision,
    );
    oauth
        .revoke_grant(
            ctx.clone(),
            AccountMutation {
                identity: identity.clone(),
                input: grant.grant.clone(),
            },
        )
        .await
        .unwrap();
    oauth
        .revoke_grant(
            ctx.clone(),
            AccountMutation {
                identity,
                input: grant.grant.clone(),
            },
        )
        .await
        .unwrap();
    assert!(
        control
            .resolve(evidence(
                AuthEvidenceKind::OAuth,
                grant.access_token.expose()
            ))
            .await
            .is_err()
    );
    oauth_error(
        oauth
            .refresh(
                budget(),
                refresh(id, grant.refresh_token.as_ref().unwrap().expose()),
            )
            .await,
        OAuthErrorCode::InvalidGrant,
    );
    let list = oauth
        .list_grants(ctx.clone(), ControlPageRequest::new(2, None).unwrap())
        .await
        .unwrap();
    assert_eq!(list.items.len(), 2);
    assert!(list.continuation.is_some());
    let next = oauth
        .list_grants(
            ctx.clone(),
            ControlPageRequest::new(2, list.continuation).unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(next.items.len(), 2);

    let prepared = oauth
        .prepare_authorization(ctx.clone(), authorization(id, true))
        .await
        .unwrap();
    let competing = copy_intent(&prepared.intent);
    let (a, b) = tokio::join!(
        oauth.approve_authorization(
            ctx.clone(),
            OAuthConsent::attest_checked(prepared.intent, secret(BROWSER))
        ),
        oauth.approve_authorization(
            ctx.clone(),
            OAuthConsent::attest_checked(competing, secret(BROWSER))
        )
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let expires = a.or(b).unwrap();
    f.clock.0.fetch_add(60_001, Ordering::SeqCst);
    let issued = f
        .observer
        .count("SELECT COUNT(*) FROM oauth_access_tokens")
        .await;
    oauth_error(
        oauth
            .exchange_code(budget(), exchange(id, expires.code.expose()))
            .await,
        OAuthErrorCode::InvalidGrant,
    );
    assert_eq!(
        f.observer
            .count("SELECT COUNT(*) FROM oauth_access_tokens")
            .await,
        issued
    );

    let stale = oauth
        .prepare_authorization(ctx.clone(), authorization(id, true))
        .await
        .unwrap();
    control
        .logout(evidence(AuthEvidenceKind::Session, session.token.expose()))
        .await
        .unwrap();
    assert!(
        oauth
            .approve_authorization(
                ctx,
                OAuthConsent::attest_checked(stale.intent, secret(BROWSER))
            )
            .await
            .is_err()
    );
    drop(oauth);
    drop(control);
    f.close().await;
}
#[tokio::test]
async fn sqlite_codes_rotation_reuse_revocation_and_consent() {
    lifecycle(false).await;
}
#[tokio::test]
async fn postgres_codes_rotation_reuse_revocation_and_consent() {
    lifecycle(true).await;
}

#[tokio::test]
async fn both_databases_bound_registration_and_expire_unactivated_clients() {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    for pg in [false, true] {
        let mut f = Fixture::new(pg, "oauth_registration").await;
        let (control, oauth, _session) = service(&mut f).await;
        f.observer.execute("WITH RECURSIVE entries(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM entries WHERE n<1000) INSERT INTO oauth_clients(client_id,kind,redirect_uris,client_name,created_at) SELECT 'pending_' || n,'dcr','[\"https://client.example/cb\"]','Pending',1700000000000 FROM entries").await;
        let request = || RegisterOAuthClient {
            client_name: "New app".into(),
            redirect_uris: vec!["https://client.example/cb".into()],
        };
        assert!(matches!(
            oauth.register_client(budget(), request()).await,
            Err(PortError::Domain(DomainError::RateLimited { .. }))
        ));
        assert_eq!(
            f.observer.count("SELECT COUNT(*) FROM oauth_clients").await,
            1000
        );
        f.clock
            .0
            .fetch_add(24 * 60 * 60 * 1000 + 1, Ordering::SeqCst);
        oauth_error(
            oauth.resolve_client(budget(), "pending_1".into()).await,
            OAuthErrorCode::InvalidClient,
        );
        let client = oauth.register_client(budget(), request()).await.unwrap();
        assert_eq!(
            f.observer.count("SELECT COUNT(*) FROM oauth_clients").await,
            1
        );
        oauth
            .resolve_client(budget(), client.client_id.clone())
            .await
            .unwrap();
        f.clock.0.fetch_add(24 * 60 * 60 * 1000, Ordering::SeqCst);
        oauth_error(
            oauth.resolve_client(budget(), client.client_id).await,
            OAuthErrorCode::InvalidClient,
        );
        drop(oauth);
        drop(control);
        f.close().await;
    }
}

#[tokio::test]
async fn both_databases_imported_native_tokens_keep_their_verifiers_and_expiry() {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/identity/native-token-vectors.json")).unwrap();
    let digest =
        |kind: &str| serde_json::from_value::<Vec<u8>>(vectors[kind]["digest"].clone()).unwrap();
    let raw = |kind: &str| vectors[kind]["token"].as_str().unwrap().to_owned();
    let id = |kind: &str| vectors[kind]["id"].as_str().unwrap().to_owned();
    for pg in [false, true] {
        let mut f = Fixture::new(pg, "oauth_imported").await;
        let (control, oauth, owner) = service(&mut f).await;
        let grant = OAuthGrantId::from_bytes([81; 16]).to_string();
        let family = OAuthFamilyId::from_bytes([82; 16]).to_string();
        let now = 1_700_000_000_000;
        let expires = now + 123_456;
        let records = vec![
            TargetRecord::Sessions {
                session_id: AuthSessionId::from_bytes([83; 16]).to_string(),
                token_hash: digest("session"),
                user_id: owner.account.id.to_string(),
                created_at: now,
                expires_at: expires,
                last_used_at: now,
                revoked_at: None,
                auth_version: 0,
            },
            TargetRecord::OauthClients {
                client_id: "imported-client".into(),
                kind: "dcr".into(),
                redirect_uris: "[\"https://client.example/callback\"]".into(),
                client_name: "Imported client".into(),
                metadata_uri: None,
                metadata_digest: None,
                cache_expires_at: None,
                activated_at: Some(now),
                created_at: now,
                last_seen_at: Some(now),
            },
            TargetRecord::OauthGrants {
                ability_write: 0,
                grant_id: grant.clone(),
                user_id: owner.account.id.to_string(),
                client_id: "imported-client".into(),
                resource_uri: "https://resource.example/".into(),
                scope: "read".into(),
                selected_spaces: None,
                revoked_at: None,
                revision: 0,
                created_at: now,
            },
            TargetRecord::OauthRefreshFamilies {
                family_id: family.clone(),
                grant_id: grant.clone(),
                revoked_at: None,
                reason_code: None,
                created_at: now,
            },
            TargetRecord::OauthRefreshTokens {
                token_id: id("refresh"),
                token_hash: digest("refresh"),
                family_id: family.clone(),
                client_id: "imported-client".into(),
                issued_at: now,
                expires_at: expires,
                used_at: None,
                revoked_at: None,
                rotated_to: None,
            },
            TargetRecord::OauthAccessTokens {
                ability_write: 0,
                token_id: id("access"),
                token_hash: digest("access"),
                grant_id: grant,
                family_id: Some(family),
                refresh_id: Some(id("refresh")),
                resource_uri: "https://resource.example/".into(),
                scope: "read".into(),
                selected_spaces: None,
                issued_at: now,
                expires_at: expires,
                revoked_at: None,
                last_used_at: Some(now),
            },
        ];
        f.observer
            .execute("UPDATE v1_storage_epoch SET state='migrating'")
            .await;
        f.store
            .import_target_batch(
                MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Restore),
                    budget: budget(),
                },
                &records,
            )
            .await
            .unwrap();
        f.observer
            .execute("UPDATE v1_storage_epoch SET state='ready'")
            .await;
        for (kind, evidence_kind) in [
            ("session", AuthEvidenceKind::Session),
            ("access", AuthEvidenceKind::OAuth),
        ] {
            assert_eq!(
                control
                    .resolve(evidence(evidence_kind, &raw(kind)))
                    .await
                    .unwrap()
                    .principal(),
                &owner.account.id
            );
        }
        let successor = oauth
            .refresh(budget(), refresh("imported-client", &raw("refresh")))
            .await
            .unwrap();
        assert_ne!(
            successor.refresh_token.as_ref().unwrap().expose(),
            raw("refresh")
        );
        assert_eq!(f.observer.count("SELECT COUNT(*) FROM oauth_refresh_tokens WHERE token_id='111213141516' AND expires_at=1700000123456 AND rotated_to IS NOT NULL").await, 1);
        assert_eq!(f.observer.count("SELECT COUNT(*) FROM oauth_access_tokens WHERE token_id='010203040506' AND expires_at=1700000123456").await, 1);
        assert_eq!(
            f.observer
                .count("SELECT COUNT(*) FROM sessions WHERE expires_at=1700000123456")
                .await,
            1
        );
        oauth_error(
            oauth
                .refresh(budget(), refresh("imported-client", &raw("refresh")))
                .await,
            OAuthErrorCode::InvalidGrant,
        );
        assert!(
            control
                .resolve(evidence(
                    AuthEvidenceKind::OAuth,
                    successor.access_token.expose()
                ))
                .await
                .is_err()
        );
        assert!(
            control
                .resolve(evidence(AuthEvidenceKind::OAuth, &raw("access")))
                .await
                .is_err()
        );
        drop(oauth);
        drop(control);
        f.close().await;
    }
}

async fn refresh_tombstones_and_family_gc(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "oauth_tombstone_retention").await;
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
                password: Some(secret("oauth tombstone fixture password")),
            },
        )
        .await
        .unwrap();
    let session = boot.session.unwrap();
    let ctx = context(&control, session.token.expose()).await;
    let oauth = Arc::new(
        OAuthService::new(
            control.clone(),
            keys,
            Arc::new(OutboundTransport::new(NetworkPolicy::default())),
            OAuthConfig {
                issuer: "https://auth.example/".into(),
                authorization_endpoint: "https://auth.example/authorize".into(),
                token_endpoint: "https://auth.example/token".into(),
                registration_endpoint: "https://auth.example/register".into(),
                revocation_endpoint: "https://auth.example/revoke".into(),
            },
        )
        .unwrap(),
    );

    let client = oauth
        .register_client(
            budget(),
            RegisterOAuthClient {
                client_name: "CLI".into(),
                redirect_uris: vec!["http://127.0.0.1:54321/callback".into()],
            },
        )
        .await
        .unwrap();

    let issue_offline = |ctx: AccountContext| {
        let oauth = oauth.clone();
        let client_id = client.client_id.clone();
        async move {
            let prepared = oauth
                .prepare_authorization(
                    ctx.clone(),
                    PrepareOAuthAuthorization {
                        client_id: client_id.clone(),
                        redirect_uri: "http://127.0.0.1:54321/callback".into(),
                        resource: "https://resource.example/".into(),
                        scope: "read offline_access".into(),
                        selected_spaces: Some(vec![]),
                        code_challenge: URL_SAFE_NO_PAD.encode(token::digest(VERIFIER.as_bytes())),
                        code_challenge_method: "S256".into(),
                        browser_binding: secret(BROWSER),
                    },
                )
                .await
                .unwrap();
            let approved = oauth
                .approve_authorization(
                    ctx,
                    OAuthConsent::attest_checked(prepared.intent, secret(BROWSER)),
                )
                .await
                .unwrap();
            oauth
                .exchange_code(
                    budget(),
                    ExchangeOAuthCode {
                        client_id,
                        code: approved.code,
                        redirect_uri: "http://127.0.0.1:54321/callback".into(),
                        resource: "https://resource.example/".into(),
                        code_verifier: secret(VERIFIER),
                    },
                )
                .await
                .unwrap()
        }
    };

    // Family 1 rotates RT_1 -> RT_2; Family 2 remains unrotated (`revoked_at IS NULL`) until expiry.
    let first = issue_offline(ctx).await;
    let rt1 = first.refresh_token.unwrap().expose().to_owned();
    let rotated = oauth
        .refresh(
            budget(),
            RefreshOAuthToken {
                client_id: client.client_id.clone(),
                refresh_token: secret(&rt1),
                resource: "https://resource.example/".into(),
                scope: None,
            },
        )
        .await
        .unwrap();
    let rt2 = rotated.refresh_token.unwrap().expose().to_owned();
    let _second = issue_offline(context(&control, session.token.expose()).await).await;

    // Advance +8 days (> 7d, < 30d refresh lifetime) and run retention cleanup.
    let t0 = fixture.clock.0.load(Ordering::SeqCst);
    fixture.clock.0.store(t0 + 8 * 86_400_000, Ordering::SeqCst);
    control
        .cleanup_telemetry(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                budget: budget(),
            },
            200,
        )
        .await
        .unwrap();

    // Rotated RT_1 tombstone remains intact on day 8 so replay revokes the active family.
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM oauth_refresh_tokens")
            .await,
        3,
        "rotated refresh tombstone must not be deleted before expires_at + 7d"
    );
    oauth_error(
        oauth
            .refresh(
                budget(),
                RefreshOAuthToken {
                    client_id: client.client_id.clone(),
                    refresh_token: secret(&rt1),
                    resource: "https://resource.example/".into(),
                    scope: None,
                },
            )
            .await,
        OAuthErrorCode::InvalidGrant,
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM oauth_refresh_families WHERE reason_code='refresh_reuse' AND revoked_at IS NOT NULL")
            .await,
        1,
        "replaying stolen RT_1 on day 8 must revoke the active OAuth family"
    );
    assert!(
        oauth
            .refresh(
                budget(),
                RefreshOAuthToken {
                    client_id: client.client_id.clone(),
                    refresh_token: secret(&rt2),
                    resource: "https://resource.example/".into(),
                    scope: None,
                },
            )
            .await
            .is_err(),
        "live successor RT_2 must be rejected once RT_1 reuse revokes the family"
    );

    // Advance +40 days (> 30d expiry + 7d retention) and verify both tokens and families prune.
    fixture
        .clock
        .0
        .store(t0 + 40 * 86_400_000, Ordering::SeqCst);
    control
        .cleanup_telemetry(
            MaintenanceContext {
                authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                budget: budget(),
            },
            200,
        )
        .await
        .unwrap();
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM oauth_refresh_tokens")
            .await,
        0
    );
    assert_eq!(
        fixture
            .observer
            .count("SELECT COUNT(*) FROM oauth_refresh_families")
            .await,
        0,
        "both revoked and naturally expired unrevoked families must be pruned once childless"
    );

    drop(oauth);
    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_refresh_tombstones_survive_until_expiry_and_reap_expired_families() {
    refresh_tombstones_and_family_gc(false).await;
}
#[tokio::test]
async fn postgres_refresh_tombstones_survive_until_expiry_and_reap_expired_families() {
    refresh_tombstones_and_family_gc(true).await;
}

async fn oidc_prevalidation_and_link_freshness(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "oidc_prevalidation").await;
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
                password: Some(secret("oidc prevalidation fixture password")),
            },
        )
        .await
        .unwrap();
    let token = boot.session.unwrap().token;
    let ctx = context(&control, token.expose()).await;

    let oidc = OidcService::new(
        control.clone(),
        keys,
        Arc::new(OutboundTransport::new(NetworkPolicy::default())),
        vec![OidcProviderConfig {
            issuer: "https://idp.example/".into(),
            client_id: "notarium-web".into(),
            redirect_uri: "https://app.example/callback".into(),
            authentication: OidcClientAuthentication::Public,
            trusted_additional_audiences: vec![],
        }],
    )
    .unwrap();
    for _ in 0..100 {
        assert!(matches!(
            oidc.begin_login(
                budget(),
                BeginOidcLogin {
                    issuer: "https://unknown-issuer.example/".into(),
                    browser_binding: secret(BROWSER),
                },
            )
            .await,
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ));
        oauth_error(
            oidc.begin_login(
                budget(),
                BeginOidcLogin {
                    issuer: "https://idp.example/".into(),
                    browser_binding: secret("short"),
                },
            )
            .await,
            OAuthErrorCode::InvalidRequest,
        );
    }

    // Sessions older than 5 minutes fail OIDC link initiation with AccessDenied rather than RateLimited.
    fixture.clock.0.fetch_add(6 * 60_000, Ordering::SeqCst);
    assert!(matches!(
        oidc.begin_link(
            ctx,
            BeginOidcLogin {
                issuer: "https://idp.example/".into(),
                browser_binding: secret(BROWSER),
            },
        )
        .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    drop(oidc);
    drop(control);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_oidc_prevalidation_and_link_freshness() {
    oidc_prevalidation_and_link_freshness(false).await;
}
#[tokio::test]
async fn postgres_oidc_prevalidation_and_link_freshness() {
    oidc_prevalidation_and_link_freshness(true).await;
}

async fn oauth_narrowing_guards(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut f = Fixture::new(pg, "oauth_narrowing").await;
    let (control, oauth, session) = service(&mut f).await;
    let ctx = context(&control, session.token.expose()).await;
    let personal = session.account.personal_space.clone().unwrap();
    let owner_rev = control
        .account(ctx.clone(), ctx.auth().principal().clone())
        .await
        .unwrap()
        .revision;
    let shared_id = SpaceId::from_bytes([0x64; 16]);
    control
        .create_space(
            ctx.clone(),
            AccountMutation {
                identity: command(
                    ctx.auth().principal(),
                    ctx.auth().principal(),
                    66,
                    owner_rev,
                ),
                input: CreateSpace {
                    id: shared_id.clone(),
                    name: "Narrowing Shared".into(),
                    kind: notarium_core::auth::SpaceKind::Shared,
                },
            },
        )
        .await
        .unwrap();
    let ctx = context(&control, session.token.expose()).await;
    assert!(ctx.auth().spaces().contains_key(&personal));
    assert!(ctx.auth().spaces().contains_key(&shared_id));

    let client = oauth
        .register_client(
            budget(),
            RegisterOAuthClient {
                client_name: "Narrowing client".into(),
                redirect_uris: vec!["http://127.0.0.1:54321/callback".into()],
            },
        )
        .await
        .unwrap();
    let id = client.client_id.as_str();

    // Class-narrowed DirectHuman must be denied prepare_authorization for both
    // Some([personal]) and None selected_spaces.
    let class_narrow_ctx = AccountContext::new(
        ctx.auth()
            .restrict_read_classes(
                &personal,
                &std::collections::BTreeSet::from([DocClass::UserDoc]),
            )
            .unwrap(),
        budget(),
    );
    for selected_spaces in [Some(vec![personal.clone()]), None] {
        let mut req = authorization(id, false);
        req.selected_spaces = selected_spaces;
        oauth_error(
            oauth
                .prepare_authorization(class_narrow_ctx.clone(), req)
                .await,
            OAuthErrorCode::AccessDenied,
        );
    }

    // Class-narrowed DirectHuman must also be denied approve_authorization on an
    // intent prepared with full authority (`selected_spaces: None`).
    let unrestricted = || {
        let mut req = authorization(id, false);
        req.selected_spaces = None;
        req
    };
    let full_prepared = oauth
        .prepare_authorization(ctx.clone(), unrestricted())
        .await
        .unwrap();
    oauth_error(
        oauth
            .approve_authorization(
                class_narrow_ctx,
                OAuthConsent::attest_checked(copy_intent(&full_prepared.intent), secret(BROWSER)),
            )
            .await,
        OAuthErrorCode::AccessDenied,
    );

    // Space-narrowed DirectHuman (only personal) cannot prepare/approve
    // selected_spaces: None or excluded shared_id, nor call list_grants/revoke_grant,
    // while explicit selected_spaces: Some([personal]) remains allowed.
    let space_narrow_ctx =
        AccountContext::new(ctx.auth().restrict_to_space(&personal).unwrap(), budget());
    oauth_error(
        oauth
            .prepare_authorization(space_narrow_ctx.clone(), unrestricted())
            .await,
        OAuthErrorCode::AccessDenied,
    );
    let mut excluded_req = authorization(id, false);
    excluded_req.selected_spaces = Some(vec![shared_id]);
    oauth_error(
        oauth
            .prepare_authorization(space_narrow_ctx.clone(), excluded_req)
            .await,
        OAuthErrorCode::AccessDenied,
    );
    oauth_error(
        oauth
            .approve_authorization(
                space_narrow_ctx.clone(),
                OAuthConsent::attest_checked(full_prepared.intent, secret(BROWSER)),
            )
            .await,
        OAuthErrorCode::AccessDenied,
    );
    let mut allowed_req = authorization(id, false);
    allowed_req.selected_spaces = Some(vec![personal.clone()]);
    let narrowed_prepared = oauth
        .prepare_authorization(space_narrow_ctx.clone(), allowed_req)
        .await
        .unwrap();
    let approved = oauth
        .approve_authorization(
            space_narrow_ctx.clone(),
            OAuthConsent::attest_checked(narrowed_prepared.intent, secret(BROWSER)),
        )
        .await
        .unwrap();

    assert!(matches!(
        oauth
            .list_grants(
                space_narrow_ctx.clone(),
                ControlPageRequest::new(10, None).unwrap(),
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));
    let rev = control
        .account(ctx.clone(), ctx.auth().principal().clone())
        .await
        .unwrap()
        .revision;
    assert!(matches!(
        oauth
            .revoke_grant(
                space_narrow_ctx,
                AccountMutation {
                    identity: command(ctx.auth().principal(), ctx.auth().principal(), 71, rev,),
                    input: approved.grant,
                },
            )
            .await,
        Err(PortError::Domain(DomainError::AccessDenied))
    ));

    // Caller without `Cap::AbilityWrite` cannot prepare OR approve `ability_write` OAuth grants,
    // and caller without `Instance` `Skill` read cannot launder Instance visibility via OAuth.
    let make_aw_req = || {
        let mut req = authorization(id, true);
        req.scope = "write mcp:ability-write".into();
        req.selected_spaces = Some(vec![personal.clone()]);
        req
    };
    assert!(!ctx.auth().has_cap(Cap::AbilityWrite));
    oauth_error(
        oauth
            .prepare_authorization(ctx.clone(), make_aw_req())
            .await,
        OAuthErrorCode::AccessDenied,
    );
    let mut aw_ev = evidence(AuthEvidenceKind::Session, session.token.expose());
    aw_ev.evidence = aw_ev.evidence.with_ability_write();
    let aw_ctx = AccountContext::new(control.resolve(aw_ev).await.unwrap(), budget());
    let aw_prepared = oauth
        .prepare_authorization(aw_ctx, make_aw_req())
        .await
        .unwrap();
    oauth_error(
        oauth
            .approve_authorization(
                ctx.clone(),
                OAuthConsent::attest_checked(aw_prepared.intent, secret(BROWSER)),
            )
            .await,
        OAuthErrorCode::AccessDenied,
    );
    let inst_id = ctx.auth().instance_space().expect("instance space").clone();
    let no_inst_ctx = AccountContext::new(
        ctx.auth()
            .restrict_read_classes(&inst_id, &std::collections::BTreeSet::new())
            .unwrap(),
        budget(),
    );
    for selected_spaces in [None, Some(vec![personal.clone()])] {
        let mut req = authorization(id, false);
        req.selected_spaces = selected_spaces;
        oauth_error(
            oauth.prepare_authorization(no_inst_ctx.clone(), req).await,
            OAuthErrorCode::AccessDenied,
        );
    }
    let full_for_inst = oauth
        .prepare_authorization(ctx.clone(), unrestricted())
        .await
        .unwrap();
    oauth_error(
        oauth
            .approve_authorization(
                no_inst_ctx,
                OAuthConsent::attest_checked(full_for_inst.intent, secret(BROWSER)),
            )
            .await,
        OAuthErrorCode::AccessDenied,
    );

    drop(oauth);
    drop(control);
    f.close().await;
}

#[tokio::test]
async fn sqlite_oauth_narrowing_guards() {
    oauth_narrowing_guards(false).await;
}
#[tokio::test]
async fn postgres_oauth_narrowing_guards() {
    oauth_narrowing_guards(true).await;
}
