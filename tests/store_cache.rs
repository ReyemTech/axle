//! The settings and `account_limits` cache (`store::cache`) behind `AppState`'s store, in
//! both stores: a write in this process is read back at once, one that bypasses it is seen
//! within the TTL, scopes stay apart, and the database is read once per TTL.

#[macro_use]
mod common;

use std::sync::Arc;
use std::time::Duration as StdDuration;

use axle::clock::{Clock, TestClock};
use axle::domain::{ProjectId, SessionId};
use axle::events::{Event, EventBus};
use axle::http::Shutdown;
use axle::metrics::Metrics;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::settings;
use axle::settings::SettingScope;
use axle::store::cache::{LIMITS_TTL, SETTINGS_TTL, StoreCache};
use axle::store::metered::MeteredStore;
use axle::store::{AccountKey, LimitReport, LimitSource, LimitWindow, Store};
use common::pausing_store::PausingStore;
use serde_json::json;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);
const CAP: &str = "ui.board_column_cap";

/// `raw` (the database, which a test writes to directly to stand in for another process),
/// `counted` (counts the calls that reach it) and `cached` (what `AppState` serves).
struct Fixture {
    raw: Arc<dyn Store>,
    counted: Arc<PausingStore>,
    cached: Arc<dyn Store>,
    cache: Arc<StoreCache>,
    clock: Arc<TestClock>,
}

fn fixture(raw: Arc<dyn Store>) -> Fixture {
    let clock = Arc::new(TestClock::new(T0));
    let counted = PausingStore::new(raw.clone());
    let cache = Arc::new(StoreCache::new(clock.clone()));
    let cached: Arc<dyn Store> = Arc::new(
        MeteredStore::new(counted.clone(), Arc::new(Metrics::new())).with_cache(cache.clone()),
    );
    Fixture {
        raw,
        counted,
        cached,
        cache,
        clock,
    }
}

async fn resolve(store: &dyn Store, key: &str, host: &str) -> Resolved {
    IdentityService::resolve(
        store,
        &TestClock::new(T0),
        IdentityInput {
            project_key: Some(key.into()),
            host: host.into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(store).await,
            folder: None,
        },
    )
    .await
    .unwrap()
}

async fn project(store: &dyn Store, key: &str) -> ProjectId {
    resolve(store, key, "mac").await.project.unwrap().id
}

async fn cap(store: &dyn Store, project: Option<ProjectId>) -> usize {
    settings::effective(store, project)
        .await
        .unwrap()
        .board_column_cap()
}

fn report(s: &Resolved, observed: OffsetDateTime, used: f64) -> LimitReport {
    LimitReport {
        key: AccountKey {
            host: s.agent.host.clone(),
            harness: s.agent.harness.clone(),
            account_ref: "default".into(),
        },
        source: LimitSource::CodexAppServer,
        plan: None,
        session: s.session.id,
        observed_at: observed,
        received_at: observed,
        windows: vec![LimitWindow {
            minutes: 300,
            used_percent: used,
            resets_at: None,
        }],
    }
}

store_matrix!(a_write_here_is_read_back_at_once, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(store);
    let p = project(&*f.raw, "github.com/acme/a").await;
    assert_eq!(cap(&*f.cached, Some(p)).await, 12);
    let now = f.clock.now();
    settings::set(&*f.cached, now, SettingScope::User, CAP, &json!(8))
        .await
        .unwrap();
    assert_eq!(cap(&*f.cached, Some(p)).await, 8);
    assert_eq!(cap(&*f.cached, None).await, 8);
    settings::set(&*f.cached, now, SettingScope::Project(p), CAP, &json!(5))
        .await
        .unwrap();
    assert_eq!(cap(&*f.cached, Some(p)).await, 5);
    settings::reset(&*f.cached, now, SettingScope::Project(p), CAP)
        .await
        .unwrap();
    assert_eq!(cap(&*f.cached, Some(p)).await, 8);
    // `all_settings` (the board's `AllEffective`) too.
    settings::set(&*f.cached, now, SettingScope::Project(p), CAP, &json!(4))
        .await
        .unwrap();
    let all = settings::all_effective(&*f.cached).await.unwrap();
    assert_eq!(all.get(Some(p)).board_column_cap(), 4);
    settings::reset(&*f.cached, now, SettingScope::Project(p), CAP)
        .await
        .unwrap();
    let all = settings::all_effective(&*f.cached).await.unwrap();
    assert_eq!(all.get(Some(p)).board_column_cap(), 8);
});

store_matrix!(
    a_write_that_bypasses_the_cache_is_seen_within_the_ttl,
    |store: Arc<dyn Store>| async move {
        let f = fixture(store);
        let p = project(&*f.raw, "github.com/acme/a").await;
        assert_eq!(cap(&*f.cached, Some(p)).await, 12);
        let _ = settings::all_effective(&*f.cached).await.unwrap();
        settings::set(&*f.raw, f.clock.now(), SettingScope::User, CAP, &json!(7))
            .await
            .unwrap();
        // Still the cached read, until the TTL runs out.
        f.clock.advance(SETTINGS_TTL - Duration::seconds(1));
        assert_eq!(cap(&*f.cached, Some(p)).await, 12);
        f.clock.advance(Duration::seconds(1));
        assert_eq!(cap(&*f.cached, Some(p)).await, 7);
        let all = settings::all_effective(&*f.cached).await.unwrap();
        assert_eq!(all.get(Some(p)).board_column_cap(), 7);
    }
);

store_matrix!(projects_and_the_owner_are_cached_apart, |store: Arc<
    dyn Store,
>| async move {
    let f = fixture(store);
    let a = project(&*f.raw, "github.com/acme/a").await;
    let b = project(&*f.raw, "github.com/acme/b").await;
    let now = f.clock.now();
    settings::set(&*f.cached, now, SettingScope::Project(a), CAP, &json!(13))
        .await
        .unwrap();
    for _ in 0..2 {
        assert_eq!(cap(&*f.cached, Some(a)).await, 13);
        assert_eq!(cap(&*f.cached, Some(b)).await, 12);
        assert_eq!(cap(&*f.cached, None).await, 12);
    }
    settings::set(&*f.cached, now, SettingScope::Project(b), CAP, &json!(9))
        .await
        .unwrap();
    assert_eq!(cap(&*f.cached, Some(a)).await, 13);
    assert_eq!(cap(&*f.cached, Some(b)).await, 9);
    assert_eq!(cap(&*f.cached, None).await, 12);
});

store_matrix!(
    settings_reads_reach_the_database_once_per_ttl,
    |store: Arc<dyn Store>| async move {
        let f = fixture(store);
        let p = project(&*f.raw, "github.com/acme/a").await;
        for _ in 0..10 {
            cap(&*f.cached, Some(p)).await;
        }
        // The owner's rows and the project's: two reads for ten resolutions.
        assert_eq!(f.counted.calls("list_settings"), 2);
        settings::set(
            &*f.cached,
            f.clock.now(),
            SettingScope::User,
            CAP,
            &json!(8),
        )
        .await
        .unwrap();
        for _ in 0..10 {
            cap(&*f.cached, Some(p)).await;
        }
        assert_eq!(f.counted.calls("list_settings"), 4);
        f.clock.advance(SETTINGS_TTL);
        for _ in 0..10 {
            cap(&*f.cached, Some(p)).await;
        }
        assert_eq!(f.counted.calls("list_settings"), 6);
    }
);

store_matrix!(
    settings_changed_on_the_bus_clears_the_cache,
    |store: Arc<dyn Store>| async move {
        let f = fixture(store);
        let bus = EventBus::new(f.raw.clone(), f.clock.clone());
        let shutdown = Shutdown::new();
        let sub = settings::spawn_cache_subscriber(f.cache.clone(), &bus, shutdown.clone());
        assert_eq!(cap(&*f.cached, None).await, 12);
        // Another replica's write, then its event (as a relay would deliver it).
        settings::set(&*f.raw, f.clock.now(), SettingScope::User, CAP, &json!(6))
            .await
            .unwrap();
        assert_eq!(cap(&*f.cached, None).await, 12);
        bus.publish(Event::settings_changed(SettingScope::User, CAP))
            .await
            .unwrap();
        let mut seen = 0;
        for _ in 0..200 {
            seen = cap(&*f.cached, None).await;
            if seen == 6 {
                break;
            }
            tokio::time::sleep(StdDuration::from_millis(10)).await;
        }
        assert_eq!(seen, 6);
        shutdown.trigger();
        sub.await.unwrap();
    }
);

store_matrix!(
    account_limits_are_cached_per_host_and_cleared_on_record,
    |store: Arc<dyn Store>| async move {
        let f = fixture(store);
        let mac = resolve(&*f.raw, "github.com/acme/a", "mac").await;
        let studio = resolve(&*f.raw, "github.com/acme/a", "studio").await;
        assert!(
            f.cached
                .account_limits(Some("mac"))
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            f.cached
                .account_limits(Some("studio"))
                .await
                .unwrap()
                .is_empty()
        );
        // Recorded here: cleared, so read back at once.
        f.cached
            .record_account_limits(&report(&mac, T0, 10.0))
            .await
            .unwrap();
        let rows = f.cached.account_limits(Some("mac")).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].window.used_percent, 10.0);
        assert!(
            f.cached
                .account_limits(Some("studio"))
                .await
                .unwrap()
                .is_empty()
        );
        let reads = f.counted.calls("account_limits");
        f.cached.account_limits(Some("mac")).await.unwrap();
        assert_eq!(f.counted.calls("account_limits"), reads);
        // Every host's rows (the metrics scrape) are never cached.
        f.cached.account_limits(None).await.unwrap();
        assert_eq!(f.counted.calls("account_limits"), reads + 1);

        // Recorded elsewhere: seen once the TTL runs out.
        f.raw
            .record_account_limits(&report(&studio, T0, 30.0))
            .await
            .unwrap();
        f.clock.advance(LIMITS_TTL - Duration::seconds(1));
        assert!(
            f.cached
                .account_limits(Some("studio"))
                .await
                .unwrap()
                .is_empty()
        );
        f.clock.advance(Duration::seconds(1));
        assert_eq!(
            f.cached.account_limits(Some("studio")).await.unwrap().len(),
            1
        );
    }
);
