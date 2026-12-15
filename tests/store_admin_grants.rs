//! Owner grants (`admin_grants`) in the database, so `axl move` and its kin work on every
//! replica of one database; and the device-login `slow_down` stamp, likewise shared.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::{Backend, ServerConfig};
use axle::http::admin::{GrantPoll, GrantPurpose};
use axle::http::{AppState, router};
use axle::service::enroll::PollReply;
use axle::store::{AdminGrantPolled, AdminGrantRow, Store, open_store};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;
use uuid::Uuid;

const T0: OffsetDateTime = datetime!(2026-12-15 9:00 UTC);

fn request(at: OffsetDateTime) -> AdminGrantRow {
    AdminGrantRow {
        id: Uuid::now_v7(),
        purpose: "backup".into(),
        host: "mac".into(),
        ip: Some("203.0.113.9".into()),
        created_at: at,
        expires_at: at + Duration::minutes(10),
    }
}

store_matrix!(admin_grant_lifecycle, |store: Arc<dyn Store>| async move {
    let row = request(T0);
    store.create_admin_grant(&row, "dev", "user").await.unwrap();
    // A user code (or device code) another request holds is refused.
    assert!(
        store
            .create_admin_grant(&request(T0), "dev2", "user")
            .await
            .is_err()
    );
    let at = T0 + Duration::minutes(1);
    assert_eq!(
        store.pending_admin_grant("user", at).await.unwrap(),
        Some(row.clone())
    );
    let poll = |g: &'static str, at| {
        let store = store.clone();
        async move {
            store
                .poll_admin_grant("dev", g, at + Duration::hours(1), at)
                .await
                .unwrap()
        }
    };
    assert_eq!(poll("g0", at).await, AdminGrantPolled::Pending);
    assert!(store.decide_admin_grant(row.id, true, at).await.unwrap());
    assert!(!store.decide_admin_grant(row.id, false, at).await.unwrap());
    assert_eq!(store.pending_admin_grant("user", at).await.unwrap(), None);
    // Of racing polls, exactly one gets the grant.
    let polls: Vec<_> = (0..8)
        .map(|i| {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .poll_admin_grant("dev", &format!("g{i}"), at + Duration::hours(1), at)
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut issued = Vec::new();
    for p in polls {
        if let AdminGrantPolled::Issued(purpose) = p.await.unwrap() {
            issued.push(purpose);
        }
    }
    assert_eq!(issued, vec!["backup".to_string()]);
    assert_eq!(poll("g9", at).await, AdminGrantPolled::Expired);
    // The grant works until it expires; an unknown one never.
    let mut live = 0;
    for i in 0..8 {
        if store
            .admin_grant_purpose(&format!("g{i}"), at)
            .await
            .unwrap()
            .is_some()
        {
            live += 1;
        }
    }
    assert_eq!(live, 1);
    assert_eq!(store.admin_grant_purpose("nope", at).await.unwrap(), None);
    let late = at + Duration::hours(1);
    for i in 0..8 {
        assert_eq!(
            store
                .admin_grant_purpose(&format!("g{i}"), late)
                .await
                .unwrap(),
            None
        );
    }
});

store_matrix!(
    admin_grant_denied_and_expired,
    |store: Arc<dyn Store>| async move {
        let denied = request(T0);
        store.create_admin_grant(&denied, "d1", "u1").await.unwrap();
        assert!(
            store
                .decide_admin_grant(denied.id, false, T0)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .poll_admin_grant("d1", "g1", T0 + Duration::hours(1), T0)
                .await
                .unwrap(),
            AdminGrantPolled::Denied
        );
        let stale = request(T0);
        store.create_admin_grant(&stale, "d2", "u2").await.unwrap();
        let late = T0 + Duration::minutes(10);
        assert_eq!(store.pending_admin_grant("u2", late).await.unwrap(), None);
        assert!(
            !store
                .decide_admin_grant(stale.id, true, late)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .poll_admin_grant("d2", "g2", late + Duration::hours(1), late)
                .await
                .unwrap(),
            AdminGrantPolled::Expired
        );
        // Approved but never polled before the request expired: no grant.
        let unpolled = request(T0);
        store
            .create_admin_grant(&unpolled, "d5", "u5")
            .await
            .unwrap();
        assert!(
            store
                .decide_admin_grant(unpolled.id, true, T0)
                .await
                .unwrap()
        );
        assert_eq!(
            store
                .poll_admin_grant("d5", "g5", late + Duration::hours(1), late)
                .await
                .unwrap(),
            AdminGrantPolled::Expired
        );
        // The next request deletes both ended rows: their user codes are free again.
        store
            .create_admin_grant(&request(late), "d3", "u1")
            .await
            .unwrap();
        store
            .create_admin_grant(&request(late), "d4", "u2")
            .await
            .unwrap();
    }
);

fn config_for(backend: &Backend) -> ServerConfig {
    let url = match backend {
        Backend::Sqlite(u) => u.clone(),
        Backend::Postgres(p) => p.url.clone(),
    };
    ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some(url.clone()),
        _ => None,
    })
    .unwrap()
}

async fn status(state: &AppState, path: &str, bearer: &str) -> StatusCode {
    let req = Request::get(path)
        .header(header::HOST, "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
        .body(Body::empty())
        .unwrap();
    router(state.clone()).oneshot(req).await.unwrap().status()
}

// Two servers on one database (two replicas behind a load balancer): an owner grant
// requested on A is approved on B, issued by A and opens B's owner routes; a device login
// polled too soon on B after a poll on A is told to slow down.
backend_matrix!(
    owner_grant_and_device_poll_span_replicas,
    |backend: Backend| async move {
        let clock = Arc::new(TestClock::new(T0));
        let a = AppState::new(
            open_store(&backend).await.unwrap(),
            clock.clone(),
            config_for(&backend),
        );
        let b = AppState::new(
            open_store(&backend).await.unwrap(),
            clock.clone(),
            config_for(&backend),
        );
        let now = clock.now();
        let start = a
            .admin_grants
            .start_for(GrantPurpose::Move, "mac", None, now)
            .await
            .unwrap();
        let card = b
            .admin_grants
            .lookup(&start.user_code, now)
            .await
            .unwrap()
            .expect("B sees A's request");
        assert!(b.admin_grants.decide(card.id, true, now).await.unwrap());
        let GrantPoll::Grant(grant) = a.admin_grants.poll(&start.device_code, now).await.unwrap()
        else {
            panic!("A issues the grant B approved");
        };
        assert_eq!(
            b.admin_grants.poll(&start.device_code, now).await.unwrap(),
            GrantPoll::Expired,
            "issued once across replicas"
        );
        assert_eq!(status(&b, "/v1/admin/info", &grant).await, StatusCode::OK);
        assert_eq!(status(&a, "/v1/admin/info", &grant).await, StatusCode::OK);
        assert_eq!(
            status(&b, "/v1/admin/info", "axlo_forged").await,
            StatusCode::UNAUTHORIZED
        );

        let device = a.enroll.start_device("mac", None).await.unwrap();
        assert_eq!(
            a.enroll.poll(&device.device_code).await.unwrap(),
            PollReply::Pending
        );
        assert_eq!(
            b.enroll.poll(&device.device_code).await.unwrap(),
            PollReply::SlowDown
        );
        clock.advance(Duration::seconds(device.interval as i64));
        assert_eq!(
            b.enroll.poll(&device.device_code).await.unwrap(),
            PollReply::Pending
        );
    }
);
