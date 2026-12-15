//! Web UI sessions (`ui_sessions`) and the shared request limits (`rate_buckets`) in the
//! database, so a sign-in and a limit hold on every replica of one database.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::config::{Backend, ServerConfig};
use axle::http::{AppState, router};
use axle::store::{RateTake, Store, UiSessionRow, open_store, ui_session_key};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use tower::ServiceExt;

const SECRET: &str = "test-secret-0123456789";

fn session(cookie: &str, at: OffsetDateTime) -> UiSessionRow {
    UiSessionRow {
        id: ui_session_key(cookie),
        identity: "admin".into(),
        realm: "realm".into(),
        csrf: format!("csrf-{cookie}"),
        created_at: at,
        last_seen: at,
        expires_at: at + Duration::hours(12),
    }
}

store_matrix!(
    ui_session_create_read_expire,
    |store: Arc<dyn Store>| async move {
        let t0 = datetime!(2026-12-15 9:00 UTC);
        let s = session("cookie-a", t0);
        store.create_ui_session(&s).await.unwrap();

        // Read by the hash of the cookie; the raw value is not a key.
        let read = store.ui_session(&s.id, t0).await.unwrap();
        assert_eq!(read.as_ref(), Some(&s));
        assert_eq!(store.ui_session("cookie-a", t0).await.unwrap(), None);
        assert_eq!(s.id.len(), 64);
        assert_ne!(s.id, "cookie-a");

        // Live until just before `expires_at`, gone from then on.
        let last = s.expires_at - Duration::SECOND;
        assert!(store.ui_session(&s.id, last).await.unwrap().is_some());
        assert_eq!(store.ui_session(&s.id, s.expires_at).await.unwrap(), None);

        // `last_seen` is written only when older than the threshold, once.
        let later = t0 + Duration::minutes(10);
        assert!(
            !store
                .touch_ui_session(&s.id, later, t0 - Duration::minutes(5))
                .await
                .unwrap()
        );
        assert!(
            store
                .touch_ui_session(&s.id, later, later - Duration::minutes(5))
                .await
                .unwrap()
        );
        assert!(
            !store
                .touch_ui_session(&s.id, later, later - Duration::minutes(5))
                .await
                .unwrap()
        );
        let read = store.ui_session(&s.id, later).await.unwrap().unwrap();
        assert_eq!(read.last_seen, later);
        assert_eq!(
            read.expires_at, s.expires_at,
            "a touch never extends a session"
        );

        // Logout deletes it.
        assert!(store.delete_ui_session(&s.id).await.unwrap());
        assert!(!store.delete_ui_session(&s.id).await.unwrap());
        assert_eq!(store.ui_session(&s.id, t0).await.unwrap(), None);
    }
);

store_matrix!(
    ui_sessions_prune_expired,
    |store: Arc<dyn Store>| async move {
        let t0 = datetime!(2026-12-15 9:00 UTC);
        let old = session("old", t0);
        let young = session("young", t0 + Duration::hours(6));
        store.create_ui_session(&old).await.unwrap();
        store.create_ui_session(&young).await.unwrap();

        // Nothing has expired yet.
        assert_eq!(store.prune_ui_sessions(t0).await.unwrap(), 0);
        // At `old`'s expiry it goes, `young` stays.
        assert_eq!(store.prune_ui_sessions(old.expires_at).await.unwrap(), 1);
        assert_eq!(store.ui_session(&old.id, t0).await.unwrap(), None);
        assert!(store.ui_session(&young.id, t0).await.unwrap().is_some());

        // Starting a session drops the ones expired by then.
        let next = session("next", young.expires_at);
        store.create_ui_session(&next).await.unwrap();
        assert_eq!(
            store
                .ui_session(&young.id, t0 + Duration::hours(7))
                .await
                .unwrap(),
            None
        );
        assert!(
            store
                .ui_session(&next.id, next.created_at)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(store.prune_ui_sessions(next.created_at).await.unwrap(), 0);
    }
);

fn take<'a>(key: &'a str, now: OffsetDateTime) -> RateTake<'a> {
    // 10 a minute, up to 10 at once: the login and enroll limits.
    RateTake {
        limiter: "test",
        key,
        burst: 10.0,
        per_sec: 10.0 / 60.0,
        now,
    }
}

store_matrix_raw!(
    rate_bucket_takes_and_refills,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let t0 = datetime!(2026-12-15 9:00 UTC);
        for i in 0..10 {
            let taken = store.take_rate_token(&take("10.0.0.1", t0)).await.unwrap();
            assert!(taken.granted, "request {i}");
            assert_eq!(taken.tokens, f64::from(9 - i));
        }
        let refused = store.take_rate_token(&take("10.0.0.1", t0)).await.unwrap();
        assert!(!refused.granted);
        assert_eq!(refused.tokens, 0.0);
        // Keys and limiters are independent.
        assert!(
            store
                .take_rate_token(&take("10.0.0.2", t0))
                .await
                .unwrap()
                .granted
        );
        let other = RateTake {
            limiter: "other",
            ..take("10.0.0.1", t0)
        };
        assert!(store.take_rate_token(&other).await.unwrap().granted);
        // One token refills every 6 seconds.
        let t1 = t0 + Duration::seconds(5);
        assert!(
            !store
                .take_rate_token(&take("10.0.0.1", t1))
                .await
                .unwrap()
                .granted
        );
        let t2 = t0 + Duration::seconds(6);
        assert!(
            store
                .take_rate_token(&take("10.0.0.1", t2))
                .await
                .unwrap()
                .granted
        );
        assert!(
            !store
                .take_rate_token(&take("10.0.0.1", t2))
                .await
                .unwrap()
                .granted
        );
        // A clock that steps back refills nothing.
        assert!(
            !store
                .take_rate_token(&take("10.0.0.1", t0))
                .await
                .unwrap()
                .granted
        );
        // A long idle refills only to the burst. The first request finds its bucket full, so it
        // prunes the limiter's idle buckets (10.0.0.2's), not the other limiter's.
        let later = t0 + Duration::hours(1);
        let rows = "SELECT COUNT(*) FROM rate_buckets";
        assert_eq!(raw.count(rows).await, 3);
        for i in 0..10 {
            assert!(
                store
                    .take_rate_token(&take("10.0.0.1", later))
                    .await
                    .unwrap()
                    .granted,
                "request {i}"
            );
        }
        assert_eq!(raw.count(rows).await, 2, "10.0.0.2 was idle a whole refill");
        assert!(
            !store
                .take_rate_token(&take("10.0.0.1", later))
                .await
                .unwrap()
                .granted
        );
        // A pruned bucket is full again, as it would have been.
        let pruned = store
            .take_rate_token(&take("10.0.0.2", later))
            .await
            .unwrap();
        assert!(pruned.granted);
        assert_eq!(pruned.tokens, 9.0);
    }
);

store_matrix!(
    rate_bucket_concurrent_takes_have_one_winner,
    |store: Arc<dyn Store>| async move {
        let t0 = datetime!(2026-12-15 9:00 UTC);
        // A bucket of one: of many racing requests, exactly one is granted.
        let one = |key: &'static str| {
            let store = store.clone();
            tokio::spawn(async move {
                let take = RateTake {
                    limiter: "race",
                    key,
                    burst: 1.0,
                    per_sec: 1.0 / 60.0,
                    now: t0,
                };
                store.take_rate_token(&take).await.unwrap().granted
            })
        };
        let racers: Vec<_> = (0..8).map(|_| one("203.0.113.5")).collect();
        let mut granted = 0;
        for r in racers {
            granted += usize::from(r.await.unwrap());
        }
        assert_eq!(granted, 1);

        // A bucket of 10 under 25 racing requests grants exactly 10.
        let many: Vec<_> = (0..25)
            .map(|_| {
                let store = store.clone();
                tokio::spawn(async move {
                    store
                        .take_rate_token(&take("198.51.100.7", t0))
                        .await
                        .unwrap()
                        .granted
                })
            })
            .collect();
        let mut granted = 0;
        for r in many {
            granted += usize::from(r.await.unwrap());
        }
        assert_eq!(granted, 10);
    }
);

// ---------------------------------------------------------------- two replicas

fn config_for(backend: &Backend) -> ServerConfig {
    config_with(backend, Some(SECRET))
}

/// The config of a server on `backend` with the admin secret `secret` (none: no sign-in on
/// a loopback bind).
fn config_with(backend: &Backend, secret: Option<&str>) -> ServerConfig {
    let url = match backend {
        Backend::Sqlite(u) => u.clone(),
        Backend::Postgres(p) => p.url.clone(),
    };
    let secret = secret.map(str::to_string);
    ServerConfig::from_lookup(move |k| match k {
        "DATABASE_URL" => Some(url.clone()),
        "AXL_ADMIN_SECRET" => secret.clone(),
        _ => None,
    })
    .unwrap()
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    set_cookie: Option<String>,
    body: String,
}

fn header_of(headers: &axum::http::HeaderMap, name: header::HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

async fn send(state: &AppState, req: Request<Body>) -> Reply {
    let res = router(state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let location = header_of(res.headers(), header::LOCATION);
    let set_cookie = header_of(res.headers(), header::SET_COOKIE);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        location,
        set_cookie,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

fn post(path: &str, cookie: Option<&str>, form: &str) -> Request<Body> {
    let mut req = Request::post(path)
        .header(header::HOST, "localhost")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if let Some(cookie) = cookie {
        req = req.header(header::COOKIE, cookie);
    }
    req.body(Body::from(form.to_string())).unwrap()
}

fn get(path: &str, cookie: &str) -> Request<Body> {
    Request::get(path)
        .header(header::HOST, "localhost")
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

fn csrf_of(html: &str) -> String {
    let marker = r#"name="csrf-token" content=""#;
    let at = html.find(marker).expect("csrf meta") + marker.len();
    html[at..].split('"').next().unwrap().to_string()
}

// Two servers on one database (two replicas behind a load balancer): a sign-in on A works
// on B, a logout on B ends it on A, and the login limit counts both.
backend_matrix!(
    ui_session_and_login_limit_span_replicas,
    |backend: Backend| async move {
        let clock = Arc::new(TestClock::new(datetime!(2026-12-15 9:00 UTC)));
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
        assert_eq!(
            a.ui.cookie(),
            b.ui.cookie(),
            "replicas share the cookie name"
        );

        let login = send(&a, post("/ui/login", None, &format!("secret={SECRET}"))).await;
        assert_eq!(login.status, StatusCode::SEE_OTHER, "{}", login.body);
        let cookie = login
            .set_cookie
            .expect("session cookie")
            .split(';')
            .next()
            .unwrap()
            .to_string();

        // B knows the session, and its page carries the session's CSRF token.
        let on_b = send(&b, get("/ui/", &cookie)).await;
        assert_eq!(on_b.status, StatusCode::OK, "{:?}", on_b.location);
        let csrf = csrf_of(&on_b.body);
        let on_a = send(&a, get("/ui/", &cookie)).await;
        assert_eq!(csrf_of(&on_a.body), csrf);

        // A wrong token is refused on either replica.
        let forged = send(&b, post("/ui/logout", Some(&cookie), "csrf=nope")).await;
        assert_eq!(forged.status, StatusCode::FORBIDDEN);

        // Logout on B ends the session on A.
        let out = send(
            &b,
            post("/ui/logout", Some(&cookie), &format!("csrf={csrf}")),
        )
        .await;
        assert_eq!(out.status, StatusCode::SEE_OTHER);
        let after = send(&a, get("/ui/", &cookie)).await;
        assert_eq!(after.location.as_deref(), Some("/ui/login"));

        // The login limit is one bucket for both: the sign-in above and 9 attempts on A, the
        // 11th on B is refused.
        for i in 0..9 {
            let page = send(&a, post("/ui/login", None, "secret=nope")).await;
            assert_eq!(page.status, StatusCode::UNAUTHORIZED, "attempt {i}");
        }
        let page = send(&b, post("/ui/login", None, &format!("secret={SECRET}"))).await;
        assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS);
        clock.advance(Duration::seconds(6));
        let page = send(&b, post("/ui/login", None, &format!("secret={SECRET}"))).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER);
    }
);

// A session is bound to the sign-in rules it started under: one started with no sign-in, or
// under another admin secret, is not accepted after the server's rules change.
backend_matrix!(
    sessions_do_not_survive_a_sign_in_change,
    |backend: Backend| async move {
        let clock = Arc::new(TestClock::new(datetime!(2026-12-15 9:00 UTC)));
        let server = |secret: Option<&'static str>| {
            let backend = backend.clone();
            let clock = clock.clone();
            async move {
                AppState::new(
                    open_store(&backend).await.unwrap(),
                    clock,
                    config_with(&backend, secret),
                )
            }
        };
        let open = server(None).await;
        let first = send(
            &open,
            Request::get("/ui/")
                .header(header::HOST, "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(first.status, StatusCode::OK);
        let anonymous = first
            .set_cookie
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert_eq!(
            send(&open, get("/ui/", &anonymous)).await.status,
            StatusCode::OK
        );

        // A secret is set: the anonymous session no longer signs anyone in.
        let guarded = server(Some(SECRET)).await;
        let refused = send(&guarded, get("/ui/", &anonymous)).await;
        assert_eq!(refused.location.as_deref(), Some("/ui/login"));

        // A session signed in under one secret is refused once the secret changes.
        let login = send(
            &guarded,
            post("/ui/login", None, &format!("secret={SECRET}")),
        )
        .await;
        let cookie = login
            .set_cookie
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert_eq!(
            send(&guarded, get("/ui/", &cookie)).await.status,
            StatusCode::OK
        );
        let rotated = server(Some("another-secret-0123456789")).await;
        let refused = send(&rotated, get("/ui/", &cookie)).await;
        assert_eq!(refused.location.as_deref(), Some("/ui/login"));
        // Undoing the change does not bring it back: the server under the other rules deleted
        // it.
        let restored = server(Some(SECRET)).await;
        let refused = send(&restored, get("/ui/", &cookie)).await;
        assert_eq!(refused.location.as_deref(), Some("/ui/login"));

        // A server that starts under new rules deletes the sessions it would refuse, read or
        // not.
        let login = send(
            &restored,
            post("/ui/login", None, &format!("secret={SECRET}")),
        )
        .await;
        let cookie = login
            .set_cookie
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let other = server(Some("another-secret-0123456789")).await;
        let page = send(
            &other,
            post("/ui/login", None, "secret=another-secret-0123456789"),
        )
        .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER);
        let back = server(Some(SECRET)).await;
        let refused = send(&back, get("/ui/", &cookie)).await;
        assert_eq!(refused.location.as_deref(), Some("/ui/login"));
    }
);

// Servers on one database with the same sign-in rules but different addresses (so different
// cookie names) never delete each other's sessions.
backend_matrix!(
    servers_with_the_same_rules_keep_each_others_sessions,
    |backend: Backend| async move {
        let clock = Arc::new(TestClock::new(datetime!(2026-12-15 9:00 UTC)));
        let mut config = config_for(&backend);
        let a = AppState::new(
            open_store(&backend).await.unwrap(),
            clock.clone(),
            config_for(&backend),
        );
        config.bind = "127.0.0.1:7421".parse().unwrap();
        let login = send(&a, post("/ui/login", None, &format!("secret={SECRET}"))).await;
        let cookie = login
            .set_cookie
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        let b = AppState::new(open_store(&backend).await.unwrap(), clock.clone(), config);
        assert_ne!(a.ui.cookie(), b.ui.cookie());
        let page = send(&b, post("/ui/login", None, &format!("secret={SECRET}"))).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER);
        assert_eq!(send(&a, get("/ui/", &cookie)).await.status, StatusCode::OK);
    }
);

// With `AXL_SECRET_KEY`, the realm is keyed by it: replicas with the same key share
// sessions, and a server under another key does not accept them.
backend_matrix!(
    realm_is_keyed_by_the_server_secret_key,
    |backend: Backend| async move {
        const KEY_A: &str = "MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWY=";
        const KEY_B: &str = "ZmVkY2JhOTg3NjU0MzIxMGZlZGNiYTk4NzY1NDMyMTA=";
        let clock = Arc::new(TestClock::new(datetime!(2026-12-15 9:00 UTC)));
        let keyed = |key: &str| {
            let mut config = config_for(&backend);
            config.secret_key = Some(axle::delivery::seal::SecretKey::from_base64(key).unwrap());
            config
        };
        let a = AppState::new(
            open_store(&backend).await.unwrap(),
            clock.clone(),
            keyed(KEY_A),
        );
        let b = AppState::new(
            open_store(&backend).await.unwrap(),
            clock.clone(),
            keyed(KEY_A),
        );
        let login = send(&a, post("/ui/login", None, &format!("secret={SECRET}"))).await;
        let cookie = login
            .set_cookie
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        assert_eq!(send(&b, get("/ui/", &cookie)).await.status, StatusCode::OK);
        let other = AppState::new(
            open_store(&backend).await.unwrap(),
            clock.clone(),
            keyed(KEY_B),
        );
        let refused = send(&other, get("/ui/", &cookie)).await;
        assert_eq!(refused.location.as_deref(), Some("/ui/login"));
    }
);
