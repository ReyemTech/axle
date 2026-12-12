//! Stats read benchmarks: the baseline for the stats performance work. Ignored by default;
//! they seed a large dataset (`tests/common/bench.rs`, sized by `AXL_BENCH_SCALE`, default
//! `0.1` of the full million usage records) and print timings without asserting on them:
//!
//! ```sh
//! AXL_BENCH_SCALE=1 cargo test --release --test bench_stats -- --ignored --nocapture
//! AXL_TEST_PG_URL=… cargo test --release --features pg-tests --test bench_stats -- --ignored --nocapture
//! ```
//!
//! Each line is `BENCH <backend> <read> best <ms> first <ms> worst <ms>` over a few runs.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::store::{ProcessMetricsFilter, Store, UsageFilter, UsageGroup};
use common::RawDb;
use common::bench::{Seeder, Sizes, timed};
use time::Duration;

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

async fn seeder(store: &Arc<dyn Store>, raw: RawDb) -> Seeder {
    let token = common::token(&**store).await;
    let sizes = Sizes::from_env();
    let s = Seeder::new(raw, token, sizes).await;
    println!("BENCH {} sizes {:?}", s.backend(), s.sizes);
    s
}

async fn seeded<F: std::future::Future<Output = ()>>(s: &Seeder, label: &str, f: F) {
    let start = std::time::Instant::now();
    f.await;
    println!(
        "BENCH {:<8} seed {label:<39} {:>9.0} ms",
        s.backend(),
        start.elapsed().as_secs_f64() * 1000.0
    );
}

// The usage page's four sums at its default (7 days, by project, by day) plus the 53-week
// heatmap, one by one, then all four the way the page runs them (at once).
bench_matrix!(usage_page, |store: Arc<dyn Store>, raw: RawDb| async move {
    let s = seeder(&store, raw).await;
    seeded(&s, "base", s.base()).await;
    seeded(&s, "tasks", s.tasks()).await;
    seeded(&s, "usage", s.usage()).await;
    s.analyze().await;
    let b = s.backend();
    let week = UsageFilter {
        from: Some(s.now - Duration::days(7)),
        ..UsageFilter::default()
    };
    let heat = UsageFilter {
        from: Some(s.now - Duration::weeks(53)),
        to: Some(s.now + Duration::days(1)),
        ..UsageFilter::default()
    };
    let st = &store;
    let sum = |f: &UsageFilter, g: UsageGroup| {
        let (st, f) = (st.clone(), f.clone());
        async move { st.usage_summary(&f, g).await.unwrap() }
    };
    timed(b, "usage 7d Total", RUNS, || sum(&week, UsageGroup::Total)).await;
    timed(b, "usage 7d by Project", RUNS, || {
        sum(&week, UsageGroup::Project)
    })
    .await;
    timed(b, "usage 7d by Day", RUNS, || sum(&week, UsageGroup::Day)).await;
    let days = timed(b, "usage heatmap 53w by Day", RUNS, || {
        sum(&heat, UsageGroup::Day)
    })
    .await;
    timed(b, "usage page, 4 sums one after another", RUNS, || async {
        sum(&week, UsageGroup::Total).await;
        sum(&week, UsageGroup::Project).await;
        sum(&week, UsageGroup::Day).await;
        sum(&heat, UsageGroup::Day).await;
    })
    .await;
    timed(b, "usage page, 4 sums at once (try_join)", RUNS, || async {
        tokio::join!(
            sum(&week, UsageGroup::Total),
            sum(&week, UsageGroup::Project),
            sum(&week, UsageGroup::Day),
            sum(&heat, UsageGroup::Day),
        );
    })
    .await;
    println!("BENCH {b:<8} heatmap days {}", days.len());
});

// The top bar's and Home's live-session read: every session then filtered (before), and the
// heartbeat range (`list_live_sessions`).
bench_matrix!(
    live_sessions,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let s = seeder(&store, raw).await;
        seeded(&s, "base", s.base()).await;
        s.analyze().await;
        let b = s.backend();
        let since = s.now - Duration::seconds(90);
        let old = timed(
            b,
            "live sessions: list_sessions(None) + filter",
            RUNS,
            || async {
                store
                    .list_sessions(None)
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|(_, x)| x.last_heartbeat_at >= since)
                    .count()
            },
        )
        .await;
        let new = timed(
            b,
            "live sessions: list_live_sessions(since)",
            RUNS,
            || async { store.list_live_sessions(since).await.unwrap().len() },
        )
        .await;
        let day = timed(b, "home agents: list_live_sessions(24h)", RUNS, || async {
            store
                .list_live_sessions(s.now - Duration::hours(24))
                .await
                .unwrap()
                .len()
        })
        .await;
        println!("BENCH {b:<8} live {old} / {new}, last 24h {day}");
    }
);

// The Engine Health tab's log reads.
bench_matrix!(
    engine_health,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let s = seeder(&store, raw).await;
        seeded(&s, "engine", s.engine()).await;
        s.analyze().await;
        let b = s.backend();
        timed(b, "engine latest_engine_observations", RUNS, || async {
            store.latest_engine_observations().await.unwrap().len()
        })
        .await;
        timed(b, "engine engine_snapshot_counts", RUNS, || async {
            store.engine_snapshot_counts().await.unwrap().len()
        })
        .await;
        timed(b, "engine observation_tally 24h", RUNS, || async {
            store
                .engine_observation_tally(s.now - Duration::days(1))
                .await
                .unwrap()
                .len()
        })
        .await;
        timed(b, "engine observation_tally 7d", RUNS, || async {
            store
                .engine_observation_tally(s.now - Duration::days(7))
                .await
                .unwrap()
                .len()
        })
        .await;
    }
);

// `/ui/metrics`: the process metrics over its default 30 days, every project.
bench_matrix!(
    process_metrics,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let s = seeder(&store, raw).await;
        seeded(&s, "base", s.base()).await;
        seeded(&s, "tasks", s.tasks()).await;
        s.analyze().await;
        let b = s.backend();
        let filter = ProcessMetricsFilter {
            project: None,
            since: s.now - Duration::days(30),
            now: s.now,
        };
        timed(b, "process_metrics 30d", RUNS, || async {
            store.process_metrics(&filter).await.unwrap().stages.len()
        })
        .await;
    }
);
