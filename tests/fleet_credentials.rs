//! Owner-facing validation, sealing and metadata behavior for Fleet credentials.

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::seal::SecretKey;
use axle::events::EventBus;
use axle::service::fleet::FleetService;
use axle::service::fleet_credentials::FleetCredentialError;
use axle::service::tasks::TaskService;
use axle::store::Store;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-24 12:00 UTC);

fn key() -> SecretKey {
    SecretKey::from_base64(&STANDARD.encode([7u8; 32])).unwrap()
}

fn service(store: Arc<dyn Store>, with_key: bool) -> FleetService {
    let clock = Arc::new(TestClock::new(T0));
    let tasks = Arc::new(TaskService::new(
        store.clone(),
        clock.clone(),
        time::Duration::minutes(15),
        time::Duration::hours(2),
        time::Duration::seconds(90),
    ));
    FleetService::new(
        store.clone(),
        clock.clone(),
        EventBus::new(store, clock),
        tasks,
        None,
        with_key.then(key),
    )
}

#[tokio::test]
async fn api_keys_require_key_and_valid_provider_specific_shape() {
    let (store, _file) = crate::common::sqlite_store().await;
    let no_key = service(store.clone(), false);
    let err = no_key
        .put_api_key(
            None,
            "anthropic",
            json!({"api_key":"secret"}),
            json!({}),
            T0,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, FleetCredentialError::NoSecretKey));
    assert!(store.fleet_credentials().await.unwrap().is_empty());

    let svc = service(store.clone(), true);
    assert!(matches!(
        svc.put_api_key(None, "unknown", json!({"api_key":"secret"}), json!({}), T0)
            .await,
        Err(FleetCredentialError::UnsupportedBinding)
    ));
    assert!(matches!(
        svc.put_api_key(None, "anthropic", json!({"api_key":"  "}), json!({}), T0)
            .await,
        Err(FleetCredentialError::UnsupportedBinding)
    ));
    assert!(matches!(
        svc.put_api_key(
            None,
            "anthropic",
            json!({"api_key":"secret", "extra":"no"}),
            json!({}),
            T0
        )
        .await,
        Err(FleetCredentialError::UnsupportedBinding)
    ));
    assert!(matches!(
        svc.put_api_key(
            None,
            "amazon-bedrock",
            json!({"bearer_token":"token"}),
            json!({"region":"bad region"}),
            T0
        )
        .await,
        Err(FleetCredentialError::UnsupportedBinding)
    ));

    let created = svc
        .put_api_key(
            None,
            " Anthropic ",
            json!({"api_key":"anthropic-secret-value"}),
            json!({}),
            T0,
        )
        .await
        .unwrap();
    assert_eq!(created.provider, "anthropic");
    assert_eq!(created.config_version, 1);
    assert_eq!(created.created_at, T0);
    assert_eq!(created.status, "active");
    let listing = svc.credential_listing().await.unwrap();
    assert_eq!(listing.credentials, vec![created.clone()]);
    assert!(listing.bindings.is_empty());
    assert!(!format!("{listing:?}").contains("anthropic-secret-value"));

    let updated = svc
        .put_api_key(
            Some(&created.id),
            "anthropic",
            json!({"api_key":"new-secret-value"}),
            json!({}),
            T0 + time::Duration::minutes(5),
        )
        .await
        .unwrap();
    assert_eq!(updated.id, created.id);
    assert_eq!(updated.config_version, 2);
    assert_eq!(updated.created_at, created.created_at);
    assert!(!format!("{updated:?}").contains("new-secret-value"));
    assert_eq!(
        store.fleet_credentials().await.unwrap()[0].config_version,
        2
    );
}

#[tokio::test]
async fn bind_requires_active_compatible_provider_and_keeps_metadata_secret_free() {
    let (store, _file) = crate::common::sqlite_store().await;
    let svc = service(store.clone(), true);
    let info = svc
        .put_api_key(
            None,
            "openai",
            json!({"api_key":"test-openai-secret"}),
            json!({}),
            T0,
        )
        .await
        .unwrap();
    assert!(matches!(
        svc.bind_api_key(&info.id, "claude-code", None).await,
        Err(FleetCredentialError::UnsupportedBinding)
    ));
    assert!(svc.bind_api_key(&info.id, "codex", None).await.unwrap());
    let listing = svc.credential_listing().await.unwrap();
    assert_eq!(listing.bindings.len(), 1);
    assert_eq!(listing.bindings[0].credential_id, info.id);
    assert_eq!(listing.bindings[0].harness, "codex");
    assert!(!format!("{listing:?}").contains("test-openai-secret"));
    assert!(svc.unbind_api_key(&info.id, "codex", None).await.unwrap());
    assert!(!svc.unbind_api_key(&info.id, "codex", None).await.unwrap());
}
