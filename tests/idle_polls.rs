//! Steady-state store calls of the server's background loops on an idle store.
//!
//! The benchmark runs the loops `axl serve` runs on a timer (the outbox relay, the wake
//! ticker and its pruner, the handoff ticker, the autonomy ticker and the stats reconciler)
//! over a seeded store with nothing to do, for `AXL_IDLE_BENCH_SECS` real seconds (default
//! 60), and prints the store calls per method per minute, read from the metered store's
//! `axl_store_query_seconds` counts. It is ignored by default:
//!
//! ```sh
//! cargo test --test server idle_polls:: -- --ignored --nocapture
//! AXL_TEST_PG_URL=… cargo test --features pg-tests --test server idle_polls:: -- --ignored --nocapture
//! ```
//!
//! Each line is `IDLE <backend> <method> <calls/min>`, then `IDLE <backend> total <calls/min>`.
//! The leader lease is not a store call (it pings its own connection) and is not counted
//! there; `leader_lease_queries_per_minute` counts its queries (six a minute) on Postgres.
//!
//! The other tests pin which store calls one idle pass of each loop makes, per backend: on
//! SQLite every pass runs its full set of reads and writes, exactly as before the Postgres
//! idle checks; on Postgres an idle pass is one `*_tick_due` read.

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axle::clock::SystemClock;
use axle::config::ServerConfig;
use axle::http::AppState;
use axle::store::Store;
use common::RawDb;
use common::bench::{Seeder, Sizes};

fn config(postgres: bool) -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        // Only the backend's kind is read from it here: the store is passed in.
        "DATABASE_URL" if postgres => Some("postgres://axl@localhost/axl".into()),
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap()
}

/// `axl_store_query_seconds_count` per method, from the metrics text.
fn calls(state: &AppState) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for line in state.metrics.encode().lines() {
        let Some(rest) = line.strip_prefix("axl_store_query_seconds_count{") else {
            continue;
        };
        let Some(method) = rest
            .split("method=\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
        else {
            continue;
        };
        let n = rest
            .rsplit(' ')
            .next()
            .and_then(|n| n.parse::<f64>().ok())
            .unwrap_or(0.0);
        *out.entry(method.to_string()).or_default() += n as u64;
    }
    out
}

fn delta(after: &BTreeMap<String, u64>, before: &BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    after
        .iter()
        .filter_map(|(k, v)| {
            let d = v - before.get(k).copied().unwrap_or(0);
            (d > 0).then(|| (k.clone(), d))
        })
        .collect()
}

/// `store_matrix_raw!`, ignored: the benchmark runs only when asked for.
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

bench_matrix!(idle_loops, |store: Arc<dyn Store>, raw: RawDb| async move {
    let postgres = !raw.is_sqlite();
    let backend = if postgres { "postgres" } else { "sqlite" };
    let token = common::token(&*store).await;
    // Projects, agents and sessions (30 live), no tasks: a server with nothing to do.
    let seeder = Seeder::new(raw, token, Sizes::at(0.02)).await;
    seeder.base().await;

    let secs: u64 = std::env::var("AXL_IDLE_BENCH_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let state = AppState::new(store, Arc::new(SystemClock), config(postgres));
    // Let the relay take its start cursor and connect before counting.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let before = calls(&state);
    let term = state.shutdown.clone();
    let loops = [
        state.wake.clone().spawn_ticker(term.clone()),
        state.handoff.clone().spawn_ticker(term.clone()),
        state.autonomy.clone().spawn_ticker(term.clone()),
        tokio::spawn(axle::service::stats::run_reconciler(
            state.store.clone(),
            state.clock.clone(),
            term.clone(),
        )),
    ];
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let counted = delta(&calls(&state), &before);
    term.trigger();
    for l in loops {
        let _ = l.await;
    }
    let per_min = |n: u64| n as f64 * 60.0 / secs as f64;
    let mut total = 0;
    for (method, n) in &counted {
        total += n;
        println!("IDLE {backend:<8} {method:<28} {:>7.1}", per_min(*n));
    }
    println!("IDLE {backend:<8} {:<28} {:>7.1}", "total", per_min(total));
});

/// Every store call an idle wake or handoff tick can make, either way. Calls of anything
/// else (the outbox relay, start-up work of the state) run beside a pass and are left out.
const TICK_CALLS: [&str; 8] = [
    "expire_receivers",
    "expire_reservations",
    "pending_wakes",
    "list_queued",
    "wake_tick_due",
    "due_handoffs",
    "list_handoffs",
    "handoff_tick_due",
];

/// The store calls of `pass` on `state` that are in [`TICK_CALLS`].
async fn calls_of<F: std::future::Future<Output = ()>>(
    state: &AppState,
    pass: F,
) -> BTreeMap<String, u64> {
    let before = calls(state);
    pass.await;
    let mut d = delta(&calls(state), &before);
    d.retain(|k, _| TICK_CALLS.contains(&k.as_str()));
    d
}

fn counts(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
    pairs.iter().map(|(k, n)| (k.to_string(), *n)).collect()
}

// SQLite mode is unchanged: every idle wake and handoff tick runs its full set of reads and
// writes. Postgres mode (on either store) asks the one `*_tick_due` read instead.
store_matrix!(
    idle_tick_calls_by_mode,
    |store: Arc<dyn Store>| async move {
        let sqlite = AppState::new(store.clone(), Arc::new(SystemClock), config(false));
        // The first pass fills the settings cache; the second is the steady state.
        sqlite.wake.tick().await.unwrap();
        let wake = calls_of(&sqlite, async { sqlite.wake.tick().await.unwrap() }).await;
        assert_eq!(
            wake,
            counts(&[
                ("expire_receivers", 1),
                ("expire_reservations", 1),
                ("list_queued", 1),
                ("pending_wakes", 1),
            ]),
            "SQLite mode: the full wake tick"
        );
        let handoff = calls_of(&sqlite, async { sqlite.handoff.tick().await.unwrap() }).await;
        assert_eq!(
            handoff,
            counts(&[("due_handoffs", 1), ("list_handoffs", 2)]),
            "SQLite mode: the full handoff tick"
        );

        let pg = AppState::new(store, Arc::new(SystemClock), config(true));
        pg.wake.tick().await.unwrap();
        let wake = calls_of(&pg, async { pg.wake.tick().await.unwrap() }).await;
        assert_eq!(wake, counts(&[("wake_tick_due", 1)]), "Postgres mode");
        let handoff = calls_of(&pg, async { pg.handoff.tick().await.unwrap() }).await;
        assert_eq!(handoff, counts(&[("handoff_tick_due", 1)]), "Postgres mode");
    }
);

/// The leader lease sends one query per poll: an idle leader probes its session every
/// `POLL_EVERY` (10 s), six queries a minute, down from thirty at the old 2 s poll. Run on
/// `common::FAST_LEASE`: one query per (shorter) poll is the same rule.
#[cfg(feature = "pg-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leader_lease_queries_per_minute() {
    use axle::config::Backend;
    const POLL_EVERY: Duration = common::FAST_LEASE.poll_every;
    const STARTUP_GRACE: Duration = common::FAST_LEASE.startup_grace;

    let (store, schema) = common::pg_store().await;
    let Backend::Postgres(urls) = schema.backend() else {
        unreachable!();
    };
    let outcome = common::catch_body(async move {
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some(urls.url.clone()),
            "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
            _ => None,
        })
        .unwrap();
        let state =
            AppState::new(store, Arc::new(SystemClock), config).with_timing(common::fast_lease());
        let leader = state.spawn_leader_tasks();
        tokio::time::timeout(STARTUP_GRACE + Duration::from_secs(5), async {
            while !state.leader.is_leader() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the replica took the lease");
        // Leadership starts the startup grace after the lock; the probes follow every poll
        // from the lock, so this window holds exactly two of them.
        let window = POLL_EVERY * 2 + Duration::from_secs(1);
        let before = state.leader.queries();
        tokio::time::sleep(window).await;
        let sent = state.leader.queries() - before;
        let per_min = sent as f64 * 60.0 / window.as_secs_f64();
        println!("IDLE postgres leader_lease {per_min:.1}");
        assert_eq!(sent, 2, "lease queries in {window:?}");
        assert!(state.leader.is_leader());
        state.shutdown.trigger();
        let _ = tokio::time::timeout(Duration::from_secs(5), leader).await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}
