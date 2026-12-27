//! Owner-facing validation, sealing and metadata behavior for Fleet credentials.

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::seal::SecretKey;
use axle::domain::{FleetNodeId, FleetRunId, ProjectId, TaskId};
use axle::events::EventBus;
use axle::service::fleet::FleetService;
use axle::service::fleet_credentials::FleetCredentialError;
use axle::service::tasks::TaskService;
use axle::store::{
    FleetCredentialBinding, FleetCredentialWrite, FleetRun, RunPurpose, RunStatus, Store,
};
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

fn run(node: FleetNodeId) -> FleetRun {
    FleetRun {
        id: FleetRunId::new(),
        task_id: TaskId::new(),
        project_id: ProjectId::new(),
        node_id: Some(node),
        node_name: Some("node-one".into()),
        slot: Some(1),
        session_id: None,
        harness: "claude-code".into(),
        purpose: RunPurpose::Work,
        status: RunStatus::Running,
        outcome: None,
        attempt: 1,
        retry_of: None,
        requested_by: "test".into(),
        reason: "test".into(),
        max_runtime_minutes: 10,
        max_retries: 0,
        lease_expires_at: Some(T0 + time::Duration::minutes(1)),
        lease_epoch: 1,
        deadline_at: Some(T0 + time::Duration::minutes(10)),
        queued_at: T0,
        claimed_at: Some(T0),
        started_at: Some(T0),
        ended_at: None,
        exit_code: None,
        branch: None,
        head_sha: None,
        summary: None,
        error: None,
        log_tail: None,
        run_token_id: None,
        log_bytes: 0,
        require_node: None,
        require_labels: Vec::new(),
    }
}

#[tokio::test]
async fn no_vault_key_is_ok_for_run_without_credential_binding() {
    let (store, _file) = crate::common::sqlite_store().await;
    let svc = service(store, false);
    let node = FleetNodeId::new();
    assert!(
        svc.fetch_run_api_key(&run(node), node, 1)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn expired_credential_binding_is_unavailable_for_run_preflight() {
    let (store, _file) = crate::common::sqlite_store().await;
    let svc = service(store.clone(), true);
    let node = FleetNodeId::new();
    assert!(
        store
            .fleet_put_credential(
                &FleetCredentialWrite {
                    id: "expired-anthropic".into(),
                    provider: "anthropic".into(),
                    config_version: 1,
                    status: "active".into(),
                    config: json!({}),
                    sealed: b"sealed-test-value".to_vec(),
                    key_id: "test-key".into(),
                    created_at: T0 - time::Duration::minutes(2),
                    expires_at: Some(T0 - time::Duration::minutes(1)),
                },
                "owner",
                T0,
            )
            .await
            .unwrap()
    );
    assert!(
        store
            .fleet_bind_credential(
                &FleetCredentialBinding {
                    credential_id: "expired-anthropic".into(),
                    harness: "claude-code".into(),
                    node_id: None,
                },
                "owner",
                T0,
            )
            .await
            .unwrap()
    );

    assert!(!svc.run_api_key_available(&run(node), node).await.unwrap());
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

#[tokio::test]
async fn without_a_secret_key_a_bound_key_is_not_available_to_a_run() {
    let (store, _file) = crate::common::sqlite_store().await;
    let node = FleetNodeId::new();
    crate::common::bind_vault_key(&*store, None, T0).await;
    // The server could not open it, so the node runs on its own sign-in instead.
    let keyless = service(store.clone(), false);
    assert!(
        !keyless
            .run_api_key_available(&run(node), node)
            .await
            .unwrap()
    );
    assert!(
        keyless
            .fetch_run_api_key(&run(node), node, 1)
            .await
            .unwrap()
            .is_none()
    );
    let svc = service(store, true);
    assert!(svc.run_api_key_available(&run(node), node).await.unwrap());
}
