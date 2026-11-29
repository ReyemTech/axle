//! Signing in: the login page, CSRF, secure cookies, rate limits, the trusted header and no-auth
//! mode.

use super::*;

#[tokio::test]
async fn ui_requires_login() {
    let app = app().await;
    for path in ["/ui/", "/ui/board", "/ui/live", "/ui/overview/panel"] {
        let page = app.get(path, None).await;
        assert_eq!(page.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(page.location.as_deref(), Some("/ui/login"), "{path}");
    }
    // A bogus cookie is no better than none.
    let forged = format!("{}=forged", app.state.ui.cookie());
    let page = app.get("/ui/", Some(&forged)).await;
    assert_eq!(page.location.as_deref(), Some("/ui/login"));

    let login = app.get("/ui/login", None).await;
    assert_eq!(login.status, StatusCode::OK);
    assert_eq!(select_texts(&login, "input[name=secret]").len(), 1);

    let wrong = app.post_form("/ui/login", None, "secret=nope").await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert!(wrong.set_cookie.is_none());
    assert!(
        wrong.text().contains("Wrong admin secret"),
        "{}",
        wrong.body
    );

    let page = app
        .post_form("/ui/login", None, &format!("secret={SECRET}"))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    let set_cookie = page.set_cookie.unwrap();
    assert!(set_cookie.starts_with("axl_ui_"), "{set_cookie}");
    assert!(
        set_cookie.starts_with(&format!("{}=", app.state.ui.cookie())),
        "{set_cookie}"
    );
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    assert!(set_cookie.contains("Path=/ui"), "{set_cookie}");
    assert!(!set_cookie.contains("Secure"), "{set_cookie}");
    let cookie = cookie_pair(&set_cookie);
    assert_eq!(app.get("/ui/", Some(&cookie)).await.status, StatusCode::OK);
    assert_eq!(
        app.get("/ui/board", Some(&cookie)).await.status,
        StatusCode::OK
    );
    // `/ui` without the slash lands on the default view (the board), once signed in.
    let bare = app.get("/ui", None).await;
    assert_eq!(bare.location.as_deref(), Some("/ui/login"));
    let bare = app.get("/ui", Some(&cookie)).await;
    assert_eq!(bare.location.as_deref(), Some("/ui/board"));

    // Sessions expire after 12 hours.
    app.clock
        .advance(time::Duration::hours(12) + time::Duration::seconds(1));
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(page.location.as_deref(), Some("/ui/login"));
}

#[tokio::test]
async fn secure_cookie_when_configured() {
    let app = app_with(|c| c.cookie_secure = true).await;
    let page = app
        .post_form("/ui/login", None, &format!("secret={SECRET}"))
        .await;
    assert!(page.set_cookie.unwrap().contains("Secure"));
}

#[tokio::test]
async fn post_without_csrf_rejected() {
    let app = app().await;
    let cookie = app.login().await;
    let overview = app.get("/ui/", Some(&cookie)).await;
    let csrf = csrf_of(&overview);
    assert!(csrf.len() >= 32, "{csrf}");

    for form in ["", "csrf=", "csrf=wrong"] {
        let page = app.post_form("/ui/logout", Some(&cookie), form).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{form:?}");
    }
    // Still signed in.
    assert_eq!(app.get("/ui/", Some(&cookie)).await.status, StatusCode::OK);

    // Another session's token does not work either.
    let other = app.login().await;
    let other_csrf = csrf_of(&app.get("/ui/", Some(&other)).await);
    assert_ne!(other_csrf, csrf);
    let page = app
        .post_form("/ui/logout", Some(&cookie), &format!("csrf={other_csrf}"))
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);

    // The header form is accepted too (what htmx requests send).
    let page = app
        .send(
            Request::post("/ui/logout")
                .header(header::COOKIE, &other)
                .header("x-csrf-token", &other_csrf)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);

    let page = app
        .post_form("/ui/logout", Some(&cookie), &format!("csrf={csrf}"))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.location.as_deref(), Some("/ui/login"));
    assert!(page.set_cookie.unwrap().contains("Max-Age=0"));
    // The server forgot the session.
    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(page.location.as_deref(), Some("/ui/login"));
}

#[tokio::test]
async fn login_attempts_are_rate_limited() {
    let app = app().await;
    for _ in 0..10 {
        let page = app.post_form("/ui/login", None, "secret=nope").await;
        assert_eq!(page.status, StatusCode::UNAUTHORIZED);
    }
    let page = app
        .post_form("/ui/login", None, &format!("secret={SECRET}"))
        .await;
    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS);
    app.clock.advance(time::Duration::seconds(6));
    let page = app
        .post_form("/ui/login", None, &format!("secret={SECRET}"))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn trusted_header_signs_in_without_secret() {
    let app = app_with(|c| {
        c.ui_auth = UiAuth::TrustedHeader {
            header: "x-forwarded-user".into(),
            secret: Some(SECRET.into()),
        }
    })
    .await;
    assert_eq!(
        app.get("/ui/", None).await.location.as_deref(),
        Some("/ui/login")
    );
    let page = app
        .send(
            Request::get("/ui/")
                .header("x-forwarded-user", "owner")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::OK);
    // A session is set up so CSRF works as usual.
    let cookie = cookie_pair(page.set_cookie.as_deref().expect("session cookie"));
    let csrf = csrf_of(&page);
    let page = app
        .send(
            Request::post("/ui/logout")
                .header("x-forwarded-user", "owner")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("csrf=bad"))
                .unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    let page = app
        .send(
            Request::post("/ui/logout")
                .header("x-forwarded-user", "owner")
                .header(header::COOKIE, &cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("csrf={csrf}")))
                .unwrap(),
        )
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn no_auth_mode_serves_the_board_without_login_and_keeps_csrf() {
    // Nothing configured on the default loopback bind: no sign-in.
    let app = open_app(&[]).await;
    let page = app
        .send(get_host("/ui/board", "127.0.0.1:7420", None))
        .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // An anonymous session carries the CSRF token; there is no log-out button.
    let set_cookie = page.set_cookie.clone().expect("anonymous session cookie");
    assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"));
    let cookie = cookie_pair(&set_cookie);
    let csrf = csrf_of(&page);
    assert!(
        select_texts(&page, "form.logout").is_empty(),
        "{}",
        page.body
    );
    // The session is reused, not replaced.
    let again = app
        .send(get_host("/ui/", "localhost:7420", Some(&cookie)))
        .await;
    assert_eq!(again.status, StatusCode::OK);
    assert!(again.set_cookie.is_none());
    assert_eq!(csrf_of(&again), csrf);

    // The login page is gone.
    for page in [
        app.send(get_host("/ui/login", "localhost", None)).await,
        app.send(
            Request::post("/ui/login")
                .header(header::HOST, "localhost")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("secret=x"))
                .unwrap(),
        )
        .await,
    ] {
        assert_eq!(page.status, StatusCode::SEE_OTHER);
        assert_eq!(page.location.as_deref(), Some("/ui"));
    }

    // POSTs still need the session's CSRF token: none, a wrong one, or no cookie at all.
    let post = |cookie: Option<&str>, form: &str| {
        let mut req = Request::post("/ui/messages")
            .header(header::HOST, "127.0.0.1:7420")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(c) = cookie {
            req = req.header(header::COOKIE, c);
        }
        req.body(Body::from(form.to_string())).unwrap()
    };
    for form in ["to=x&body=hi", "csrf=wrong&to=x&body=hi"] {
        let page = app.send(post(Some(&cookie), form)).await;
        assert_eq!(page.status, StatusCode::FORBIDDEN, "{form}");
    }
    // Without a cookie the POST is sent back to retry with a fresh session, not performed.
    let page = app
        .send(post(None, &format!("csrf={csrf}&to=x&body=hi")))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER, "{}", page.body);
    assert_eq!(page.location.as_deref(), Some("/ui/"));
    // With the token the action runs (whatever it makes of the form, it is not a 403).
    let page = app
        .send(post(Some(&cookie), &format!("csrf={csrf}&to=x&body=hi")))
        .await;
    assert_ne!(page.status, StatusCode::FORBIDDEN, "{}", page.body);

    // The strict CSP stays.
    let res = app
        .router
        .clone()
        .oneshot(get_host("/ui/", "localhost", None))
        .await
        .unwrap();
    let csp = res.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap();
    assert!(csp.contains("script-src 'self'") && csp.contains("frame-ancestors 'none'"));
}

#[tokio::test]
async fn no_auth_mode_rejects_unlisted_hosts() {
    let app = open_app(&[
        ("AXL_UI_AUTH", "none"),
        ("AXL_BIND", "0.0.0.0:7420"),
        ("AXL_ALLOWED_HOSTS", "axle.internal"),
    ])
    .await;
    for path in [
        "/ui/",
        "/ui/board",
        "/ui/live",
        "/ui/login",
        "/ui/static/app.css",
    ] {
        for host in ["evil.example", "evil.example:7420", "0.0.0.0:7420"] {
            let page = app.send(get_host(path, host, None)).await;
            assert_eq!(
                page.status,
                StatusCode::MISDIRECTED_REQUEST,
                "{path} {host}"
            );
            assert!(page.set_cookie.is_none(), "no session for {host}");
        }
    }
    // No Host header at all is rejected too.
    let page = app.get("/ui/", None).await;
    assert_eq!(page.status, StatusCode::MISDIRECTED_REQUEST);
    for host in [
        "axle.internal",
        "axle.internal:443",
        "[::1]:7420",
        "localhost",
    ] {
        let page = app.send(get_host("/ui/board", host, None)).await;
        assert_eq!(page.status, StatusCode::OK, "{host}");
    }
}

#[tokio::test]
async fn secret_mode_still_requires_login_for_any_host() {
    let app = app().await;
    assert_eq!(app.state.config.ui_auth, UiAuth::Secret(SECRET.into()));
    // The host allowlist only applies without sign-in; the login wall stays.
    let page = app
        .send(get_host("/ui/board", "axle.example.com", None))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    assert_eq!(page.location.as_deref(), Some("/ui/login"));
    let cookie = app.login().await;
    let page = app
        .send(get_host("/ui/board", "axle.example.com", Some(&cookie)))
        .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(select_texts(&page, "form.logout button"), ["Log out"]);
}
