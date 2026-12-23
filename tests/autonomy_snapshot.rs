//! Autonomy's published status snapshot (`service::autonomy::snapshot`): a process that
//! never runs the pass serves the stored row, falls back to its own computation once the row
//! is stale, and the worker recomputes shortly after an autonomy-relevant event.

use crate::common;

use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

use axle::clock::TestClock;
use axle::config::ServerConfig;
use axle::domain::ServerSettings;
use axle::events::Event;
use axle::http::AppState;
use axle::settings::SettingScope;
use axle::store::Store;
use serde_json::json;
use time::Duration;
use time::macros::datetime;

const T0: time::OffsetDateTime = datetime!(2026-12-10 9:00 UTC);

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_UI_AUTH" => Some("none".into()),
        _ => None,
    })
    .unwrap()
}

/// One project with autonomy `resume` over `store`.
async fn seed(store: &Arc<dyn Store>) {
    let p = store
        .upsert_project("github.com/acme/web", "web", T0)
        .await
        .unwrap();
    axle::service::settings::set(
        &**store,
        T0,
        SettingScope::Project(p.id),
        "work.autonomy",
        &json!("resume"),
    )
    .await
    .unwrap();
}

async fn pause(store: &Arc<dyn Store>, on: bool) {
    store
        .put_server_settings(
            &ServerSettings {
                wake_paused: on,
                headless_paused: false,
            },
            T0,
        )
        .await
        .unwrap();
}

fn chips(snap: &axle::service::autonomy::snapshot::StatusSnapshot) -> Vec<String> {
    snap.projects.iter().map(|c| c.chip.clone()).collect()
}

/// Calls by store method so far.
fn calls(state: &AppState) -> std::collections::BTreeMap<String, u64> {
    let mut out = std::collections::BTreeMap::new();
    for line in state.metrics.encode().lines() {
        if let Some(rest) = line.strip_prefix("axl_store_query_seconds_count{method=\"")
            && let Some((m, v)) = rest.split_once("\"} ")
        {
            out.insert(m.to_string(), v.trim().parse().unwrap_or(0));
        }
    }
    out
}

/// A web process over the same database reads what the worker published (one read of the
/// stored row, no evaluation), and once the row is stale computes and publishes its own.
#[tokio::test]
async fn web_process_serves_the_stored_row_until_stale() {
    let (store, _db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let worker = AppState::new(store.clone(), clock.clone(), config());
    let web = AppState::new(store.clone(), clock.clone(), config());
    seed(&worker.store).await;
    let published = worker.autonomy.publish().await.unwrap();
    assert_eq!(chips(&published), vec!["Autonomy: resume"]);

    let before = calls(&web);
    let snap = web.autonomy.current_snapshot().await.unwrap();
    assert_eq!(*snap, *published);
    let after = calls(&web);
    let used: Vec<_> = after
        .iter()
        .filter(|(m, n)| before.get(*m).copied().unwrap_or(0) < **n)
        .map(|(m, _)| m.clone())
        .collect();
    // The event relay may start after AppState construction and take its own cursor. The
    // snapshot read itself remains one stored-row lookup; the cursor does not evaluate it.
    assert!(used.contains(&"autonomy_snapshot".to_string()));
    assert!(
        used.iter()
            .all(|method| matches!(method.as_str(), "autonomy_snapshot" | "outbox_start_cursor"))
    );

    // Wake-ups paused, nothing published: the row stands while it is fresh.
    pause(&worker.store, true).await;
    clock.advance(Duration::seconds(40));
    let snap = web.autonomy.current_snapshot().await.unwrap();
    assert_eq!(chips(&snap), vec!["Autonomy: resume"]);
    // Two passes missed: the web process computes its own and stores it.
    clock.advance(Duration::seconds(21));
    let snap = web.autonomy.current_snapshot().await.unwrap();
    assert_eq!(chips(&snap), vec!["Autonomy held · wake-ups paused"]);
    assert_eq!(snap.computed_at, T0 + Duration::seconds(61));
    let row = store.autonomy_snapshot().await.unwrap().unwrap();
    assert_eq!(row.computed_at, snap.computed_at);
}

/// The worker's subscriber recomputes after an autonomy-relevant event, once the burst has
/// settled (debounced), not on the event itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_event_republishes_after_the_debounce() {
    let (store, _db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let state = AppState::new(store.clone(), clock.clone(), config());
    seed(&state.store).await;
    let first = state.autonomy.publish().await.unwrap();
    assert_eq!(chips(&first), vec!["Autonomy: resume"]);
    let publisher = tokio::spawn(
        state
            .autonomy
            .clone()
            .run_publisher(state.bus.clone(), state.shutdown.clone()),
    );
    // Let the subscriber subscribe before the event goes out.
    tokio::time::sleep(StdDuration::from_millis(100)).await;

    pause(&state.store, true).await;
    let sent = Instant::now();
    state
        .bus
        .emit(Event::settings_changed(SettingScope::User, "wake.paused"))
        .await;
    // Burst: more events inside the debounce cost no extra computation.
    for _ in 0..3 {
        state
            .bus
            .emit(Event::settings_changed(SettingScope::User, "wake.paused"))
            .await;
    }
    tokio::time::sleep(StdDuration::from_millis(300)).await;
    assert_eq!(
        chips(&state.autonomy.current_snapshot().await.unwrap()),
        vec!["Autonomy: resume"],
        "republished before the debounce"
    );
    let changed = loop {
        let snap = state.autonomy.current_snapshot().await.unwrap();
        if chips(&snap) != chips(&first) {
            break snap;
        }
        assert!(
            sent.elapsed() < StdDuration::from_secs(10),
            "never republished"
        );
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    };
    assert_eq!(chips(&changed), vec!["Autonomy held · wake-ups paused"]);
    assert!(sent.elapsed() >= axle::service::autonomy::snapshot::DEBOUNCE);
    state.shutdown.trigger();
    publisher.await.unwrap();
}

/// A publish that says something new tells open pages (`AutonomyStatusChanged`); one that
/// says the same, or the process's first, does not.
#[tokio::test]
async fn a_changed_snapshot_is_announced() {
    let (store, _db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let state = AppState::new(store.clone(), clock.clone(), config());
    seed(&state.store).await;
    let mut rx = state.bus.subscribe();
    state.autonomy.publish().await.unwrap();
    clock.advance(Duration::seconds(30));
    state.autonomy.publish().await.unwrap();
    assert!(rx.try_recv().is_err(), "nothing new to announce");
    pause(&state.store, true).await;
    let snap = state.autonomy.publish().await.unwrap();
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::AutonomyStatusChanged {
            snapshot_at: snap.computed_at
        }
    );
}

/// When the worker's announcement reaches a web process (relayed over the outbox), the web
/// process reads the worker's new row on its next read instead of the snapshot it holds.
#[tokio::test]
async fn an_announcement_makes_the_web_process_reread_the_row() {
    let (store, _db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let worker = AppState::new(store.clone(), clock.clone(), config());
    let web = AppState::new(store.clone(), clock.clone(), config());
    seed(&worker.store).await;
    worker.autonomy.publish().await.unwrap();
    let held = web.autonomy.current_snapshot().await.unwrap();
    assert_eq!(chips(&held), vec!["Autonomy: resume"]);
    clock.advance(Duration::seconds(1));
    pause(&worker.store, true).await;
    let new = worker.autonomy.publish().await.unwrap();
    // Within the row recheck the web process still serves what it holds...
    assert_eq!(
        chips(&web.autonomy.current_snapshot().await.unwrap()),
        vec!["Autonomy: resume"]
    );
    // ...until the announcement arrives.
    web.autonomy.seen_published(new.computed_at);
    assert_eq!(
        chips(&web.autonomy.current_snapshot().await.unwrap()),
        vec!["Autonomy held · wake-ups paused"]
    );
}

/// A worker's first publish (a restart, or a new leader) is announced when it differs from
/// the stored snapshot a web process may have served.
#[tokio::test]
async fn a_first_publish_that_differs_from_the_stored_one_is_announced() {
    let (store, _db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let old_worker = AppState::new(store.clone(), clock.clone(), config());
    seed(&old_worker.store).await;
    old_worker.autonomy.publish().await.unwrap();
    pause(&old_worker.store, true).await;
    clock.advance(Duration::seconds(5));
    let new_worker = AppState::new(store.clone(), clock.clone(), config());
    let mut rx = new_worker.bus.subscribe();
    let snap = new_worker.autonomy.publish().await.unwrap();
    assert_eq!(
        rx.try_recv().unwrap(),
        Event::AutonomyStatusChanged {
            snapshot_at: snap.computed_at
        }
    );
}

/// A publish whose computation the store rejects (another process stored a later one while
/// it ran) serves the stored one instead and announces nothing.
#[tokio::test]
async fn a_rejected_publish_serves_the_newer_stored_snapshot() {
    use axle::store::AutonomySnapshotRow;
    let (store, _db) = common::sqlite_store().await;
    let clock = Arc::new(TestClock::new(T0));
    let state = AppState::new(store.clone(), clock.clone(), config());
    seed(&state.store).await;
    let mine = state.autonomy.publish().await.unwrap();
    // Another process stored a snapshot computed later than this process's next one.
    let mut theirs = (*mine).clone();
    theirs.computed_at = T0 + Duration::seconds(10);
    theirs.projects[0].chip = "Autonomy held · quiet hours".into();
    store
        .put_autonomy_snapshot(&AutonomySnapshotRow {
            computed_at: theirs.computed_at,
            payload: serde_json::to_string(&theirs).unwrap(),
        })
        .await
        .unwrap();
    clock.advance(Duration::seconds(5));
    let mut rx = state.bus.subscribe();
    let served = state.autonomy.publish().await.unwrap();
    assert_eq!(*served, theirs);
    assert_eq!(*state.autonomy.current_snapshot().await.unwrap(), theirs);
    assert!(rx.try_recv().is_err());
}
