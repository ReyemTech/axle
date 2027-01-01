//! Store calls per bridge heartbeat (`POST /v1/heartbeat`), by mode.
//!
//! Every Postgres store call is its own transaction (BEGIN with the scope, the query, then
//! COMMIT or ROLLBACK), so each costs about three round trips. A bridge beats every 30 s,
//! and a beat that repeats what the server already has changes nothing, so Postgres mode
//! skips the writes and reads such a beat would only repeat. SQLite mode is unchanged.
//!
//! Both modes run on either store (the mode is the server config's backend), so the SQLite
//! suite pins Postgres mode too. `cargo test --test server heartbeat_calls:: -- --nocapture` prints
//! each mode's calls per method over ten minutes of beats.

use std::collections::BTreeMap;
use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{SessionId, TurnState, WakeChannel};
use axle::http::{AppState, router};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask};
use axle::store::Store;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::Duration;
use time::macros::datetime;
use tower::ServiceExt as _;

const T0: time::OffsetDateTime = datetime!(2026-12-13 9:00 UTC);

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

/// Store methods only background loops call (the outbox relay's poll).
const BACKGROUND: &[&str] = &["relay_outbox_since", "outbox_start_cursor"];

/// `axl_store_query_seconds_count` per method, from the metrics text.
fn calls(state: &AppState) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    for line in state.metrics.encode().lines() {
        let Some(rest) = line.strip_prefix("axl_store_query_seconds_count{method=\"") else {
            continue;
        };
        let Some((method, value)) = rest.split_once("\"} ") else {
            continue;
        };
        if BACKGROUND.contains(&method) {
            continue;
        }
        out.insert(method.to_string(), value.trim().parse().unwrap_or(0));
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

struct Bridge {
    state: AppState,
    clock: Arc<TestClock>,
    token: String,
    me: Resolved,
}

impl Bridge {
    async fn new(store: Arc<dyn Store>, postgres: bool) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let state = AppState::new(store, clock.clone(), config(postgres));
        let (token_id, token) = state.auth.create("mac").await.unwrap();
        let me = IdentityService::resolve(
            &*state.store,
            &*state.clock,
            IdentityInput {
                project_key: Some(format!("github.com/acme/{}", SessionId::new())),
                folder: None,
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: token_id,
            },
        )
        .await
        .unwrap();
        Self {
            state,
            clock,
            token,
            me,
        }
    }

    /// One `POST /v1/heartbeat` with `body` (its `session_id` filled in); the response.
    async fn beat(&self, mut body: Value) -> Value {
        body["session_id"] = json!(self.me.session.id);
        let req = Request::post("/v1/heartbeat")
            .header(header::AUTHORIZATION, format!("Bearer {}", self.token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = router(self.state.clone()).oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap()
    }

    /// The store calls of `n` beats of `body`, 30 s apart.
    async fn beats(&self, n: u32, body: &Value) -> BTreeMap<String, u64> {
        let before = calls(&self.state);
        for _ in 0..n {
            self.clock.advance(Duration::seconds(30));
            self.beat(body.clone()).await;
        }
        delta(&calls(&self.state), &before)
    }

    async fn session(&self) -> axle::domain::Session {
        self.state
            .store
            .get_session(self.me.session.id)
            .await
            .unwrap()
            .unwrap()
    }
}

/// What a Claude Code bridge sends while its session waits for input: the hooks' last turn
/// report (from the turn file, so the same time every beat) and its wake channel.
fn idle_beat() -> Value {
    json!({
        "turn_state": "idle",
        "turn_state_at": "2026-12-13T08:59:00Z",
        "wake_channel": "claude-socket",
    })
}

/// [`idle_beat`] from a bridge running in a herdr pane.
fn idle_beat_in_pane() -> Value {
    let mut b = idle_beat();
    b["driver"] = json!({ "driver": "herdr", "pane_id": "w1:p3" });
    b["driver_usable"] = json!(true);
    b
}

/// Ten minutes of beats.
const BEATS: u32 = 20;

fn total(m: &BTreeMap<String, u64>) -> u64 {
    m.values().sum()
}

fn report(label: &str, m: &BTreeMap<String, u64>) {
    let per_beat = total(m) as f64 / f64::from(BEATS);
    println!(
        "HEARTBEAT {label:<28} {:>3} calls / {BEATS} beats = {per_beat:.2} per beat  {m:?}",
        total(m)
    );
}

/// [`idle_beat`] from a current bridge, which reads no summary back.
fn lean(mut b: Value) -> Value {
    b["summary"] = json!(false);
    b
}

fn counts(pairs: &[(&str, u64)]) -> BTreeMap<String, u64> {
    pairs.iter().map(|(k, n)| (k.to_string(), *n)).collect()
}

// SQLite mode is unchanged: every beat resolves the caller, writes its report and runs the
// routing an idle report triggers, then reads the summary. Postgres mode writes presence
// every other beat and skips an unchanged report; a bridge that reads no summary costs the
// token check, the session row, and the presence and lease checks when due.
#[tokio::test]
async fn live_workspace_renews_until_cap() {
    let store = Arc::new(
        axle::store::sqlite::SqliteStore::from_pool(crate::common::sqlite_pool().await)
            .await
            .unwrap(),
    );
    let bridge = Bridge::new(store, false).await;
    let task = bridge
        .state
        .tasks
        .create(
            Caller::Human,
            NewTask {
                project_id: bridge.me.project.as_ref().unwrap().id,
                title: "live workspace lease test".into(),
                ..NewTask::default()
            },
        )
        .await
        .unwrap();
    bridge.state.tasks.claim(&bridge.me, task.id).await.unwrap();

    for _ in 1..=18 {
        bridge.clock.advance(Duration::minutes(10));
        bridge
            .beat(json!({ "summary": false, "workspace_live": true }))
            .await;
    }
    let live = bridge.state.store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(
        live.lease_expires_at,
        Some(T0 + Duration::hours(3) + Duration::minutes(15))
    );
}

store_matrix!(
    heartbeat_calls_by_mode,
    |store: Arc<dyn Store>| async move {
        // Ten minutes of beats from one session; the identity cache (30 s) misses each time.
        let full = |extra: &[(&str, u64)]| {
            let mut c = counts(&[
                ("check_token_scopes", 20),
                // Idle with nothing pending: deferred wakes are not fired, so no routing lock.
                ("get_agent", 20),
                ("get_project", 20),
                ("get_session", 40),
                ("list_queued", 20),
                ("list_tasks", 20),
                ("live_handoff", 20),
                ("pending_wakes", 20),
                ("report_turn_at", 20),
                ("server_settings", 20),
                ("shortest_live_lease", 10),
                ("stamp_token_used", 2),
                ("touch_heartbeat", 20),
                ("unread_count", 20),
            ]);
            c.extend(extra.iter().map(|(k, n)| (k.to_string(), *n)));
            c
        };
        for (label, body, extra) in [
            ("idle", idle_beat(), vec![]),
            (
                "idle, in a pane",
                idle_beat_in_pane(),
                vec![("record_runtime", 20)],
            ),
        ] {
            for body in [body.clone(), lean(body.clone())] {
                let sqlite = Bridge::new(store.clone(), false).await;
                sqlite.beat(body.clone()).await;
                let s = sqlite.beats(BEATS, &body).await;
                report(&format!("sqlite mode, {label}"), &s);
                assert_eq!(
                    s,
                    full(&extra),
                    "SQLite mode is unchanged ({label}, {body})"
                );
            }

            // An older bridge reads the summary: the caller is resolved for it.
            let pg = Bridge::new(store.clone(), true).await;
            pg.beat(body.clone()).await;
            let p = pg.beats(BEATS, &body).await;
            report(&format!("postgres mode, {label}"), &p);
            let mut want = counts(&[
                ("check_token_scopes", 20),
                ("get_agent", 20),
                ("get_project", 20),
                ("get_session", 20),
                ("list_tasks", 20),
                ("shortest_live_lease", 10),
                ("stamp_token_used", 2),
                ("touch_heartbeat", 10),
                ("unread_count", 20),
            ]);
            // The unchanged report is written again every five minutes (REPORT_EVERY): twice
            // in the ten.
            let rewrite = |c: &mut BTreeMap<String, u64>| {
                for (k, n) in [
                    ("report_turn_at", 2),
                    ("live_handoff", 2),
                    ("pending_wakes", 2),
                    ("list_queued", 2),
                    ("server_settings", 2),
                    ("get_session", 2),
                ] {
                    *c.entry(k.to_string()).or_default() += n;
                }
                if !extra.is_empty() {
                    *c.entry("record_runtime".into()).or_default() += 2;
                }
            };
            rewrite(&mut want);
            assert_eq!(p, want, "Postgres mode, summary read ({label})");

            let pg = Bridge::new(store.clone(), true).await;
            let body = lean(body);
            pg.beat(body.clone()).await;
            let p = pg.beats(BEATS, &body).await;
            report(&format!("postgres mode, lean, {label}"), &p);
            let mut want = counts(&[
                ("check_token_scopes", 20),
                ("get_session", 20),
                ("shortest_live_lease", 10),
                ("stamp_token_used", 2),
                ("touch_heartbeat", 10),
            ]);
            rewrite(&mut want);
            assert_eq!(p, want, "Postgres mode, no summary ({label})");
        }
    }
);

// A beat that carries a change is written at once in Postgres mode: a new turn state, a new
// wake channel, a new pane. The row is compared too, so a change another path wrote (a hook's
// turn report) is healed by the next beat, not held back by the in-memory copy.
store_matrix!(
    changed_beat_writes_at_once,
    |store: Arc<dyn Store>| async move {
        let pg = Bridge::new(store, true).await;
        let body = lean(idle_beat_in_pane());
        pg.beat(body.clone()).await;
        assert_eq!(pg.session().await.turn_state, TurnState::Idle);
        let unchanged = pg.beats(1, &body).await;
        assert_eq!(unchanged.get("report_turn_at"), None, "{unchanged:?}");

        let mut busy = body.clone();
        busy["turn_state"] = json!("busy");
        busy["turn_state_at"] = json!("2026-12-13T09:00:40Z");
        let c = pg.beats(1, &busy).await;
        assert_eq!(c.get("report_turn_at"), Some(&1), "{c:?}");
        assert_eq!(pg.session().await.turn_state, TurnState::Busy);

        let mut monitor = busy.clone();
        monitor["wake_channel"] = json!("claude-monitor");
        let c = pg.beats(1, &monitor).await;
        assert_eq!(c.get("report_turn_at"), Some(&1), "{c:?}");
        assert_eq!(pg.session().await.wake_channel, WakeChannel::ClaudeMonitor);

        let mut pane = monitor.clone();
        pane["driver"] = json!({ "driver": "herdr", "pane_id": "w2:p1" });
        let c = pg.beats(1, &pane).await;
        assert_eq!(c.get("record_runtime"), Some(&1), "{c:?}");
        let c = pg.beats(1, &pane).await;
        assert_eq!(c.get("record_runtime"), None, "unchanged again: {c:?}");

        // The same state with a newer report time: the time alone is written (the ordering
        // guard needs it), with no routing.
        let mut later = pane.clone();
        later["turn_state_at"] = json!("2026-12-13T09:03:00Z");
        let c = pg.beats(1, &later).await;
        assert_eq!(c.get("report_turn_at"), Some(&1), "{c:?}");
        assert_eq!(c.get("live_handoff"), None, "no routing: {c:?}");
        assert_eq!(c.get("record_runtime"), None, "{c:?}");
        // An idle report older than that time, delayed, is refused by the guard.
        pg.state
            .store
            .report_turn_at(
                pg.me.session.id,
                Some(TurnState::Idle),
                None,
                Some(datetime!(2026-12-13 9:02 UTC)),
                pg.clock.now(),
            )
            .await
            .unwrap();
        assert_eq!(pg.session().await.turn_state, TurnState::Busy);
        let c = pg.beats(1, &later).await;
        assert_eq!(c.get("report_turn_at"), None, "repeated time: {c:?}");

        // A resume (SessionStart, which may record another pane) makes the next beat full.
        pg.state.throttle.forget(pg.me.session.id);
        let c = pg.beats(1, &later).await;
        assert_eq!(c.get("record_runtime"), Some(&1), "{c:?}");

        // A hook reports idle (not through the heartbeat); the bridge's next beat still says
        // busy, which differs from the row, so it is written (and the guard decides).
        pg.state
            .store
            .report_turn_at(
                pg.me.session.id,
                Some(TurnState::Idle),
                None,
                None,
                pg.clock.now(),
            )
            .await
            .unwrap();
        let c = pg.beats(1, &later).await;
        assert_eq!(c.get("report_turn_at"), Some(&1), "{c:?}");
        assert_eq!(pg.session().await.turn_state, TurnState::Busy);
    }
);

// Presence never goes stale while beats keep arriving, in either mode: the stored heartbeat
// is never older than the 90 s threshold, though Postgres mode writes every other beat.
store_matrix!(presence_stays_fresh_while_beating, |store: Arc<
    dyn Store,
>| async move {
    for postgres in [false, true] {
        let b = Bridge::new(store.clone(), postgres).await;
        let stale = b.state.config.presence_stale;
        let body = lean(idle_beat());
        b.beat(body.clone()).await;
        let mut oldest = Duration::ZERO;
        for _ in 0..40 {
            b.clock.advance(Duration::seconds(30));
            // Just before the beat lands: the age a reader sees at worst.
            let age = b.clock.now() - b.session().await.last_heartbeat_at;
            oldest = oldest.max(age);
            assert!(age < stale, "postgres={postgres}: stale at {age}");
            b.beat(body.clone()).await;
        }
        let want = if postgres { 60 } else { 30 };
        assert_eq!(oldest, Duration::seconds(want), "postgres={postgres}");
    }
});

// The summary is still answered to whoever asks, in Postgres mode too; only a request that
// declines it gets none. SQLite mode always answers it.
store_matrix!(summary_only_skipped_when_declined, |store: Arc<
    dyn Store,
>| async move {
    let pg = Bridge::new(store.clone(), true).await;
    let r = pg.beat(idle_beat()).await;
    assert_eq!(r, json!({ "unread": 0, "leases": [] }));
    let r = pg.beat(lean(idle_beat())).await;
    assert_eq!(r, json!({}));
    let sqlite = Bridge::new(store, false).await;
    let r = sqlite.beat(lean(idle_beat())).await;
    assert_eq!(r, json!({ "unread": 0, "leases": [] }));
});

// Another token cannot beat a session, in either form.
store_matrix!(
    lean_beat_checks_the_token,
    |store: Arc<dyn Store>| async move {
        let pg = Bridge::new(store.clone(), true).await;
        let (_, other) = pg.state.auth.create("linux").await.unwrap();
        for body in [idle_beat(), lean(idle_beat())] {
            let mut body = body;
            body["session_id"] = json!(pg.me.session.id);
            let req = Request::post("/v1/heartbeat")
                .header(header::AUTHORIZATION, format!("Bearer {other}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let res = router(pg.state.clone()).oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
        }
        let mut body = lean(idle_beat());
        body["session_id"] = json!(SessionId::new());
        let req = Request::post("/v1/heartbeat")
            .header(header::AUTHORIZATION, format!("Bearer {}", pg.token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let res = router(pg.state.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }
);

// The time-only write of a repeated busy report still clears a wake reservation made after
// the beat read the row, as a full busy report does.
store_matrix!(
    turn_time_clears_a_reservation,
    |store: Arc<dyn Store>| async move {
        let pg = Bridge::new(store, true).await;
        let id = pg.me.session.id;
        pg.beat(lean(idle_beat())).await;
        pg.clock.advance(Duration::seconds(30));
        let now = pg.clock.now();
        let reserved = pg
            .state
            .store
            .reserve_session(&axle::store::Reservation {
                session: id,
                task: None,
                now,
                until: now + Duration::minutes(2),
                live_since: now - Duration::seconds(90),
                idle_before: now,
                new_job: false,
                claim_cap: 1,
                allow_unsanctioned: false,
            })
            .await
            .unwrap();
        assert!(reserved);
        assert!(pg.session().await.wake_until.is_some());
        pg.state
            .wake
            .on_turn_time(id, TurnState::Busy, now)
            .await
            .unwrap();
        let s = pg.session().await;
        assert_eq!(s.turn_state, TurnState::Busy);
        assert_eq!(s.wake_until, None);
    }
);
