//! Attention page benchmarks: what `/ui/`, `/ui/board` and `/ui/needs` cost on a server with
//! history. Ignored by default; they seed a production-shaped dataset (`tests/common/bench.rs`:
//! 500 tasks across every status with their PRs, 20,000 more task events, 5,000 messages,
//! engine marks, process observations and the wake log, all times `AXL_BENCH_SCALE` / 0.1) and
//! print each page's wall time and its store calls by method:
//!
//! ```sh
//! cargo test --release --test misc bench_ui:: -- --ignored --nocapture
//! AXL_TEST_PG_URL=… cargo test --release --features pg-tests --test misc bench_ui:: -- --ignored --nocapture
//! ```
//!
//! Each page line is `BENCH <backend> <page> best <ms> first <ms> worst <ms>`, followed by the
//! first run's store calls (`calls`, summed `ms`) per method, most expensive first.

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use axle::config::ServerConfig;
use axle::http::{AppState, router};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::bench::{Seeder, Sizes};
use http_body_util::BodyExt;
use tower::ServiceExt;

const RUNS: usize = 5;

/// `store_matrix_raw!`, ignored: the benches run only when asked for.
macro_rules! bench_matrix {
    ($name:ident, $body:expr) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            #[ignore = "benchmark: run with --ignored --nocapture"]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite() {
                let (store, file) = crate::common::sqlite_store().await;
                let raw = crate::common::RawDb::sqlite(&file).await;
                let outcome = crate::common::catch_body(($body)(store, raw.clone())).await;
                raw.close().await;
                crate::common::resume(outcome);
            }

            #[cfg(feature = "pg-tests")]
            #[ignore = "benchmark: run with --ignored --nocapture"]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres() {
                let (store, schema) = crate::common::pg_store().await;
                let raw = crate::common::RawDb::Postgres(schema.pool().await);
                let outcome = crate::common::catch_body(($body)(store, raw.clone())).await;
                raw.close().await;
                schema.drop().await;
                crate::common::resume(outcome);
            }
        }
    };
}

/// Store calls and their summed seconds by method, from `axl_store_query_seconds`.
fn store_totals(state: &AppState) -> BTreeMap<String, (u64, f64)> {
    let mut out: BTreeMap<String, (u64, f64)> = BTreeMap::new();
    for line in state.metrics.encode().lines() {
        for (prefix, count) in [
            ("axl_store_query_seconds_count{method=\"", true),
            ("axl_store_query_seconds_sum{method=\"", false),
        ] {
            let Some(rest) = line.strip_prefix(prefix) else {
                continue;
            };
            let Some((method, value)) = rest.split_once("\"} ") else {
                continue;
            };
            let slot = out.entry(method.to_string()).or_default();
            let v: f64 = value.trim().parse().unwrap_or(0.0);
            if count {
                slot.0 = v as u64;
            } else {
                slot.1 = v;
            }
        }
    }
    out
}

/// One GET of `path`: its wall time and the store calls it made, by method.
async fn get(state: &AppState, path: &str) -> (f64, Vec<(String, u64, f64)>) {
    let before = store_totals(state);
    let req = Request::get(path)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let started = Instant::now();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        status,
        StatusCode::OK,
        "{path}: {}",
        String::from_utf8_lossy(&body)
    );
    let mut calls = Vec::new();
    for (m, (n, s)) in store_totals(state) {
        let (n0, s0) = before.get(&m).copied().unwrap_or_default();
        if n > n0 && !["relay_outbox_since", "outbox_start_cursor"].contains(&m.as_str()) {
            calls.push((m, n - n0, (s - s0) * 1000.0));
        }
    }
    calls.sort_by(|a, b| b.2.total_cmp(&a.2));
    (ms, calls)
}

bench_matrix!(
    attention_pages,
    |store: Arc<dyn axle::store::Store>, raw: common::RawDb| async move {
        let token = common::token(&*store).await;
        let scale = common::bench::scale() / 0.1;
        let n = |x: f64| (x * scale) as i64;
        let mut sizes = Sizes::at(0.0);
        sizes.tasks = n(500.0);
        sizes.sessions = n(600.0);
        sizes.observations = n(20_000.0);
        sizes.snapshots = n(500.0);
        let seeder = Seeder::new(raw, token, sizes).await;
        let backend = seeder.backend();
        let started = Instant::now();
        seeder.base().await;
        seeder.tasks().await;
        seeder.engine().await;
        seeder.process().await;
        seeder.ui(n(20_000.0), n(5_000.0), n(3_000.0)).await;
        seeder.ui_overlap(40, 1_000).await;
        seeder.analyze().await;
        println!(
            "SEED {backend} {sizes:?} in {:.1}s",
            started.elapsed().as_secs_f64()
        );
        let clock = Arc::new(axle::clock::TestClock::new(seeder.now));
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_UI_AUTH" => Some("none".into()),
            _ => None,
        })
        .unwrap();
        let state = AppState::new(store, clock, config);
        for page in ["/ui/", "/ui/board", "/ui/needs", "/ui/projects"] {
            let mut best = f64::MAX;
            let mut worst = 0.0f64;
            let mut first = None;
            for _ in 0..RUNS {
                let (ms, calls) = get(&state, page).await;
                best = best.min(ms);
                worst = worst.max(ms);
                first.get_or_insert((ms, calls));
            }
            let (first_ms, calls) = first.unwrap();
            let total: u64 = calls.iter().map(|c| c.1).sum();
            println!(
                "BENCH {backend:<8} {page:<14} best {best:>9.1} ms  first {first_ms:>9.1} ms  worst {worst:>9.1} ms  {total} calls"
            );
            for (m, n, ms) in calls.iter().take(12) {
                println!("      {m:<40} {n:>5} calls {ms:>9.1} ms");
            }
        }
    }
);

bench_matrix!(for_you, |store: Arc<dyn axle::store::Store>,
                        raw: common::RawDb| async move {
    let token = common::token(&*store).await;
    let scale = common::bench::scale() / 0.1;
    let n = |x: f64| (x * scale) as i64;
    let mut sizes = Sizes::at(0.0);
    sizes.tasks = n(500.0);
    sizes.sessions = n(600.0);
    let seeder = Seeder::new(raw, token, sizes).await;
    let backend = seeder.backend();
    seeder.base().await;
    seeder.tasks().await;
    // One message in five is the human's: 30,000 unread at the default scale.
    seeder.ui(1, n(150_000.0), 1).await;
    seeder.human_unread().await;
    seeder.analyze().await;
    let clock = Arc::new(axle::clock::TestClock::new(seeder.now));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_UI_AUTH" => Some("none".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock, config);
    let filter = axle::store::InboxFilter {
        limit: Some(axle::ui::activity::INBOX_LIMIT),
        ..Default::default()
    };
    common::bench::timed(backend, "inbox(Human)", RUNS, || {
        let (store, filter) = (store.clone(), filter.clone());
        async move {
            store
                .inbox(
                    axle::store::Recipient::Human,
                    &filter,
                    time::OffsetDateTime::now_utc(),
                )
                .await
                .unwrap()
        }
    })
    .await;
    let mut best = f64::MAX;
    let mut calls = Vec::new();
    for _ in 0..RUNS {
        let (ms, c) = get(&state, "/ui/activity").await;
        best = best.min(ms);
        calls = c;
    }
    println!("BENCH {backend:<8} /ui/activity  best {best:>9.1} ms");
    for (m, n, ms) in calls.iter().take(6) {
        println!("      {m:<40} {n:>5} calls {ms:>9.1} ms");
    }
});
