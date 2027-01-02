#[allow(dead_code)]
mod support;
use notarium_control::service::AuthenticationMode;
use notarium_core::{auth::SecretString, error::PortError, ports::*};
use support::*;

fn maintenance() -> MaintenanceContext {
    MaintenanceContext {
        authority: ServiceAuthority::admit(ServicePurpose::Revocation),
        budget: budget(),
    }
}

async fn logout_cancels_active_and_rejects_stale_registration(pg: bool) {
    let _kdf = KDF_TEST_SEMAPHORE.acquire().await.unwrap();
    let mut fixture = Fixture::new(pg, "provider_fence").await;
    let service = fixture.service(AuthenticationMode::Password).await.unwrap();
    let bootstrap = service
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
    let session = bootstrap.session.unwrap();
    let selector = RevocationSelector::Session(session.id.clone());
    let cancelled = Cancellation::default();
    let active = fixture
        .revoker
        .register(
            maintenance(),
            vec![VersionedSelector::terminal(selector.clone())],
            cancelled.clone(),
        )
        .await
        .unwrap();
    let other = fixture.service(AuthenticationMode::Password).await.unwrap();
    let token = session.token.expose().to_owned();
    other
        .logout(evidence(AuthEvidenceKind::Session, &token))
        .await
        .unwrap();
    assert!(cancelled.is_cancelled());
    assert!(active.check().is_err());
    assert_eq!(
        fixture
            .observer
            .count("SELECT count(*) FROM sessions WHERE revoked_at IS NOT NULL")
            .await,
        1
    );
    // A late registration with the revoked terminal session selector is rejected immediately.
    let late_cancel = Cancellation::default();
    assert!(matches!(
        fixture
            .revoker
            .register(
                maintenance(),
                vec![VersionedSelector::terminal(selector)],
                late_cancel.clone(),
            )
            .await,
        Err(PortError::Cancelled(_))
    ));
    assert!(late_cancel.is_cancelled());
    drop(active);
    assert!(matches!(
        service
            .resolve(evidence(AuthEvidenceKind::Session, session.token.expose()))
            .await,
        Err(PortError::Domain(
            notarium_core::DomainError::AuthenticationFailed
        ))
    ));
    drop(service);
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_logout_fences_provider_registration() {
    logout_cancels_active_and_rejects_stale_registration(false).await;
}
#[tokio::test]
async fn postgres_logout_fences_provider_registration() {
    logout_cancels_active_and_rejects_stale_registration(true).await;
}
