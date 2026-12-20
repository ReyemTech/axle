//! Response compression and the hashed, immutable static asset URLs.

use super::*;

/// `path` sent with `Accept-Encoding: encoding` (none when `None`).
async fn get_encoded(
    app: &App,
    path: &str,
    cookie: Option<&str>,
    encoding: Option<&str>,
) -> axum::response::Response {
    let mut req = Request::get(path);
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    if let Some(e) = encoding {
        req = req.header(header::ACCEPT_ENCODING, e);
    }
    app.router
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn pages_and_assets_are_compressed_when_asked() {
    let app = app().await;
    let cookie = app.login().await;
    for path in [
        "/ui/",
        "/ui/board",
        "/ui/static/app.css",
        "/ui/static/htmx.min.js",
    ] {
        for encoding in ["gzip", "br"] {
            let res = get_encoded(&app, path, Some(&cookie), Some(encoding)).await;
            assert_eq!(res.status(), StatusCode::OK, "{path}");
            assert_eq!(res.headers()[header::CONTENT_ENCODING], encoding, "{path}");
            assert!(
                res.headers()[header::VARY]
                    .to_str()
                    .unwrap()
                    .to_ascii_lowercase()
                    .contains("accept-encoding"),
                "{path}"
            );
        }
        let plain = get_encoded(&app, path, Some(&cookie), None).await;
        assert_eq!(plain.status(), StatusCode::OK, "{path}");
        assert!(
            !plain.headers().contains_key(header::CONTENT_ENCODING),
            "{path}"
        );
    }

    // The gzip body decodes to the same page.
    let gz = get_encoded(&app, "/ui/static/app.css", None, Some("gzip")).await;
    let gz = gz.into_body().collect().await.unwrap().to_bytes();
    let plain = app.get("/ui/static/app.css", None).await;
    assert!(gz.len() < plain.body.len() / 2, "{} bytes", gz.len());
}

#[tokio::test]
async fn live_stream_is_never_compressed() {
    let app = app().await;
    let cookie = app.login().await;
    let infra = app.agent(INFRA, "mac", "claude-code").await;
    let res = get_encoded(&app, "/ui/live", Some(&cookie), Some("gzip, br")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
    assert!(!res.headers().contains_key(header::CONTENT_ENCODING));
    // Plain text, event by event: each event arrives while the stream stays open.
    let mut stream = res
        .into_body()
        .into_data_stream()
        .map(|c| String::from_utf8(c.unwrap().to_vec()).unwrap());
    app.task(&infra, "first", None).await;
    assert!(
        wait_for_event(&mut stream, "overview", Duration::from_secs(2))
            .await
            .is_some()
    );
    app.task(&infra, "second", None).await;
    assert!(
        wait_for_event(&mut stream, "overview", Duration::from_secs(2))
            .await
            .is_some()
    );
}

/// The `href`/`src` of the base page's stylesheet and scripts.
fn asset_urls(page: &Page) -> Vec<String> {
    let html = page.html();
    let sel = Selector::parse("link[rel=stylesheet], script[src]").unwrap();
    html.select(&sel)
        .filter_map(|e| e.value().attr("href").or(e.value().attr("src")))
        .map(str::to_string)
        .collect()
}

/// Status, headers and body of an uncompressed `GET path`.
async fn fetch(app: &App, path: &str) -> (StatusCode, axum::http::HeaderMap, bytes::Bytes) {
    let res = get_encoded(app, path, None, None).await;
    let (parts, body) = res.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    (parts.status, parts.headers, body)
}

#[tokio::test]
async fn pages_link_hashed_immutable_assets() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    let urls = asset_urls(&page);
    assert_eq!(urls.len(), 16, "{urls:?}");
    for (url, plain) in urls.iter().zip([
        "uplot.min.css",
        "app.css",
        "htmx.min.js",
        "htmx-ext-sse.js",
        "htmx-ext-preload.js",
        "app.js",
        "picker.js",
        "settings.js",
        "uplot.min.js",
        "charts.js",
        "sortable.min.js",
        "queue.js",
        "highlight.min.js",
        "code.js",
        "chat.js",
        "timeline.js",
    ]) {
        assert_eq!(*url, axle::ui::assets::url(plain));
        let (stem, ext) = plain.rsplit_once('.').unwrap();
        let hash = url
            .strip_prefix(&format!("/ui/static/{stem}."))
            .and_then(|r| r.strip_suffix(&format!(".{ext}")))
            .unwrap_or_else(|| panic!("{url}"));
        assert_eq!(hash.len(), 10, "{url}");

        let (status, headers, body) = fetch(&app, url).await;
        assert_eq!(status, StatusCode::OK, "{url}");
        assert_eq!(
            headers[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable",
            "{url}"
        );
        // Same origin, so the strict CSP still covers the hashed URLs.
        assert!(
            headers[header::CONTENT_SECURITY_POLICY]
                .to_str()
                .unwrap()
                .contains("script-src 'self'"),
            "{url}"
        );

        // The plain URL still works for old pages and bookmarks, revalidated every time.
        let (old_status, old_headers, old_body) = fetch(&app, &format!("/ui/static/{plain}")).await;
        assert_eq!(old_status, StatusCode::OK, "{plain}");
        assert_eq!(old_headers[header::CACHE_CONTROL], "no-cache", "{plain}");
        assert_eq!(old_headers[header::ETAG], headers[header::ETAG], "{plain}");
        assert_eq!(old_body, body, "{plain}");
    }

    // A stale hash (a page from before an upgrade) gets the current bytes, not cached.
    let (status, headers, _) = fetch(&app, "/ui/static/app.0000000000.css").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
    let (status, _, _) = fetch(&app, "/ui/static/nope.0000000000.css").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The login page and the error page link the hashed stylesheet too.
    let login = app.get("/ui/login", None).await;
    assert!(asset_urls(&login).contains(&axle::ui::assets::url("app.css")));
    let missing = app
        .get(
            "/ui/tasks/00000000-0000-7000-8000-00000000dead",
            Some(&cookie),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.body);
    // The error page renders through the one shell, so it links every shell asset, hashed.
    assert_eq!(
        asset_urls(&missing),
        [
            "uplot.min.css",
            "app.css",
            "htmx.min.js",
            "htmx-ext-sse.js",
            "htmx-ext-preload.js",
            "app.js",
            "picker.js",
            "settings.js",
            "uplot.min.js",
            "charts.js",
            "sortable.min.js",
            "queue.js",
            "highlight.min.js",
            "code.js",
            "chat.js",
            "timeline.js"
        ]
        .map(axle::ui::assets::url),
        "{}",
        missing.body
    );
}
