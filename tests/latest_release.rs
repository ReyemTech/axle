//! The latest-release check (`latest_release`) against local stubs, never the network: the
//! redirect parse, the 24 h cache (hit, miss, stale), offline fail-open, and the `client`
//! object the bridge adds to `whoami`.

use std::future::IntoFuture;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axle::latest_release::{self, Cached, cache_path, latest_at, read_cache};
use axle::version::VERSION;
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Value, json};

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-latest-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A stub of `github.com/ReyemTech/axle/releases/latest`: a 302 to `…/tag/v<tag>`,
/// counting requests. `delay` holds each answer back.
async fn stub(tag: &'static str, delay: Duration) -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let app = axum::Router::new().fallback(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            axum::response::Response::builder()
                .status(302)
                .header(
                    "location",
                    format!("https://github.com/ReyemTech/axle/releases/tag/v{tag}"),
                )
                .body(axum::body::Body::empty())
                .unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/ReyemTech/axle/releases/latest",
        listener.local_addr().unwrap()
    );
    tokio::spawn(axum::serve(listener, app).into_future());
    (url, hits)
}

fn env_with(url: String) -> impl Fn(&str) -> Option<String> + Sync {
    move |k: &str| (k == latest_release::URL_ENV).then(|| url.clone())
}

const NOW: i64 = 2_000_000_000;

#[tokio::test]
async fn miss_then_hit_then_stale() {
    let home = TempHome::new();
    let (url, hits) = stub("999.1.0", Duration::ZERO).await;
    let env = env_with(url);
    // Miss: one request, cached.
    assert_eq!(
        latest_at(home.path(), &env, NOW).await.as_deref(),
        Some("999.1.0")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let cached = read_cache(home.path()).unwrap();
    assert_eq!(
        cached,
        Cached {
            checked_at: NOW,
            latest: Some("999.1.0".into()),
            ok: true
        }
    );
    assert!(cache_path(home.path()).starts_with(home.path().join(".axl")));
    // Hit: within a day, no request.
    assert_eq!(
        latest_at(home.path(), &env, NOW + 23 * 3600)
            .await
            .as_deref(),
        Some("999.1.0")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // Stale: after a day, checked again.
    assert_eq!(
        latest_at(home.path(), &env, NOW + 25 * 3600)
            .await
            .as_deref(),
        Some("999.1.0")
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn offline_is_unknown_and_keeps_the_last_release() {
    let home = TempHome::new();
    let dead = env_with("http://127.0.0.1:9/releases/latest".into());
    assert_eq!(latest_at(home.path(), &dead, NOW).await, None);
    let c = read_cache(home.path()).unwrap();
    assert!(!c.ok);
    // A known release survives a failed check, which is retried after an hour.
    std::fs::write(
        cache_path(home.path()),
        json!({"checked_at": NOW - 2 * 86_400, "latest": "0.9.0", "ok": true}).to_string(),
    )
    .unwrap();
    assert_eq!(
        latest_at(home.path(), &dead, NOW).await.as_deref(),
        Some("0.9.0")
    );
    let (url, hits) = stub("1.0.0", Duration::ZERO).await;
    let live = env_with(url);
    assert_eq!(
        latest_at(home.path(), &live, NOW + 1800).await.as_deref(),
        Some("0.9.0"),
        "a failed check is trusted for an hour"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert_eq!(
        latest_at(home.path(), &live, NOW + 3700).await.as_deref(),
        Some("1.0.0")
    );
}

#[tokio::test]
async fn a_slow_answer_gives_up_quickly() {
    let home = TempHome::new();
    let (url, _) = stub("1.0.0", Duration::from_secs(30)).await;
    let started = std::time::Instant::now();
    assert_eq!(latest_at(home.path(), &env_with(url), NOW).await, None);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn off_reads_only_the_cache() {
    let home = TempHome::new();
    let off = env_with("off".into());
    assert_eq!(latest_at(home.path(), &off, NOW).await, None);
    assert!(read_cache(home.path()).is_none(), "off writes nothing");
    std::fs::create_dir_all(cache_path(home.path()).parent().unwrap()).unwrap();
    std::fs::write(
        cache_path(home.path()),
        json!({"checked_at": 1, "latest": "0.9.0", "ok": true}).to_string(),
    )
    .unwrap();
    assert_eq!(
        latest_at(home.path(), &off, NOW).await.as_deref(),
        Some("0.9.0")
    );
}

#[test]
fn whoami_gets_the_client_object() {
    let home = TempHome::new();
    let whoami = || CallToolResult::success(vec![ContentBlock::text(r#"{"agent":"a"}"#)]);
    let text = |r: &CallToolResult| -> Value {
        let ContentBlock::Text(t) = &r.content[0] else {
            panic!("not text")
        };
        serde_json::from_str(&t.text).unwrap()
    };
    // No cache yet: latest unknown, not outdated.
    let v = text(&axle::bridge::with_client_view(whoami(), Some(home.path())));
    assert_eq!(v["agent"], "a");
    assert_eq!(
        v["client"],
        json!({"version": VERSION, "latest": null, "outdated": false, "upgrade_command": "axl upgrade --yes"})
    );
    // A newer cached release, however old the cache: outdated.
    std::fs::create_dir_all(cache_path(home.path()).parent().unwrap()).unwrap();
    std::fs::write(
        cache_path(home.path()),
        json!({"checked_at": 1, "latest": "999.0.0", "ok": true}).to_string(),
    )
    .unwrap();
    let v = text(&axle::bridge::with_client_view(whoami(), Some(home.path())));
    assert_eq!(v["client"]["latest"], "999.0.0");
    assert_eq!(v["client"]["outdated"], true);
    // Errors and non-objects pass through untouched.
    let err = CallToolResult::error(vec![ContentBlock::text("axle unavailable: x")]);
    let out = axle::bridge::with_client_view(err.clone(), Some(home.path()));
    assert_eq!(out, err);
    let plain = CallToolResult::success(vec![ContentBlock::text("not json")]);
    assert_eq!(axle::bridge::with_client_view(plain.clone(), None), plain);
}
