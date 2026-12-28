//! `axl serve` on the builder starts every job, subscriber and server-owned task it started
//! by hand before (`main.rs` `serve` up to v0.2.4): the handoff and settings-cache
//! subscribers, the leader campaign (wake, handoff and autonomy ticks, the autonomy
//! snapshot publisher, the stats reconciler, the hourly credential refresh and the delivery
//! engine, all on the lease), the App settings check whenever a credential resolver exists,
//! the webhook log prune whenever webhooks can be verified, and the metrics listener; and
//! since findings embeddings, their worker job; since fleets, the fleet scheduler.

use super::*;

const SECRET_KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=";

async fn started(config: ServerConfig, metrics: bool) -> Vec<String> {
    let storage = axle::store::open_storage(&config.backend).await.unwrap();
    let mut server = ServerBuilder::for_only_scope(config, storage.as_ref())
        .await
        .unwrap()
        .build()
        .unwrap();
    if metrics {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        server = server.with_metrics_listener(listener);
    }
    let running = server.start().await.unwrap();
    let names = running.tasks().iter().map(ToString::to_string).collect();
    let report = running.shutdown().await;
    assert!(report.aborted.is_empty(), "{report:?}");
    names
}

#[tokio::test]
async fn axl_serve_starts_what_it_started_before() {
    assert_eq!(
        started(config(), false).await,
        [
            "subscriber:handoff",
            "subscriber:settings-cache",
            "job:webhook-health-flush",
            "job:webhook-deliveries",
            "job:findings-embeddings",
            "job:lifecycle-stalls",
            "job:fleet-scheduler",
            "job:task-spans-backfill",
            "job:config-sync",
            "job:event-sinks",
            "task:leader"
        ]
    );
}

#[tokio::test]
async fn with_a_secret_key_the_app_check_and_webhook_prune_run_too() {
    assert_eq!(
        started(config_with(&[("AXL_SECRET_KEY", SECRET_KEY)]), true).await,
        [
            "subscriber:handoff",
            "subscriber:settings-cache",
            "job:github-app-checks",
            "job:forge-webhook-prune",
            "job:webhook-health-flush",
            "job:webhook-deliveries",
            "job:findings-embeddings",
            "job:lifecycle-stalls",
            "job:fleet-scheduler",
            "job:task-spans-backfill",
            "job:config-sync",
            "job:event-sinks",
            "task:metrics",
            "task:leader",
        ]
    );
}

#[tokio::test]
async fn the_router_keeps_its_probes() {
    use tower::ServiceExt;
    let server = builder().await.build().unwrap();
    for path in ["/healthz", "/readyz"] {
        let res = server
            .router()
            .oneshot(
                axum::http::Request::get(path)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::OK, "{path}");
    }
}
