//! Leadership is exposed on the metrics endpoint, including when no worker runs.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, SystemClock, TestClock};
use axle::config::ServerConfig;
use axle::http::{AppState, metrics_router};
use axle::store::Store;
use axle::version::{MIN_CLIENT, VERSION};
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn state(store: Arc<dyn Store>, url: &str, role: Option<&str>) -> AppState {
    state_with_clock(store, url, role, Arc::new(SystemClock))
}

fn state_with_clock(
    store: Arc<dyn Store>,
    url: &str,
    role: Option<&str>,
    clock: Arc<dyn Clock>,
) -> AppState {
    let config = ServerConfig::from_lookup(|key| match key {
        "DATABASE_URL" => Some(url.into()),
        "AXL_ROLE" => role.map(str::to_owned),
        "AXL_GITHUB_TOKEN" => Some("test".into()),
        _ => None,
    })
    .unwrap();
    AppState::new(store, clock, config).with_timing(common::fast_lease())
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

#[tokio::test]
async fn sqlite_leadership_survives_background_task_shutdown() {
    let (store, _file) = common::sqlite_store().await;
    let local = state(store, "sqlite::memory:", None);
    let leader = local.spawn_leader_tasks();

    local.shutdown.trigger();
    tokio::time::timeout(std::time::Duration::from_secs(5), leader)
        .await
        .expect("background tasks stop")
        .unwrap();

    assert!(local.leader.is_leader());
    assert!(
        scrape(&local)
            .await
            .lines()
            .any(|line| line == "axl_leader 1")
    );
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
        if matches!(path, "/healthz" | "/readyz") {
            assert_eq!(
                response
                    .headers()
                    .get(axle::version::SERVER_VERSION_HEADER)
                    .unwrap(),
                VERSION,
                "{path} server version"
            );
            assert_eq!(
                response
                    .headers()
                    .get(axle::version::MIN_CLIENT_HEADER)
                    .unwrap(),
                MIN_CLIENT,
                "{path} minimum client"
            );
        }
    }
}

/// The lease timing: a fresh start leads in about five seconds, a live leader renews well
/// inside its window, and a takeover waits that whole window out.
#[test]
fn lease_timing_keeps_startup_fast_and_takeover_safe() {
    use axle::service::leader::{
        FAILOVER_MAX, LEADER_WINDOW, LEASE_IO_TIMEOUT, POLL_EVERY, STARTUP_GRACE, TAKEOVER_GRACE,
    };
    use std::time::Duration;

    assert_eq!(POLL_EVERY, Duration::from_secs(10));
    assert_eq!(
        60 / POLL_EVERY.as_secs(),
        6,
        "lease queries per minute per replica"
    );
    assert_eq!(STARTUP_GRACE, Duration::from_secs(5));
    // A live leader's next probe is due one poll after the last and must answer within
    // the I/O timeout, so it renews before its window closes.
    assert_eq!(LEADER_WINDOW, POLL_EVERY + LEASE_IO_TIMEOUT);
    assert!(TAKEOVER_GRACE > LEADER_WINDOW);
    assert_eq!(FAILOVER_MAX, POLL_EVERY + TAKEOVER_GRACE);
    assert_eq!(FAILOVER_MAX, Duration::from_secs(23));
}

/// A replica that wins the lock on its first attempt reads the leader heartbeat: a fresh one
/// means the previous leader may still be running, so it waits out that leader's window;
/// none, or a stale one, starts after the startup grace.
#[test]
fn first_lock_waits_out_a_fresh_heartbeat() {
    use axle::service::leader::{LEADER_WINDOW, STARTUP_GRACE, startup_grace};
    use std::time::Duration;
    use time::macros::datetime;

    let clock = TestClock::new(datetime!(2026-12-14 4:00 UTC));
    let now = clock.now();
    let secs = time::Duration::seconds;

    assert_eq!(startup_grace(None, now), STARTUP_GRACE);
    // Beat 3 s ago: the old leader may run 9 s more.
    assert_eq!(
        startup_grace(Some(now - secs(3)), now),
        Duration::from_secs(9)
    );
    assert_eq!(startup_grace(Some(now), now), LEADER_WINDOW);
    // Never less than the startup grace, even near the window's end.
    assert_eq!(startup_grace(Some(now - secs(10)), now), STARTUP_GRACE);
    // Stale: the old leader's window has closed.
    assert_eq!(startup_grace(Some(now - secs(12)), now), STARTUP_GRACE);
    assert_eq!(startup_grace(Some(now - secs(600)), now), STARTUP_GRACE);
    // Stamped ahead of this clock (skew): the whole window.
    assert_eq!(startup_grace(Some(now + secs(30)), now), LEADER_WINDOW);
    clock.advance(secs(1));
    assert_eq!(
        startup_grace(Some(now - secs(3)), clock.now()),
        Duration::from_secs(8)
    );
}

/// The old leader stamps its heartbeat while the contender's lock attempt is in transit: the
/// contender sends at t=0, the old leader stamps at t=1 and its session ends, and the attempt
/// answers at t=1.5. Work must not start before the old leader's window closes at t=13, so
/// the deadline counts from the acquisition, not from the send.
#[test]
fn a_heartbeat_stamped_during_the_lock_attempt_is_waited_out() {
    use axle::service::leader::{LEADER_WINDOW, STARTUP_GRACE, startup_deadline, startup_grace};
    use std::time::Duration;
    use time::macros::datetime;
    use tokio::time::Instant;

    let clock = TestClock::new(datetime!(2026-12-14 4:00 UTC));
    let millis = time::Duration::milliseconds;
    let sent_wall = clock.now();
    let sent = Instant::now();
    clock.advance(millis(1000));
    let old_beat_at = clock.now();
    clock.advance(millis(500));
    let acquired_wall = clock.now();
    let acquired_at = sent + Duration::from_millis(1500);
    let window_end = old_beat_at + LEADER_WINDOW;

    let start_at = startup_deadline(Some(old_beat_at), acquired_wall, acquired_at);
    assert_eq!(start_at - acquired_at, Duration::from_millis(11_500));
    assert_eq!(acquired_wall + (start_at - acquired_at), window_end);
    // Anchored at the send, the stamp looks future-dated and work would start at t=12,
    // a second before the old leader's window closes.
    let from_send = sent + startup_grace(Some(old_beat_at), sent_wall);
    assert!(sent_wall + (from_send - sent) < window_end);

    // No heartbeat, or a stale one: the startup grace from acquisition.
    assert_eq!(
        startup_deadline(None, acquired_wall, acquired_at),
        acquired_at + STARTUP_GRACE
    );
    assert_eq!(
        startup_deadline(
            Some(acquired_wall - millis(60_000)),
            acquired_wall,
            acquired_at
        ),
        acquired_at + STARTUP_GRACE
    );
    // Stamped after the acquisition (skew): the whole window from acquisition.
    assert_eq!(
        startup_deadline(
            Some(acquired_wall + millis(30_000)),
            acquired_wall,
            acquired_at
        ),
        acquired_at + LEADER_WINDOW
    );
}

#[cfg(feature = "pg-tests")]
mod postgres {
    use super::*;

    use std::future::Future;
    use std::time::Duration;

    use axle::config::Backend;
    use axle::metrics::TickLoop;
    use tokio::time::Instant;

    // The replicas here run `common::FAST_LEASE`, so the waits are seconds, not tens of them.
    const LEASE: axle::service::leader::LeaseTiming = common::FAST_LEASE;
    const POLL_EVERY: Duration = LEASE.poll_every;
    const STARTUP_GRACE: Duration = LEASE.startup_grace;
    const LEADER_WINDOW: Duration = LEASE.leader_window();

    const LOCK_CLASS: i64 = 0x4158_4c4c;
    const WAKE_TICK: &str = "axl_tick_seconds_count{loop=\"wake\"} ";

    async fn wait_until(within: Duration, ready: impl Fn() -> bool) {
        tokio::time::timeout(within, async {
            while !ready() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("leadership or initial background work took too long");
    }

    async fn wait_for_background_work(replica: &AppState) {
        wait_until(Duration::from_secs(10), || {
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

    /// Boots one replica on a fresh schema whose leader heartbeat was written `age` before the
    /// test clock's time, and returns how long it took to lead, the replica and its task.
    async fn boot_after_heartbeat(
        store: Arc<dyn Store>,
        url: &str,
        clock: Arc<TestClock>,
        age: Option<time::Duration>,
    ) -> (Duration, AppState, tokio::task::JoinHandle<()>) {
        if let Some(age) = age {
            store
                .write_leader_heartbeat("old-leader", clock.now() - age)
                .await
                .unwrap();
        }
        let replica = state_with_clock(store, url, None, clock);
        let booted = Instant::now();
        let task = replica.spawn_leader_tasks();
        wait_until(LEADER_WINDOW + Duration::from_secs(4), || {
            replica.leader.is_leader()
        })
        .await;
        (booted.elapsed(), replica, task)
    }

    fn url_of(schema: &common::pg::TestSchema) -> String {
        let Backend::Postgres(urls) = schema.backend() else {
            unreachable!();
        };
        urls.url
    }

    #[tokio::test]
    async fn a_fresh_heartbeat_delays_the_first_start_and_the_leader_keeps_it_fresh() {
        let (store, schema) = common::pg_store().await;
        let url = url_of(&schema);
        let outcome = common::catch_body(async move {
            let clock = Arc::new(TestClock::new(time::macros::datetime!(2026-12-14 4:00 UTC)));
            // The old leader confirmed its session 1 s ago: it may run the rest of its
            // window, longer than the startup grace.
            let (started, replica, task) = boot_after_heartbeat(
                store.clone(),
                &url,
                clock.clone(),
                Some(time::Duration::seconds(1)),
            )
            .await;
            let wait = LEADER_WINDOW - Duration::from_secs(1);
            assert!(wait > STARTUP_GRACE);
            assert!(
                started >= wait && started < wait + Duration::from_secs(3),
                "led after {started:?}"
            );

            // Stamped at acquisition, before work started, as this replica.
            let beat = store.leader_heartbeat().await.unwrap().unwrap();
            assert_eq!(beat.holder, replica.leader.holder());
            assert_eq!(beat.beat_at, clock.now());

            // Each session probe stamps it again while this replica leads.
            clock.advance(time::Duration::seconds(30));
            let probed = clock.now();
            tokio::time::timeout(POLL_EVERY + Duration::from_secs(3), async {
                loop {
                    let beat = store.leader_heartbeat().await.unwrap().unwrap();
                    if beat.beat_at == probed {
                        assert_eq!(beat.holder, replica.leader.holder());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("the leader's probe wrote the heartbeat");
            assert!(replica.leader.is_leader());
            stop(&replica, task).await;
        })
        .await;
        schema.drop().await;
        common::resume(outcome);
    }

    #[tokio::test]
    async fn a_stale_heartbeat_starts_after_the_startup_grace() {
        let (store, schema) = common::pg_store().await;
        let url = url_of(&schema);
        let outcome = common::catch_body(async move {
            let clock = Arc::new(TestClock::new(time::macros::datetime!(2026-12-14 4:00 UTC)));
            // The old leader's window closed long ago.
            let (started, replica, task) = boot_after_heartbeat(
                store.clone(),
                &url,
                clock,
                Some(time::Duration::seconds(60)),
            )
            .await;
            assert!(
                started >= STARTUP_GRACE && started < STARTUP_GRACE + Duration::from_secs(3),
                "led after {started:?}"
            );

            stop(&replica, task).await;
        })
        .await;
        schema.drop().await;
        common::resume(outcome);
    }

    #[tokio::test]
    async fn a_term_never_starts_without_its_heartbeat_stored() {
        let (store, schema) = common::pg_store().await;
        let Backend::Postgres(urls) = schema.backend_as(common::APP_ROLE) else {
            unreachable!();
        };
        let admin = schema.admin_pool().await;
        // The replica can read the heartbeat but not stamp it on its lock session.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "REVOKE INSERT, UPDATE ON leader_heartbeat FROM {}",
            common::APP_ROLE
        )))
        .execute(&admin)
        .await
        .unwrap();
        let outcome = common::catch_body(async move {
            let clock = Arc::new(TestClock::new(time::macros::datetime!(2026-12-14 4:00 UTC)));
            let replica = state_with_clock(store.clone(), &urls.url, None, clock);
            let task = replica.spawn_leader_tasks();
            tokio::time::sleep(STARTUP_GRACE + Duration::from_secs(3)).await;
            assert!(replica.leader.queries() >= 1, "the replica tried the lock");
            assert!(
                !replica.leader.is_leader(),
                "led without a stored heartbeat"
            );
            assert_eq!(store.leader_heartbeat().await.unwrap(), None);
            stop(&replica, task).await;
        })
        .await;
        admin.close().await;
        schema.drop().await;
        common::resume(outcome);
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
    async fn two_replicas_share_the_resolved_schema_lock_and_drain_on_failover() {
        // A quicker poll than `FAST_LEASE`: this test waits out a whole window, a takeover
        // and a handback. The lease query timeout is not shortened, so every window still
        // covers one slow round trip.
        const LEASE: axle::service::leader::LeaseTiming = axle::service::leader::LeaseTiming {
            poll_every: Duration::from_millis(500),
            startup_grace: Duration::from_millis(500),
        };
        const STARTUP_GRACE: Duration = LEASE.startup_grace;
        const LEADER_WINDOW: Duration = LEASE.leader_window();
        const TAKEOVER_GRACE: Duration = LEASE.takeover_grace();
        const FAILOVER_MAX: Duration = LEASE.failover_max();
        const POLL_EVERY: Duration = LEASE.poll_every;
        let timing = axle::http::Timing {
            lease: LEASE,
            ..common::fast_lease()
        };
        let (store, schema) = common::pg_store_fresh().await;
        let prefix = common::pg_bare_schema().await;
        let admin = schema.admin_pool().await;
        let role = common::APP_ROLE;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT USAGE ON SCHEMA {} TO {role}",
            prefix.name()
        )))
        .execute(&admin)
        .await
        .unwrap();

        let Backend::Postgres(mut alternate) = schema.backend_as(role) else {
            unreachable!();
        };
        let url = alternate.url;
        let application_name = prefix.name().to_owned();
        alternate.url = prefix.url_with(&format!(
            "%2C{}%20-c%20role%3D{role}&application_name={application_name}",
            schema.name()
        ));
        let alternate_url = alternate.url.clone();
        let alternate = Backend::Postgres(alternate);
        let schema_name = schema.name().to_owned();

        let outcome = common::catch_body(async move {
            let alternate_pool = sqlx::PgPool::connect(&alternate_url).await.unwrap();
            let (default_schema, scopes_schema): (String, String) = sqlx::query_as(
                "SELECT current_schema()::text, pg_class.relnamespace::regnamespace::text
                   FROM pg_catalog.pg_class
                  WHERE oid = 'scopes'::regclass",
            )
            .fetch_one(&alternate_pool)
            .await
            .unwrap();
            assert_eq!(default_schema, application_name);
            assert_eq!(scopes_schema, schema_name);
            alternate_pool.close().await;

            let old_store = common::pausing_store::PausingStore::new(store);
            let standby_store = common::pausing_store::PausingStore::new(
                axle::store::open_store(&alternate).await.unwrap(),
            );
            let first = state(old_store.clone(), &url, None).with_timing(timing);
            let second =
                state(standby_store.clone(), &alternate_url, Some("worker")).with_timing(timing);
            // A Postgres wake tick starts with its idle check.
            let mut paused_tick = old_store.pause_at("wake_tick_due");
            let booted = Instant::now();
            let first_task = first.spawn_leader_tasks();
            tokio::time::timeout(Duration::from_secs(12), paused_tick.reached())
                .await
                .expect("the leader started a wake tick");
            assert!(first.leader.is_leader());
            // A fresh start finds the lock free and waits only the startup grace.
            let started = booted.elapsed();
            assert!(
                started >= STARTUP_GRACE && started < STARTUP_GRACE + Duration::from_secs(4),
                "a fresh start led after {started:?}"
            );
            assert!(!has_sample(&first.metrics.encode(), WAKE_TICK));
            assert!(
                scrape(&first)
                    .await
                    .lines()
                    .any(|line| line == "axl_leader 1")
            );

            let second_task = second.spawn_leader_tasks();
            let standby_pid = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let pid: Option<i32> = sqlx::query_scalar(
                        "SELECT pid
                           FROM pg_stat_activity
                          WHERE application_name = $1 AND state = 'idle'
                            AND query LIKE '%pg_try_advisory_lock%'",
                    )
                    .bind(&application_name)
                    .fetch_optional(&admin)
                    .await
                    .unwrap();
                    if let Some(pid) = pid {
                        break pid;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the standby tried to acquire the lock");

            let holders: Vec<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_locks
                  WHERE locktype = 'advisory' AND objsubid = 1 AND classid::bigint = $1
                    AND objid IN (SELECT oid FROM pg_namespace WHERE nspname IN ($2, $3))",
            )
            .bind(LOCK_CLASS)
            .bind(&schema_name)
            .bind(&application_name)
            .fetch_all(&admin)
            .await
            .unwrap();
            assert_eq!(holders.len(), 1, "divergent search paths share one lease");
            let first_pid = holders[0];
            assert_ne!(first_pid, standby_pid);

            // A live leader keeps its lease across polls: it outlives its whole window,
            // probing at least once, while the standby keeps trying.
            let probes = first.leader.queries();
            let tries = second.leader.queries();
            tokio::time::sleep(LEADER_WINDOW + Duration::from_secs(1)).await;
            assert!(first.leader.is_leader(), "the live leader kept its term");
            assert!(!second.leader.is_leader());
            assert!(
                first.leader.queries() > probes,
                "the leader probed its session"
            );
            assert!(
                second.leader.queries() > tries,
                "the standby polled the lock"
            );
            let still: Vec<i32> = sqlx::query_scalar(
                "SELECT pid FROM pg_locks
                  WHERE locktype = 'advisory' AND objsubid = 1 AND classid::bigint = $1",
            )
            .bind(LOCK_CLASS)
            .fetch_all(&admin)
            .await
            .unwrap();
            assert!(still.contains(&first_pid) && !still.contains(&standby_pid));
            let samples = scrape(&second).await;
            assert_follower(&samples);
            // The outbox relay runs on every replica; every other loop only on the leader.
            for kind in TickLoop::ALL
                .into_iter()
                .filter(|k| *k != TickLoop::OutboxRelay)
            {
                assert!(!has_sample(
                    &samples,
                    &format!("axl_tick_seconds_count{{loop=\"{}\"}}", kind.as_str())
                ));
            }
            assert!(!has_sample(
                &samples,
                "axl_store_query_seconds_count{method=\"metrics_counts\"}"
            ));
            assert!(!has_sample(
                &samples,
                "axl_store_query_seconds_count{method=\"prune_"
            ));

            // The lock-owning connection dies while both applications and the old wake
            // tick are still running.
            let terminated: bool = sqlx::query_scalar("SELECT pg_terminate_backend($1, 1000)")
                .bind(first_pid)
                .fetch_one(&admin)
                .await
                .unwrap();
            assert!(terminated);
            let failed = Instant::now();
            tokio::time::timeout(POLL_EVERY + Duration::from_secs(3), async {
                loop {
                    let acquired: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks
                          WHERE pid = $1 AND locktype = 'advisory'
                            AND objsubid = 1 AND classid::bigint = $2)",
                    )
                    .bind(standby_pid)
                    .bind(LOCK_CLASS)
                    .fetch_one(&admin)
                    .await
                    .unwrap();
                    if acquired {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the standby acquired the lock");
            // Observing the advisory lock can precede delivery of the SQL result, so
            // allow the standby to receive it before checking that work stays gated.
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!second.leader.is_leader());
            assert_eq!(standby_store.calls("wake_tick_due"), 0);

            wait_until(FAILOVER_MAX + Duration::from_secs(5), || {
                assert!(!(first.leader.is_leader() && second.leader.is_leader()));
                if standby_store.calls("wake_tick_due") > 0 {
                    assert!(!first.leader.is_leader());
                    assert!(
                        has_sample(&first.metrics.encode(), WAKE_TICK),
                        "the old tick was dropped"
                    );
                }
                second.leader.is_leader() && standby_store.calls("wake_tick_due") > 0
            })
            .await;
            // The standby waited out the old leader's whole window after taking the lock.
            let failover = failed.elapsed();
            assert!(
                failover >= TAKEOVER_GRACE && failover < FAILOVER_MAX + Duration::from_secs(3),
                "failover took {failover:?}"
            );
            drop(paused_tick);
            assert_follower(&scrape(&first).await);
            wait_for_background_work(&second).await;
            let samples = scrape(&second).await;
            assert!(samples.lines().any(|line| line == "axl_leader 1"));
            assert!(has_sample(&samples, "axl_sessions_live "));
            assert!(has_sample(&samples, "axl_table_rows{"));

            // A graceful stop also hands the same lease back to the healthy contender.
            stop(&second, second_task).await;
            assert_follower(&scrape(&second).await);
            wait_until(FAILOVER_MAX + Duration::from_secs(5), || {
                first.leader.is_leader()
            })
            .await;
            stop(&first, first_task).await;
            admin.close().await;
        })
        .await;
        tokio::join!(prefix.drop(), schema.drop());
        common::resume(outcome);
    }
}

/// `/readyz` stays plain `ok` for probes; asked for JSON it names the role, and where
/// background work runs, whether this process leads.
#[tokio::test]
async fn readiness_names_the_role_and_the_lease_when_asked_for_json() {
    let (store, _file) = common::sqlite_store().await;
    for (role, name, leader) in [
        (None, "all", Some(true)),
        (Some("api"), "web", None),
        (Some("web"), "web", None),
        (Some("worker"), "worker", Some(true)),
    ] {
        let router = axle::http::router(state(store.clone(), "sqlite::memory:", role));
        let plain = router
            .clone()
            .oneshot(Request::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(plain.status(), axum::http::StatusCode::OK);
        let body = plain.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"ok", "{name}: the probe body is unchanged");

        let json = router
            .oneshot(
                Request::get("/readyz")
                    .header("accept", "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(json.status(), axum::http::StatusCode::OK);
        let body = json.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["status"], "ok", "{name}");
        assert_eq!(body["role"], name);
        assert_eq!(body["version"], VERSION);
        assert_eq!(
            body.get("leader").and_then(|l| l.as_bool()),
            leader,
            "{name}"
        );
    }
}

/// A supervised web process whose worker has not reported an address yet (starting, or
/// failing to bind) says the worker is unreachable, and its metrics keep `role="web"`;
/// an unsupervised web process says nothing of a worker and labels nothing.
#[tokio::test]
async fn a_supervised_web_without_a_worker_address_reports_it_unreachable() {
    let (store, _file) = common::sqlite_store().await;
    let with = |supervised: bool| {
        let config = ServerConfig::from_lookup(|key| match key {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_ROLE" => Some("web".into()),
            "AXL_SUPERVISED" => supervised.then(|| "1".into()),
            _ => None,
        })
        .unwrap();
        AppState::new(store.clone(), Arc::new(SystemClock), config)
    };
    let readiness = |state: AppState| async move {
        let res = axle::http::router(state)
            .oneshot(
                Request::get("/readyz")
                    .header("accept", "application/json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()
    };
    let supervised = readiness(with(true)).await;
    assert_eq!(
        supervised["worker"]["status"], "unreachable",
        "{supervised}"
    );
    let alone = readiness(with(false)).await;
    assert!(alone.get("worker").is_none(), "{alone}");

    let metrics = scrape(&with(true)).await;
    assert!(metrics.contains("role=\"web\""), "{metrics}");
    assert!(!scrape(&with(false)).await.contains("role=\""));
}
