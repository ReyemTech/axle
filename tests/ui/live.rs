//! Home's panel and the live stream (`/ui/live`), embedded assets and the stylesheet.

use super::*;

#[tokio::test]
async fn home_projects_and_agent_rows() {
    let app = app().await;
    let cookie = app.login().await;
    let _stale = app.agent(INFRA, "old-box", "codex").await;
    app.clock.advance(time::Duration::seconds(120));
    let mac = app.agent(INFRA, "mac", "claude-code").await;
    let _mac2 = app
        .agent("github.com/acme/web-app", "mac", "opencode")
        .await;
    let busy = app.task(&mac, "Busy with this", None).await;
    app.claim(&mac, busy.id).await;
    app.task(&mac, "Waiting 1", None).await;
    app.task(&mac, "Waiting 2", None).await;
    for importance in [Importance::Normal, Importance::Urgent] {
        app.state
            .messages
            .send(
                &Actor::Agent(mac.agent.id, mac.session.id),
                NewMessage {
                    to: Address::Human,
                    subject: Some("hi".into()),
                    body: "ping".into(),
                    importance,
                    reply_to: None,
                },
            )
            .await
            .unwrap();
    }

    let page = app.get("/ui/", Some(&cookie)).await;
    assert_eq!(page.status, StatusCode::OK);
    // One line per project: its counts by state in words, and its live agents.
    let infra = mac.agent.project_id.unwrap();
    let row = format!("#home-project-{infra}");
    let count = |word: &str| select_texts(&page, &format!("{row} [data-count={word}] .num"));
    assert_eq!(count("open"), ["2"]);
    assert_eq!(count("claimed"), ["1"]);
    assert_eq!(count("blocked"), ["0"]);
    assert_eq!(
        select_texts(&page, &format!("{row} .project-row-live")),
        ["live 1"]
    );
    assert_eq!(select_texts(&page, ".project-row").len(), 2);
    // Unread mail is counted on Activity's For you tab, not here.
    let activity = app.get("/ui/activity", Some(&cookie)).await;
    assert!(
        select_texts(&activity, "nav[aria-label='Activity views'] a")[0].contains("2 unread"),
        "{}",
        activity.body
    );

    let cards = select_texts(&page, ".agent");
    assert_eq!(cards.len(), 3, "{cards:?}");
    let mac_card = cards
        .iter()
        .find(|c| c.contains("claude-code") && c.contains("mac"))
        .unwrap();
    assert!(mac_card.contains("Busy with this"), "{mac_card}");
    assert!(mac_card.contains("acme › platform-infra"), "{mac_card}");

    // The panel fragment is what live updates fetch.
    let panel = app.get("/ui/home/panel", Some(&cookie)).await;
    assert_eq!(panel.status, StatusCode::OK);
    assert!(!panel.body.contains("<html"));
    assert_eq!(select_texts(&panel, ".home-agents .agent.is-live").len(), 2);
    // The stale agent waits behind a labelled toggle.
    assert_eq!(
        select_texts(&panel, ".home-stale > summary"),
        ["Show 1 stale"]
    );
}

#[tokio::test]
async fn live_stream_rerenders_changed_cards() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let parent = app.task(&infra, "Parent <one>", None).await;

    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/ui/live")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
    let mut stream = res
        .into_body()
        .into_data_stream()
        .map(|c| String::from_utf8(c.unwrap().to_vec()).unwrap());

    // A child change re-renders the parent's card (its progress) in place.
    app.task(&infra, "child", Some(parent.id)).await;
    let card = wait_for_event(
        &mut stream,
        &format!("task-{}", parent.id),
        Duration::from_secs(2),
    )
    .await
    .expect("parent card event");
    assert!(card.contains("0 of 1"), "{card}");
    assert!(!card.contains("<one>"), "{card}");
    let fragment = Html::parse_fragment(&card);
    let title = Selector::parse(".card-title").unwrap();
    assert_eq!(
        fragment
            .select(&title)
            .next()
            .unwrap()
            .text()
            .collect::<String>(),
        "Parent <one>"
    );
    assert!(
        card.contains(&format!("sse-swap=\"task-{}\"", parent.id)),
        "{card}"
    );
    assert!(
        wait_for_event(&mut stream, "overview", Duration::from_secs(2))
            .await
            .is_some()
    );

    // A top-level status change asks the board to re-fetch its columns.
    app.claim(&infra, parent.id).await;
    assert!(
        wait_for_event(&mut stream, "board", Duration::from_secs(2))
            .await
            .is_some()
    );
    let card = wait_for_event(
        &mut stream,
        &format!("task-{}", parent.id),
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    assert!(card.contains("data-status=\"claimed\""), "{card}");

    // Messages only refresh the overview.
    app.state
        .messages
        .send(
            &Actor::Human,
            NewMessage {
                to: Address::Agent(infra.agent.id),
                subject: None,
                body: "hi".into(),
                importance: Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    assert!(
        wait_for_event(&mut stream, "overview", Duration::from_secs(2))
            .await
            .is_some()
    );

    // The stream ends when the server shuts down.
    app.state.shutdown.trigger();
    let ended = tokio::time::timeout(Duration::from_secs(2), async {
        while stream.next().await.is_some() {}
    })
    .await;
    assert!(ended.is_ok(), "stream ended on shutdown");
}

#[tokio::test]
async fn static_assets_are_embedded() {
    let app = app().await;
    for (path, ty) in [
        ("/ui/static/htmx.min.js", "text/javascript"),
        ("/ui/static/htmx-ext-sse.js", "text/javascript"),
        ("/ui/static/app.js", "text/javascript"),
        ("/ui/static/app.css", "text/css"),
        ("/ui/static/brand/axle-icon-color.svg", "image/svg+xml"),
        ("/ui/static/brand/axle-icon-reversed.svg", "image/svg+xml"),
        ("/ui/static/brand/favicon.svg", "image/svg+xml"),
        ("/ui/static/brand/favicon.ico", "image/x-icon"),
        ("/ui/static/brand/favicon-32.png", "image/png"),
        ("/ui/static/brand/apple-touch-icon.png", "image/png"),
        ("/ui/static/brand/pwa-192.png", "image/png"),
        ("/ui/static/brand/pwa-512.png", "image/png"),
        ("/ui/static/brand/pwa-maskable-512.png", "image/png"),
        (
            "/ui/static/brand/reyem-tech-official-light.svg",
            "image/svg+xml",
        ),
        (
            "/ui/static/brand/reyem-tech-official-dark.svg",
            "image/svg+xml",
        ),
    ] {
        let res = app
            .router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        assert!(
            res.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with(ty),
            "{path}"
        );
        // Revalidation by content hash.
        let etag = res.headers()[header::ETAG].clone();
        let again = app
            .router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::IF_NONE_MATCH, etag)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED, "{path}");
    }
    let missing = app.get("/ui/static/nope.js", None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let missing = app.get("/ui/static/brand/nope.svg", None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn brand_assets_have_hashed_immutable_urls() {
    let app = app().await;
    for name in [
        "brand/favicon.svg",
        "brand/favicon.ico",
        "brand/pwa-maskable-512.png",
        "brand/reyem-tech-official-light.svg",
    ] {
        let url = axle::ui::assets::url(name);
        let (stem, ext) = name.rsplit_once('.').unwrap();
        let hash = url
            .strip_prefix(&format!("/ui/static/{stem}."))
            .and_then(|r| r.strip_suffix(&format!(".{ext}")))
            .unwrap_or_else(|| panic!("{url}"));
        assert_eq!(hash.len(), 10, "{url}");
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()), "{url}");
        let res = app
            .router
            .clone()
            .oneshot(Request::get(&url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{url}");
        assert_eq!(
            res.headers()[header::CACHE_CONTROL],
            axle::ui::assets::IMMUTABLE,
            "{url}"
        );
    }
}

/// Everything the stream sends until it ends (fails if it does not end within `wait`).
async fn drain_until_end(
    stream: &mut (impl futures_util::Stream<Item = String> + Unpin),
    wait: Duration,
) -> String {
    tokio::time::timeout(wait, async {
        let mut all = String::new();
        while let Some(chunk) = stream.next().await {
            all.push_str(&chunk);
        }
        all
    })
    .await
    .expect("the live stream ended")
}

#[tokio::test]
async fn live_stream_ends_on_logout() {
    let app = app().await;
    let cookie = app.login().await;
    let csrf = csrf_of(&app.get("/ui/", Some(&cookie)).await);
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let mut stream = open_live(&app, &cookie).await;

    let page = app
        .post_form("/ui/logout", Some(&cookie), &format!("csrf={csrf}"))
        .await;
    assert_eq!(page.status, StatusCode::SEE_OTHER);
    app.task(&infra, "secret plans", None).await;
    let sent = drain_until_end(&mut stream, Duration::from_secs(2)).await;
    assert!(!sent.contains("event: task-"), "{sent}");
    assert!(!sent.contains("secret plans"), "{sent}");
}

#[tokio::test]
async fn live_stream_ends_when_the_session_expires() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let mut stream = open_live(&app, &cookie).await;
    app.clock
        .advance(time::Duration::hours(12) + time::Duration::seconds(1));
    app.task(&infra, "after expiry", None).await;
    let sent = drain_until_end(&mut stream, Duration::from_secs(2)).await;
    assert!(!sent.contains("after expiry"), "{sent}");
}

#[test]
fn stylesheet_hides_hidden_elements() {
    // Search hides items with the `hidden` attribute; `display: grid` on cards and agent
    // cards would otherwise override the browser's own `[hidden]` rule.
    let css = include_str!("../../static/app.css");
    assert!(
        css.contains("[hidden] { display: none !important; }"),
        "app.css must force [hidden] to display: none"
    );
}

/// WCAG contrast ratio of two `#rrggbb` colours.
fn contrast(a: &str, b: &str) -> f64 {
    let lum = |hex: &str| {
        let c: Vec<f64> = (0..3)
            .map(|i| {
                let v =
                    f64::from(u8::from_str_radix(&hex[1 + 2 * i..3 + 2 * i], 16).unwrap()) / 255.0;
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            })
            .collect();
        0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
    };
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// The value of `--name` in the first (light theme) `:root` block.
fn light_token(css: &str, name: &str) -> String {
    let root = &css[css.find(":root {").unwrap()..];
    let root = &root[..root.find('}').unwrap()];
    let at = root.find(&format!("--{name}:")).unwrap();
    root[at..]
        .split(':')
        .nth(1)
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn stylesheet_polish() {
    let css = include_str!("../../static/app.css");
    // Light-theme status colours are readable small text on every surface.
    for token in ["ok", "warn", "danger", "muted", "accent"] {
        let fg = light_token(css, token);
        for bg in ["bg", "surface", "surface-2"] {
            let ratio = contrast(&fg, &light_token(css, bg));
            assert!(ratio >= 4.5, "--{token} on --{bg}: {ratio:.2}");
        }
    }
    // Five board columns fit a 1280 px window.
    assert!(css.contains("grid-auto-columns: minmax(220px, 1fr);"));
    // The compose form inside the reader is not pushed right.
    assert!(css.contains(".reader .compose { margin-left: 0; }"));
    // No coloured side-tab borders.
    // The drawer intentionally removes its right border to sit flush with the viewport.
    assert!(css.contains(".drawer {") && css.contains("border-right: 0;"));
    for side in ["border-left:", "border-left-color", "border-inline-start"] {
        assert!(!css.contains(side), "{side}");
    }
}

#[test]
fn live_updates_keep_subtasks_open() {
    let js = include_str!("../../static/app.js");
    assert!(js.contains("openCards") && js.contains("restoreOpen"));
    assert!(js.contains("htmx:afterSettle") && js.contains("htmx:sseMessage"));
}
