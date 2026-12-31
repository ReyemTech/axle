//! The settings and `account_limits` cache (`store::cache`) behind `AppState`'s store, in
//! both stores: a write in this process is read back at once, one that bypasses it is seen
//! within the TTL, scopes stay apart, and the database is read once per TTL.

use crate::common;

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
        account_name: None,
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

store_matrix!(
    identity_rows_are_read_once_and_a_rename_here_is_seen_at_once,
    |store: Arc<dyn Store>| async move {
        let f = fixture(store);
        let me = resolve(&*f.cached, "github.com/acme/a", "mac").await;
        let p = me.project.clone().unwrap();
        let reached = |m: &str| f.counted.calls(m);
        let (projects, agents, aliases, sessions) = (
            reached("upsert_project"),
            reached("upsert_agent"),
            reached("host_alias"),
            reached("create_session"),
        );
        // The same caller again: only its machine alias and its session are read (neither
        // is ever cached).
        let again = IdentityService::resolve(
            &*f.cached,
            &*f.clock,
            IdentityInput {
                project_key: Some("github.com/acme/a".into()),
                host: "mac".into(),
                harness: "codex".into(),
                session: me.session.id,
                token: me.session.token_id,
                folder: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(again, me);
        assert_eq!(reached("upsert_project"), projects);
        assert_eq!(reached("upsert_agent"), agents);
        assert_eq!(reached("host_alias"), aliases + 1);
        assert_eq!(reached("create_session"), sessions + 1);

        // Reads by id are served once.
        for _ in 0..3 {
            assert_eq!(f.cached.get_project(p.id).await.unwrap().unwrap(), p);
            assert_eq!(
                f.cached.get_agent(me.agent.id).await.unwrap().unwrap(),
                me.agent
            );
        }
        assert_eq!(reached("get_project"), 1);
        assert_eq!(reached("get_agent"), 1);

        // A rename through the cached store is read back at once, everywhere.
        f.cached.rename_project(p.id, "Acme A").await.unwrap();
        assert_eq!(
            f.cached
                .get_project(p.id)
                .await
                .unwrap()
                .unwrap()
                .display_name,
            "Acme A"
        );
        assert_eq!(
            f.cached
                .get_project_by_key("github.com/acme/a")
                .await
                .unwrap()
                .unwrap()
                .display_name,
            "Acme A"
        );
        let listed = f.cached.list_projects().await.unwrap();
        assert_eq!(listed[0].display_name, "Acme A");
    }
);

store_matrix!(
    a_new_project_joins_the_cached_list_and_a_bypassing_rename_waits_for_the_ttl,
    |store: Arc<dyn Store>| async move {
        let f = fixture(store);
        let a = project(&*f.cached, "github.com/acme/a").await;
        assert_eq!(f.cached.list_projects().await.unwrap().len(), 1);
        // Created through the cached store: the list is read again.
        project(&*f.cached, "github.com/acme/b").await;
        assert_eq!(f.cached.list_projects().await.unwrap().len(), 2);
        // A project unknown to the cache is never remembered as missing.
        assert!(
            f.cached
                .get_project_by_key("github.com/acme/c")
                .await
                .unwrap()
                .is_none()
        );
        project(&*f.raw, "github.com/acme/c").await;
        assert!(
            f.cached
                .get_project_by_key("github.com/acme/c")
                .await
                .unwrap()
                .is_some()
        );

        // A rename that bypasses the cache (another process) shows within the TTL.
        let name = f.cached.get_project(a).await.unwrap().unwrap().display_name;
        f.raw.rename_project(a, "Renamed").await.unwrap();
        f.clock
            .advance(axle::store::cache::IDENTITY_TTL - Duration::seconds(1));
        assert_eq!(
            f.cached.get_project(a).await.unwrap().unwrap().display_name,
            name
        );
        f.clock.advance(Duration::seconds(1));
        assert_eq!(
            f.cached.get_project(a).await.unwrap().unwrap().display_name,
            "Renamed"
        );
    }
);

store_matrix!(
    host_aliases_follow_a_rename_here_and_server_settings_a_write_here,
    |store: Arc<dyn Store>| async move {
        let f = fixture(store);
        let me = resolve(&*f.cached, "github.com/acme/a", "mac").await;
        assert_eq!(
            f.cached
                .host_alias(me.session.token_id, "mac")
                .await
                .unwrap(),
            None
        );
        // Renaming the machine adds an alias from its old name: seen at once.
        f.cached
            .rename_host(me.session.token_id, "studio", f.clock.now())
            .await
            .unwrap();
        assert_eq!(
            f.cached
                .host_alias(me.session.token_id, "mac")
                .await
                .unwrap()
                .as_deref(),
            Some("studio")
        );
        // The agent moved with it.
        assert_eq!(
            f.cached.get_agent(me.agent.id).await.unwrap().unwrap().host,
            "studio"
        );

        let before = f.cached.server_settings().await.unwrap();
        assert!(!before.wake_paused);
        let paused = axle::domain::ServerSettings {
            wake_paused: true,
            ..before
        };
        f.cached
            .put_server_settings(&paused, f.clock.now())
            .await
            .unwrap();
        assert!(f.cached.server_settings().await.unwrap().wake_paused);
        assert_eq!(f.counted.calls("server_settings"), 2);
        assert!(f.cached.server_settings().await.unwrap().wake_paused);
        assert_eq!(f.counted.calls("server_settings"), 2);
    }
);

store_matrix!(
    a_merge_by_another_process_does_not_strand_a_cached_caller,
    |store: Arc<dyn Store>| async move {
        let f = fixture(store);
        let git = resolve(&*f.cached, "github.com/acme/web", "mac").await;
        let input = |session: SessionId, token| IdentityInput {
            project_key: Some("local/mac/web".into()),
            folder: Some("0123456789abcdef".into()),
            host: "mac".into(),
            harness: "codex".into(),
            session,
            token,
        };
        let token = common::token(&*f.raw).await;
        let local = IdentityService::resolve(&*f.cached, &*f.clock, input(SessionId::new(), token))
            .await
            .unwrap();
        let local_project = local.project.clone().unwrap().id;
        assert_ne!(local.agent.id, git.agent.id);
        // A page labelled the agent: its row is cached by id too.
        f.cached.get_agent(local.agent.id).await.unwrap();
        // Another process merges the local project into the git one: this process's cache
        // still holds the local project and agent.
        f.raw
            .note_adoption(local_project, "github.com/acme/web")
            .await
            .unwrap();
        f.raw
            .adopt_project(local_project, "web", f.clock.now())
            .await
            .unwrap();
        // The session moved to the surviving agent; the caller resolves to it, not to an
        // error from the stale cached agent.
        let again = IdentityService::resolve(&*f.cached, &*f.clock, input(local.session.id, token))
            .await
            .unwrap();
        assert_eq!(again.agent.id, git.agent.id);
        assert_eq!(again.project.unwrap().id, git.project.unwrap().id);
    }
);
