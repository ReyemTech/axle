//! `/ui/admin/health`: the instance admin's server health page, fed by the in-process health
//! window (`axle::health`).

use super::*;

use axle::health::{HealthWindow, MAX_ROUTES, OTHER_ROUTES, SLOTS, SlowRequest};
use axle::metrics::TickLoop;
use axle::store::metered::MethodTally;

/// The texts of the route column in the section `id`.
fn routes_in(page: &Page, id: &str) -> Vec<String> {
    select_texts(
        page,
        &format!("section[aria-labelledby={id}] tbody tr td:first-child"),
    )
}

#[tokio::test]
async fn admin_sees_routes_loops_and_slow_requests() {
    let app = app().await;
    let cookie = app.login().await;
    for _ in 0..3 {
        assert_eq!(
            app.get("/ui/board", Some(&cookie)).await.status,
            StatusCode::OK
        );
    }
    let health = app.state.metrics.health();
    health.tick(TickLoop::Wake, std::time::Duration::from_millis(12));
    health.tick_error(TickLoop::Handoff);
    health.slow_request(SlowRequest {
        at: health.now(),
        method: "GET",
        route: "/ui/board".into(),
        status: 200,
        total: std::time::Duration::from_millis(1800),
        store: std::time::Duration::from_millis(1500),
        calls: 812,
        acquires: 812,
        acquire_wait: std::time::Duration::from_millis(3),
        top: vec![MethodTally {
            method: "task_events",
            calls: 732,
            elapsed: std::time::Duration::from_millis(1400),
        }],
    });

    let page = app.get("/ui/admin/health", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    for id in ["health-routes-15m", "health-routes-1h"] {
        assert!(
            routes_in(&page, id).contains(&"/ui/board".to_string()),
            "{id}: {:?}",
            routes_in(&page, id)
        );
    }
    let board_row = select_texts(&page, "section[aria-labelledby=health-routes-15m] tbody tr")
        .into_iter()
        .find(|r| r.starts_with("/ui/board"))
        .unwrap();
    // Requests, then quantiles with their unit.
    assert!(board_row.contains('3'), "{board_row}");
    assert!(board_row.contains("ms"), "{board_row}");

    let loops = select_texts(&page, "section[aria-labelledby=health-loops] tbody tr");
    let wake = loops.iter().find(|r| r.starts_with("wake")).unwrap();
    assert!(wake.contains("12 ms"), "{wake}");
    let handoff = loops.iter().find(|r| r.starts_with("handoff")).unwrap();
    assert!(handoff.contains("0s ago"), "{handoff}");

    let slow = select_texts(&page, "section[aria-labelledby=health-slow] tbody tr");
    assert_eq!(slow.len(), 1, "{slow:?}");
    assert!(slow[0].contains("GET /ui/board"), "{}", slow[0]);
    assert!(slow[0].contains("task_events ×732 1.40 s"), "{}", slow[0]);

    let text = page.text();
    assert!(text.contains(axle::version::VERSION));
    assert!(text.contains("SSE subscribers, web UI"));
    assert!(text.contains("Live sessions"));
    let tables = routes_in(&page, "health-tables");
    assert!(tables.contains(&"outbox".to_string()), "{tables:?}");

    // Settings links it for the admin.
    let settings = app.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(
        settings.attrs("a.settings-health-link", "href"),
        vec!["/ui/admin/health".to_string()]
    );
}

#[tokio::test]
async fn non_admins_are_refused() {
    let app = app().await;
    // Not signed in: sent to sign in, like every other page.
    let page = app.get("/ui/admin/health", None).await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert!(page.location.unwrap().starts_with("/ui/login"));

    // An embedder whose UI sessions are tenants, not the instance admin: 404, no link.
    let cookie = app.login().await;
    let tenant = App {
        router: router(app.state.clone().without_instance_admin()),
        ..app
    };
    let page = tenant.get("/ui/admin/health", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND, "{}", page.body);
    assert!(!page.body.contains("Background loops"));
    let settings = tenant.get("/ui/settings", Some(&cookie)).await;
    assert_eq!(settings.status, StatusCode::OK);
    assert!(settings.attrs("a.settings-health-link", "href").is_empty());
}

#[tokio::test]
async fn the_window_rolls_with_the_clock() {
    let app = app().await;
    let cookie = app.login().await;
    app.get("/ui/board", Some(&cookie)).await;

    app.clock.advance(time::Duration::minutes(20));
    let page = app.get("/ui/admin/health", Some(&cookie)).await;
    assert!(!routes_in(&page, "health-routes-15m").contains(&"/ui/board".to_string()));
    assert!(routes_in(&page, "health-routes-1h").contains(&"/ui/board".to_string()));

    app.clock.advance(time::Duration::minutes(45));
    let page = app.get("/ui/admin/health", Some(&cookie)).await;
    assert!(!routes_in(&page, "health-routes-1h").contains(&"/ui/board".to_string()));
    assert_eq!(page.status, StatusCode::OK);
}

#[test]
fn window_slots_are_reused_after_an_hour() {
    let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00:30 UTC)));
    let w = HealthWindow::new(clock.clone());
    w.request("/v1/tasks", std::time::Duration::from_millis(3), 2);
    w.pool_acquire(std::time::Duration::from_micros(50));
    assert_eq!(w.summary(1).requests, 1);
    assert_eq!(w.summary(1).routes[0].mean_store_calls, 2.0);
    assert_eq!(w.summary(1).pool_acquires, 1);

    clock.advance(time::Duration::minutes(14));
    assert_eq!(w.summary(15).requests, 1);
    clock.advance(time::Duration::minutes(1));
    assert_eq!(w.summary(15).requests, 0);
    assert_eq!(w.summary(60).requests, 1);

    // The same slot, one hour on: the old minute is cleared, not added to.
    clock.advance(time::Duration::minutes(45));
    w.request("/v1/tasks", std::time::Duration::from_millis(3), 0);
    let hour = w.summary(60);
    assert_eq!(hour.requests, 1);
    assert_eq!(hour.pool_acquires, 0);
    assert_eq!(hour.routes[0].mean_store_calls, 0.0);
}

#[test]
fn memory_stays_bounded_with_many_routes() {
    let clock = Arc::new(TestClock::new(datetime!(2026-11-27 9:00 UTC)));
    let w = HealthWindow::new(clock.clone());
    for i in 0..1000 {
        w.request(&format!("/ui/r{i}"), std::time::Duration::from_millis(1), 1);
    }
    let minute = w.summary(1);
    assert_eq!(minute.routes.len(), MAX_ROUTES + 1);
    assert_eq!(minute.requests, 1000);
    let other = minute
        .routes
        .iter()
        .find(|r| r.route == OTHER_ROUTES)
        .unwrap();
    assert_eq!(other.requests, (1000 - MAX_ROUTES) as u64);

    // Two hours of many routes every minute: never more than every slot full.
    for _ in 0..120 {
        clock.advance(time::Duration::minutes(1));
        for i in 0..300 {
            w.request(&format!("/ui/r{i}"), std::time::Duration::from_millis(1), 1);
        }
    }
    assert!(w.route_entries() <= SLOTS * (MAX_ROUTES + 1));

    for i in 0..200 {
        w.slow_request(SlowRequest {
            at: w.now(),
            method: "GET",
            route: format!("/ui/r{i}"),
            status: 200,
            total: std::time::Duration::from_secs(2),
            store: std::time::Duration::ZERO,
            calls: 0,
            acquires: 0,
            acquire_wait: std::time::Duration::ZERO,
            top: Vec::new(),
        });
    }
    let slow = w.slow_requests();
    assert_eq!(slow.len(), axle::health::SLOW_KEEP);
    assert_eq!(slow[0].route, "/ui/r199");
}

#[tokio::test]
async fn renders_with_the_metrics_listener_off_and_on() {
    let off = app().await;
    assert_eq!(off.state.config.metrics_bind, None);
    let cookie = off.login().await;
    off.get("/ui/board", Some(&cookie)).await;
    let page = off.get("/ui/admin/health", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(routes_in(&page, "health-routes-15m").contains(&"/ui/board".to_string()));
    let server = select_texts(&page, "section[aria-labelledby=health-server] .counter");
    assert!(
        server
            .iter()
            .any(|c| c.contains("Prometheus listener") && c.contains("off")),
        "{server:?}"
    );

    let on = app_with(|c| c.metrics_bind = Some("127.0.0.1:9464".parse().unwrap())).await;
    let cookie = on.login().await;
    let page = on.get("/ui/admin/health", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.text().contains("on, 127.0.0.1:9464"));
}
