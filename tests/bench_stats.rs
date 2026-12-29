//! Stats read benchmarks: the baseline for the stats performance work. Ignored by default;
//! they seed a large dataset (`tests/common/bench.rs`, sized by `AXL_BENCH_SCALE`, default
//! `0.1` of the full million usage records) and print timings. The usage bench times every
//! read both raw and through the rollup, and asserts the rollup's targets (usage page under
//! 300 ms, the API budget under 20 ms, the process metrics under 300 ms) in release builds,
//! and on Postgres in any build:
//!
//! ```sh
//! AXL_BENCH_SCALE=1 cargo test --release --test misc bench_stats:: -- --ignored --nocapture
//! AXL_TEST_PG_URL=… cargo test --release --features pg-tests --test misc bench_stats:: -- --ignored --nocapture
//! ```
//!
//! Each line is `BENCH <backend> <read> best <ms> first <ms> worst <ms>` over a few runs.

use crate::common;

use std::sync::Arc;

use axle::domain::Billing;
use axle::store::{
    DeliveryMergeFilter, DeliveryWaitFilter, ProcessMetricsFilter, Store, UsageFilter, UsageGroup,
};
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
    seeded(&s, "usage rollup (full rebuild)", s.usage_rollup(&*store)).await;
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
    // The autonomy gate's API budget: today's API-billed spend, and by model when unpriced.
    let budget = UsageFilter {
        from: Some(s.now - Duration::hours(10)),
        billing: Some(Billing::Api),
        ..UsageFilter::default()
    };
    let st = &store;
    let sum = |f: &UsageFilter, g: UsageGroup, raw: bool| {
        let (st, f) = (st.clone(), f.clone());
        async move {
            if raw {
                st.usage_summary_raw(&f, g).await.unwrap()
            } else {
                st.usage_summary(&f, g).await.unwrap()
            }
        }
    };
    let (sum, week, heat, budget) = (&sum, &week, &heat, &budget);
    let page = |raw: bool| async move {
        tokio::join!(
            sum(week, UsageGroup::Total, raw),
            sum(week, UsageGroup::Project, raw),
            sum(week, UsageGroup::Day, raw),
            sum(heat, UsageGroup::Day, raw),
        );
    };
    let api = |raw: bool| async move {
        sum(budget, UsageGroup::Total, raw).await;
        sum(budget, UsageGroup::Model, raw).await;
    };
    for (raw, how) in [(true, "raw"), (false, "rollup")] {
        timed(b, &format!("usage 7d Total ({how})"), RUNS, || {
            sum(week, UsageGroup::Total, raw)
        })
        .await;
        timed(b, &format!("usage 7d by Project ({how})"), RUNS, || {
            sum(week, UsageGroup::Project, raw)
        })
        .await;
        timed(b, &format!("usage 7d by Day ({how})"), RUNS, || {
            sum(week, UsageGroup::Day, raw)
        })
        .await;
        timed(
            b,
            &format!("usage heatmap 53w by Day ({how})"),
            RUNS,
            || sum(heat, UsageGroup::Day, raw),
        )
        .await;
        timed(
            b,
            &format!("usage page, 4 sums at once ({how})"),
            RUNS,
            || page(raw),
        )
        .await;
        timed(b, &format!("api_budget Total+Model ({how})"), RUNS, || {
            api(raw)
        })
        .await;
    }
    let page_ms = best_ms(RUNS, || page(false)).await;
    let api_ms = best_ms(RUNS, || api(false)).await;
    println!("BENCH {b:<8} rollup page {page_ms:.1} ms, api_budget {api_ms:.1} ms");
    // The targets hold in release builds; a dev build runs SQLite's C code unoptimised, so
    // only Postgres (a server of its own) is held to them there.
    if !cfg!(debug_assertions) || b == "postgres" {
        assert!(page_ms < 300.0, "usage page {page_ms:.1} ms (target 300)");
        assert!(api_ms < 20.0, "api_budget {api_ms:.1} ms (target 20)");
    }
});

/// The best of `runs` runs of `f`, in milliseconds.
async fn best_ms<F, Fut>(runs: usize, mut f: F) -> f64
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut best = f64::MAX;
    for _ in 0..runs {
        let start = std::time::Instant::now();
        f().await;
        best = best.min(start.elapsed().as_secs_f64() * 1000.0);
    }
    best
}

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

// `/ui/metrics` and `/v1/metrics`: the process metrics over the page's default 30 days,
// every project and one project, with the stage durations from the raw rows and through the
// task-flow rollup. Target: under 300 ms, asserted like the usage page's.
bench_matrix!(
    process_metrics,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let s = seeder(&store, raw).await;
        seeded(&s, "base", s.base()).await;
        seeded(&s, "tasks", s.tasks()).await;
        s.analyze().await;
        seeded(&s, "task-flow rollup (full rebuild)", s.task_flow(&*store)).await;
        s.analyze().await;
        let b = s.backend();
        let all = ProcessMetricsFilter {
            project: None,
            since: s.now - Duration::days(30),
            now: s.now,
        };
        let one = ProcessMetricsFilter {
            project: Some(s.project_id(2).into()),
            ..all
        };
        let st = &store;
        let read = |f: ProcessMetricsFilter, raw: bool| async move {
            if raw {
                st.process_metrics_raw(&f).await.unwrap().stages.len()
            } else {
                st.process_metrics(&f).await.unwrap().stages.len()
            }
        };
        for (raw, how) in [(true, "raw"), (false, "rollup")] {
            timed(b, &format!("process_metrics 30d ({how})"), RUNS, || {
                read(all, raw)
            })
            .await;
            timed(
                b,
                &format!("process_metrics 30d, one project ({how})"),
                RUNS,
                || read(one, raw),
            )
            .await;
        }
        let ms = best_ms(RUNS, || async {
            read(all, false).await;
        })
        .await;
        println!("BENCH {b:<8} rollup process_metrics {ms:.1} ms");
        if !cfg!(debug_assertions) || b == "postgres" {
            assert!(ms < 300.0, "process_metrics {ms:.1} ms (target 300)");
        }
    }
);

/// The best time, in ms, of each `process_metrics` read on its own over 30 days: every
/// project (`project = None`) or one. Runs each statement on the raw pool with the store's
/// own SQL (`PROCESS_METRICS_QUERIES`) and binds.
async fn process_read_ms(
    s: &Seeder,
    label: &str,
    sql: &'static str,
    project: Option<uuid::Uuid>,
) -> f64 {
    let b = s.backend();
    let since = s.now - Duration::days(30);
    let enc = |t: time::OffsetDateTime| {
        t.format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z"
        ))
        .unwrap()
    };
    let label = format!(
        "{label} 30d{}",
        if project.is_some() {
            ", one project"
        } else {
            ""
        }
    );
    let raw = &s.raw;
    let scope = if raw.is_sqlite() {
        raw.text("SELECT id FROM scopes WHERE name = 'default'")
            .await
    } else {
        raw.text("SELECT axl_current_scope()::text").await
    };
    let run = || async {
        match raw {
            RawDb::Sqlite(pool) => sqlx::query(sql)
                .bind(scope.clone())
                .bind(project.map(|p| p.to_string()))
                .bind(enc(since))
                .bind(enc(s.now))
                .fetch_all(pool)
                .await
                .expect("process read")
                .len(),
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => sqlx::query(sql)
                .bind(uuid::Uuid::parse_str(&scope).unwrap())
                .bind(project)
                .bind(since)
                .bind(s.now)
                .fetch_all(pool)
                .await
                .expect("process read")
                .len(),
        }
    };
    timed(b, &label, RUNS, run).await;
    best_ms(RUNS, || async {
        run().await;
    })
    .await
}

/// The best time, in ms, of the every-project flakes read over the CI episodes
/// (`CI_EPISODE_FLAKES`), over 30 days.
async fn episode_flakes_ms(s: &Seeder) -> f64 {
    let b = s.backend();
    let since = s.now - Duration::days(30);
    let enc = |t: time::OffsetDateTime| {
        t.format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z"
        ))
        .unwrap()
    };
    let raw = &s.raw;
    let scope = if raw.is_sqlite() {
        raw.text("SELECT id FROM scopes WHERE name = 'default'")
            .await
    } else {
        String::new()
    };
    let run = || async {
        match raw {
            RawDb::Sqlite(pool) => sqlx::query(axle::store::sqlite::CI_EPISODE_FLAKES)
                .bind(scope.clone())
                .bind(enc(since))
                .bind(enc(s.now))
                .fetch_all(pool)
                .await
                .expect("episode flakes")
                .len(),
            #[cfg(feature = "pg-tests")]
            RawDb::Postgres(pool) => sqlx::query(axle::store::postgres::CI_EPISODE_FLAKES)
                .bind(since)
                .bind(s.now)
                .fetch_all(pool)
                .await
                .expect("episode flakes")
                .len(),
        }
    };
    timed(b, "flakes from ci_episodes 30d", RUNS, run).await;
    best_ms(RUNS, || async {
        run().await;
    })
    .await
}

// The process metrics' reads besides the stage spans, each on its own, over the page's
// default 30 days: review rounds and CI causes (`json_each` / `jsonb_array_elements_text`
// over the failing checks), refused wakes, claim activity, and the flakes: every project's
// from the CI episodes (the raw LAG/LEAD query per PR head timed as the reference), one
// project's from the raw query. Target: each
// under 100 ms, and the whole process_metrics under 300 ms with the observations seeded,
// asserted like the other targets.
bench_matrix!(
    process_reads,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let s = seeder(&store, raw).await;
        seeded(&s, "base", s.base()).await;
        seeded(&s, "tasks", s.tasks()).await;
        seeded(&s, "observations and wakes", s.process()).await;
        s.analyze().await;
        seeded(&s, "task-flow rollup (full rebuild)", s.task_flow(&*store)).await;
        seeded(&s, "CI episodes (full rebuild)", s.ci_episodes(&*store)).await;
        s.analyze().await;
        let b = s.backend();
        let q = if s.raw.is_sqlite() {
            &axle::store::sqlite::PROCESS_METRICS_QUERIES
        } else {
            &axle::store::postgres::PROCESS_METRICS_QUERIES
        };
        let one = Some(s.project_id(2));
        // Every project's flakes come from the episodes, so the raw query over every
        // project is the reference only: timed, not held to the target. A one-project report
        // reads the raw query (held to it).
        process_read_ms(&s, "flakes (raw reference)", q.flakes, None).await;
        let mut slowest = (0.0f64, String::new());
        let ms = process_read_ms(&s, "flakes (raw)", q.flakes, one).await;
        if ms > slowest.0 {
            slowest = (ms, "flakes, one project".to_string());
        }
        for (label, sql) in [
            ("review_rounds", q.review_rounds),
            ("ci_causes", q.ci_causes),
            ("refused_wakes", q.refused_wakes),
            ("claim_activity", q.claim_activity),
        ] {
            for project in [None, one] {
                let ms = process_read_ms(&s, label, sql, project).await;
                if ms > slowest.0 {
                    slowest = (ms, label.to_string());
                }
            }
        }
        let ms = episode_flakes_ms(&s).await;
        if ms > slowest.0 {
            slowest = (ms, "flakes from ci_episodes".to_string());
        }
        let all = ProcessMetricsFilter {
            project: None,
            since: s.now - Duration::days(30),
            now: s.now,
        };
        timed(
            b,
            "process_metrics 30d, with observations",
            RUNS,
            || async { store.process_metrics(&all).await.unwrap().ci_causes.len() },
        )
        .await;
        let page = best_ms(RUNS, || async {
            store.process_metrics(&all).await.unwrap();
        })
        .await;
        let (ms, read) = slowest;
        println!(
            "BENCH {b:<8} slowest process read {read} {ms:.1} ms, process_metrics {page:.1} ms"
        );
        if !cfg!(debug_assertions) || b == "postgres" {
            assert!(ms < 100.0, "{read} {ms:.1} ms (target 100)");
            assert!(page < 300.0, "process_metrics {page:.1} ms (target 300)");
        }
    }
);

// Delivery health (`/ui/metrics`' section and Home's line): the three fact reads it makes
// (follow-ups by day, owner-wait samples, first push to deployed), every project and one,
// over the default 30-day page's window (its 12-week strip: 84 days) and the widest (the
// 90-day period and the one before: 180 days), with the per-merge outcomes as the raw
// reference; then the whole metrics report at 30 and 90 days and Home's 30-day summary.
// The facts are exact and bounded, so they are not rolled up (see docs/process-metrics.md).
// Targets: the 30-day report under 300 ms and Home's summary under 100 ms on both backends;
// the three reads under 100 ms at 84 and 180 days and the 90-day report under 300 ms on
// Postgres (the server's backend). SQLite's reads are printed, not held: at 84 days they
// measured 60-111 ms on a loaded machine (one run to the next, same code).
bench_matrix!(
    delivery_health,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let s = seeder(&store, raw).await;
        seeded(&s, "base", s.base()).await;
        seeded(&s, "tasks", s.tasks()).await;
        s.analyze().await;
        seeded(&s, "task-flow rollup (full rebuild)", s.task_flow(&*store)).await;
        seeded(&s, "delivery facts", s.delivery()).await;
        s.analyze().await;
        let b = s.backend();
        let st = &store;
        let filters = |project, days| {
            let (since, until) = (s.now - Duration::days(days), s.now);
            (
                DeliveryMergeFilter {
                    project,
                    since,
                    until,
                },
                DeliveryWaitFilter {
                    project,
                    since,
                    until,
                },
            )
        };
        let reads = |project: Option<axle::domain::ProjectId>, days: i64| async move {
            let (m, w) = filters(project, days);
            let (a, b, c) = tokio::join!(
                st.delivery_followup_days(&m),
                st.delivery_wait_samples(&w),
                st.push_to_deploy_samples(&w),
            );
            (a.unwrap().len(), b.unwrap().len(), c.unwrap().len())
        };
        let one = Some(s.project_id(2).into());
        for days in [84, 180] {
            for project in [None, one] {
                let tag = format!(
                    "{days}d{}",
                    if project.is_some() {
                        ", one project"
                    } else {
                        ""
                    }
                );
                let (m, w) = filters(project, days);
                let (m, w) = (&m, &w);
                timed(
                    b,
                    &format!("merge outcomes (raw reference) {tag}"),
                    RUNS,
                    || async { st.delivery_merge_outcomes(m).await.unwrap().len() },
                )
                .await;
                timed(
                    b,
                    &format!("delivery_followup_days {tag}"),
                    RUNS,
                    || async { st.delivery_followup_days(m).await.unwrap().len() },
                )
                .await;
                timed(b, &format!("delivery_wait_samples {tag}"), RUNS, || async {
                    st.delivery_wait_samples(w).await.unwrap().len()
                })
                .await;
                timed(
                    b,
                    &format!("push_to_deploy_samples {tag}"),
                    RUNS,
                    || async { st.push_to_deploy_samples(w).await.unwrap().len() },
                )
                .await;
                let (m, w, p) = timed(b, &format!("delivery reads {tag}"), RUNS, || {
                    reads(project, days)
                })
                .await;
                println!("BENCH {b:<8} rows read {tag}: {m} merge days, {w} waits, {p} deployed");
                // Velocity and feature flow (`store::velocity`): printed, not held.
                let (vf, _) = filters(project, days);
                let vf = &vf;
                timed(b, &format!("velocity_merges {tag}"), RUNS, || async {
                    st.velocity_merges(vf).await.unwrap().len()
                })
                .await;
                timed(b, &format!("feature_flow {tag}"), RUNS, || async {
                    st.feature_flow(vf).await.unwrap().len()
                })
                .await;
                timed(b, &format!("wip_spans {tag}"), RUNS, || async {
                    st.wip_spans(vf).await.unwrap().len()
                })
                .await;
                timed(b, &format!("release_cadence {tag}"), RUNS, || async {
                    st.release_cadence(vf).await.unwrap().lags.len()
                })
                .await;
                timed(b, &format!("merge_queue_events {tag}"), RUNS, || async {
                    st.merge_queue_events(vf).await.unwrap().len()
                })
                .await;
                timed(b, &format!("velocity report {tag}"), RUNS, || async {
                    axle::service::velocity::velocity_report(&**st, vf)
                        .await
                        .unwrap()
                        .features
                        .len()
                })
                .await;
            }
        }
        let report = |days: &'static str| async move {
            let q = axle::service::process_metrics::ProcessMetricsQuery {
                project: None,
                days: Some(days.into()),
            };
            axle::service::process_metrics::report(&**st, &q, s.now)
                .await
                .unwrap()
                .delivery
                .followups
                .current
                .counts
                .merges
        };
        timed(b, "metrics report 30d", RUNS, || report("30")).await;
        timed(b, "metrics report 90d", RUNS, || report("90")).await;
        let summary = |project| async move {
            axle::service::process_metrics::summary(&**st, project, s.now)
                .await
                .unwrap()
                .words()
        };
        let line = timed(b, "home delivery summary 30d", RUNS, || summary(None)).await;
        println!("BENCH {b:<8} home line: {}", line.unwrap_or_default());
        let reads84 = best_ms(RUNS, || async {
            reads(None, 84).await;
        })
        .await;
        let reads180 = best_ms(RUNS, || async {
            reads(None, 180).await;
        })
        .await;
        let report30 = best_ms(RUNS, || async {
            report("30").await;
        })
        .await;
        let report90 = best_ms(RUNS, || async {
            report("90").await;
        })
        .await;
        let home = best_ms(RUNS, || async {
            summary(None).await;
        })
        .await;
        println!(
            "BENCH {b:<8} delivery reads 84d {reads84:.1} ms, 180d {reads180:.1} ms; \
             report 30d {report30:.1} ms, 90d {report90:.1} ms; home {home:.1} ms"
        );
        if !cfg!(debug_assertions) || b == "postgres" {
            assert!(report30 < 300.0, "report 30d {report30:.1} ms (target 300)");
            assert!(home < 100.0, "home summary {home:.1} ms (target 100)");
        }
        if b == "postgres" {
            assert!(
                reads84 < 100.0,
                "delivery reads 84d {reads84:.1} ms (target 100)"
            );
            assert!(
                reads180 < 100.0,
                "delivery reads 180d {reads180:.1} ms (target 100)"
            );
            assert!(report90 < 300.0, "report 90d {report90:.1} ms (target 300)");
        }
    }
);
