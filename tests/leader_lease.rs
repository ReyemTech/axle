//! Leadership is exposed on the metrics endpoint, including when no worker runs.

mod common;

use std::sync::Arc;

use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::{AppState, metrics_router};
use axle::store::Store;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn state(store: Arc<dyn Store>, url: &str, role: Option<&str>) -> AppState {
    let config = ServerConfig::from_lookup(|key| match key {
        "DATABASE_URL" => Some(url.into()),
        "AXL_ROLE" => role.map(str::to_owned),
        "AXL_GITHUB_TOKEN" => Some("test".into()),
        _ => None,
    })
    .unwrap();
    AppState::new(store, Arc::new(SystemClock), config)
}

async fn scrape(state: &AppState) -> String {
    let response = metrics_router(state.clone())
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(response.status().is_success());
    let body = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(body.to_vec()).unwrap()
}

fn has_sample(body: &str, name: &str) -> bool {
    body.lines().any(|line| line.starts_with(name))
}

#[tokio::test]
async fn sqlite_leads_by_default_and_api_skips_stored_state_gauges() {
    let (store, _file) = common::sqlite_store().await;
    let all = state(store.clone(), "sqlite::memory:", None);
    let api = state(store, "sqlite::memory:", Some("api"));

    let leading = scrape(&all).await;
    assert!(leading.lines().any(|line| line == "axl_leader 1"));
    assert!(has_sample(&leading, "axl_sessions_live "));
    assert!(has_sample(&leading, "axl_table_rows{"));

    let following = scrape(&api).await;
    assert!(following.lines().any(|line| line == "axl_leader 0"));
    assert!(!has_sample(&following, "axl_sessions_live "));
    assert!(!has_sample(&following, "axl_table_rows{"));
    assert!(has_sample(&following, "axl_db_pool_connections{"));
}

#[test]
fn server_roles_are_validated_and_workers_can_bind_without_ui_auth() {
    let config = |role, bind| {
        ServerConfig::from_lookup(|key| match key {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ROLE" => Some(String::from(role)),
            "AXL_BIND" => Some(String::from(bind)),
            _ => None,
        })
    };
    for role in ["api", "worker", "all"] {
        assert!(config(role, "127.0.0.1:7420").is_ok());
    }
    assert!(config("other", "127.0.0.1:7420").is_err());
    assert!(config("worker", "0.0.0.0:7420").is_ok());
}

#[tokio::test]
async fn a_worker_serves_health_and_readiness_on_the_main_listener() {
    let (store, _file) = common::sqlite_store().await;
    let worker = state(store, "sqlite::memory:", Some("worker"));
    let main = axle::http::router(worker);
    for (path, expected) in [
        ("/healthz", axum::http::StatusCode::OK),
        ("/readyz", axum::http::StatusCode::OK),
        ("/install.sh", axum::http::StatusCode::NOT_FOUND),
        ("/mcp", axum::http::StatusCode::NOT_FOUND),
        ("/ui", axum::http::StatusCode::NOT_FOUND),
    ] {
        let response = main
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{path}");
    }
}

#[cfg(feature = "pg-tests")]
mod postgres {
    use super::*;

    use std::future::Future;
    use std::time::Duration;

    use axle::config::Backend;
    use axle::metrics::TickLoop;

    async fn wait_until(ready: impl Fn() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("leadership or initial background work took too long");
    }

    async fn wait_for_background_work(replica: &AppState) {
        wait_until(|| {
            let samples = replica.metrics.encode();
            TickLoop::ALL.into_iter().all(|kind| {
                has_sample(
                    &samples,
                    &format!("axl_tick_seconds_count{{loop=\"{}\"}} ", kind.as_str()),
                )
            }) && ["prune_wake_attempts", "prune_outbox"]
                .into_iter()
                .all(|name| {
                    has_sample(
                        &samples,
                        &format!("axl_store_query_seconds_count{{method=\"{name}\"}} "),
                    )
                })
        })
        .await;
    }

    fn assert_follower(body: &str) {
        assert!(body.lines().any(|line| line == "axl_leader 0"));
        assert!(!has_sample(body, "axl_sessions_live "));
        assert!(!has_sample(body, "axl_table_rows{"));
    }

    async fn stop(
        replica: &AppState,
        task: impl Future<Output = Result<(), tokio::task::JoinError>>,
    ) {
        replica.shutdown.trigger();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("background work did not stop")
            .unwrap();
    }

    #[tokio::test]
    async fn two_replicas_elect_one_leader_and_take_over_after_it_drops() {
        let (store, schema) = common::pg_store().await;
        let admin = schema.admin_pool().await;
        let backend = schema.backend_as(common::APP_ROLE);
        let outcome = common::catch_body(async move {
            let Backend::Postgres(urls) = &backend else {
                unreachable!();
            };
            let url = urls.url.clone();
            let other_store = axle::store::open_store(&backend).await.unwrap();
            let replicas = [
                state(store, &url, None),
                state(other_store, &url, Some("worker")),
            ];
            let mut tasks = replicas
                .each_ref()
                .map(|replica| Some(replica.spawn_leader_tasks()));

            wait_until(|| replicas.iter().any(|replica| replica.leader.is_leader())).await;
            let leaders = replicas
                .each_ref()
                .map(|replica| replica.leader.is_leader());
            assert_ne!(leaders[0], leaders[1]);
            let leader = usize::from(leaders[1]);
            let follower = 1 - leader;

            wait_for_background_work(&replicas[leader]).await;
            let samples = scrape(&replicas[leader]).await;
            assert!(samples.lines().any(|line| line == "axl_leader 1"));
            assert!(has_sample(&samples, "axl_sessions_live "));
            assert!(has_sample(&samples, "axl_table_rows{"));
            let samples = scrape(&replicas[follower]).await;
            assert_follower(&samples);
            assert!(!has_sample(&samples, "axl_tick_seconds_count{"));
            assert!(!has_sample(
                &samples,
                "axl_store_query_seconds_count{method=\"metrics_counts\"}"
            ));
            assert!(!has_sample(
                &samples,
                "axl_store_query_seconds_count{method=\"prune_"
            ));

            stop(&replicas[leader], tasks[leader].take().unwrap()).await;
            assert_follower(&scrape(&replicas[leader]).await);
            wait_until(|| replicas[follower].leader.is_leader()).await;
            wait_for_background_work(&replicas[follower]).await;
            assert!(
                scrape(&replicas[follower])
                    .await
                    .lines()
                    .any(|line| line == "axl_leader 1")
            );

            // Close the new leader's dedicated session without shutting down its app.
            let terminated: bool = sqlx::query_scalar(
                "SELECT pg_terminate_backend(pid)
                   FROM pg_locks
                  WHERE locktype = 'advisory'
                    AND objsubid = 1
                    AND classid::bigint = $1
                    AND objid = (SELECT oid FROM pg_namespace WHERE nspname = current_schema())",
            )
            .bind(0x4158_4c4c_i64)
            .fetch_one(&admin)
            .await
            .unwrap();
            assert!(terminated);
            wait_until(|| !replicas[follower].leader.is_leader()).await;
            assert_follower(&scrape(&replicas[follower]).await);
            wait_until(|| replicas[follower].leader.is_leader()).await;

            stop(&replicas[follower], tasks[follower].take().unwrap()).await;
            admin.close().await;
        })
        .await;
        schema.drop().await;
        common::resume(outcome);
    }
}
