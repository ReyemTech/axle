//! The brand: favicon, installable manifest, the logo in the top bar and the Reyem Tech
//! endorsement on the signed-out pages (static/brand/NOTICE.md).

use super::*;

/// `path`'s status, headers and raw bytes (images are not UTF-8, so not `App::get`).
async fn raw(app: &App, path: &str, encoding: Option<&str>) -> axum::response::Response {
    let mut req = Request::get(path);
    if let Some(e) = encoding {
        req = req.header(header::ACCEPT_ENCODING, e);
    }
    app.router
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// No sign-in, one allowed host name (`axle.internal`).
const OPEN: &[(&str, &str)] = &[
    ("AXL_UI_AUTH", "none"),
    ("AXL_BIND", "0.0.0.0:7420"),
    ("AXL_ALLOWED_HOSTS", "axle.internal"),
];

fn one_attr(page: &Page, css: &str, name: &str) -> String {
    let all = page.attrs(css, name);
    assert_eq!(all.len(), 1, "{css}: {all:?}");
    all.into_iter().next().unwrap()
}

#[tokio::test]
async fn the_shell_links_the_icons_the_manifest_and_the_theme_colour() {
    let app = app().await;
    let cookie = app.login().await;
    for page in [
        app.get("/ui/", Some(&cookie)).await,
        app.get("/ui/login", None).await,
    ] {
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let icons = page.attrs("link[rel=icon]", "href");
        assert_eq!(icons.len(), 2, "{icons:?}");
        assert!(icons[0].starts_with("/ui/static/brand/favicon.") && icons[0].ends_with(".svg"));
        assert!(icons[1].starts_with("/ui/static/brand/favicon-32.") && icons[1].ends_with(".png"));
        assert_eq!(
            page.attrs("link[rel=icon][type='image/svg+xml']", "href")
                .len(),
            1
        );
        let touch = one_attr(&page, "link[rel=apple-touch-icon]", "href");
        assert!(
            touch.starts_with("/ui/static/brand/apple-touch-icon."),
            "{touch}"
        );
        assert_eq!(
            one_attr(&page, "link[rel=manifest]", "href"),
            "/ui/manifest.webmanifest"
        );
        assert_eq!(
            one_attr(&page, "meta[name=theme-color]", "content"),
            "#10243B"
        );
        // Every linked icon is served, as an image.
        for href in icons.iter().chain([&touch]) {
            let res = raw(&app, href, None).await;
            assert_eq!(res.status(), StatusCode::OK, "{href}");
            assert!(
                res.headers()[header::CONTENT_TYPE]
                    .to_str()
                    .unwrap()
                    .starts_with("image/"),
                "{href}"
            );
        }
    }
}

#[tokio::test]
async fn the_manifest_is_json_with_icons_and_the_brand_colours() {
    let app = app().await;
    // Signed out: browsers fetch the manifest without credentials.
    let res = raw(&app, "/ui/manifest.webmanifest", None).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers()[header::CONTENT_TYPE],
        "application/manifest+json"
    );
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["name"], "axle");
    assert_eq!(json["start_url"], "/ui/");
    assert_eq!(json["theme_color"], "#10243B");
    assert_eq!(json["background_color"], "#F3F5F8");
    let icons = json["icons"].as_array().unwrap();
    assert!(icons.iter().any(|i| i["purpose"] == "maskable"));
    assert!(icons.iter().any(|i| i["sizes"] == "192x192"));
    assert!(icons.iter().any(|i| i["sizes"] == "512x512"));
    for icon in icons {
        let src = icon["src"].as_str().unwrap();
        let res = raw(&app, src, None).await;
        assert_eq!(res.status(), StatusCode::OK, "{src}");
        assert_eq!(
            res.headers()[header::CONTENT_TYPE],
            icon["type"].as_str().unwrap()
        );
        assert_eq!(
            res.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable",
            "{src} is a hashed URL"
        );
    }
}

#[tokio::test]
async fn favicon_ico_is_served_at_the_root() {
    let app = app().await;
    let res = raw(&app, "/favicon.ico", None).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "image/x-icon");
    assert_eq!(res.headers()[header::CACHE_CONTROL], "no-cache");
    let body = res.into_body().collect().await.unwrap().to_bytes();
    // An ICO header: reserved 0, type 1.
    assert_eq!(&body[..4], &[0, 0, 1, 0]);
}

#[tokio::test]
async fn favicon_ico_keeps_the_host_check() {
    let app = open_app(OPEN).await;
    let ok = app
        .router
        .clone()
        .oneshot(get_host("/favicon.ico", "axle.internal", None))
        .await
        .unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    let rebound = app
        .router
        .clone()
        .oneshot(get_host("/favicon.ico", "evil.example", None))
        .await
        .unwrap();
    assert_eq!(rebound.status(), StatusCode::MISDIRECTED_REQUEST);
}

#[tokio::test]
async fn images_are_never_compressed_but_svg_is() {
    let app = app().await;
    for name in ["favicon-32.png", "pwa-512.png", "favicon.ico"] {
        let path = format!("/ui/static/brand/{name}");
        let res = raw(&app, &path, Some("gzip, br")).await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
        assert!(
            !res.headers().contains_key(header::CONTENT_ENCODING),
            "{path}"
        );
    }
    let res = raw(&app, "/favicon.ico", Some("gzip")).await;
    assert!(!res.headers().contains_key(header::CONTENT_ENCODING));
    let svg = raw(
        &app,
        "/ui/static/brand/reyem-tech-official-light.svg",
        Some("gzip"),
    )
    .await;
    assert_eq!(svg.headers()[header::CONTENT_ENCODING], "gzip");
}

#[tokio::test]
async fn svg_images_get_their_own_policy_and_pages_keep_theirs() {
    let app = app().await;
    let svg = raw(&app, "/ui/static/brand/reyem-tech-official-dark.svg", None).await;
    let csp = svg.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.starts_with("default-src 'none'"), "{csp}");
    assert!(!csp.contains("script-src"), "{csp}");
    let page = raw(&app, "/ui/login", None).await;
    assert!(
        page.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .starts_with("default-src 'self'; script-src 'self'; style-src 'self'")
    );
}

#[tokio::test]
async fn the_top_bar_shows_the_logo_named_by_the_wordmark() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    let doc = page.html();
    let brand = Selector::parse("header.topbar a.brand").unwrap();
    let link = doc.select(&brand).next().expect("brand link");
    assert_eq!(link.value().attr("href"), Some("/ui/"));
    // The accessible name is the live wordmark; the symbol beside it is decorative.
    assert_eq!(link.text().collect::<String>().trim(), "axle");
    let svg = Selector::parse("svg.logo").unwrap();
    let logo = link.select(&svg).next().expect("inline logo");
    assert_eq!(logo.value().attr("aria-hidden"), Some("true"));
    assert_eq!(logo.value().attr("data-variant"), Some("reversed"));
    let route = Selector::parse("path.logo-route").unwrap();
    let accent = Selector::parse("path.logo-accent").unwrap();
    assert_eq!(logo.select(&route).count(), 6);
    assert_eq!(logo.select(&accent).count(), 3);
    // Colours come from CSS, so the symbol follows the theme: no fill in the markup.
    assert!(!logo.html().contains("fill=\""), "{}", logo.html());
    assert!(!page.body.contains("brand-mark"));
}

#[tokio::test]
async fn the_logo_paths_are_the_brand_files_paths() {
    let app = app().await;
    let page = app.get("/ui/login", None).await;
    let brand = include_str!("../../static/brand/axle-icon-color.svg");
    let d = Selector::parse("svg.logo path").unwrap();
    let doc = page.html();
    let paths: Vec<_> = doc
        .select(&d)
        .map(|p| p.value().attr("d").unwrap().to_string())
        .collect();
    assert_eq!(paths.len(), 9);
    for path in paths {
        assert!(brand.contains(&format!("d=\"{path}\"")), "{path}");
    }
    assert!(brand.contains("transform=\"translate(64 64) scale(1.873)\""));
    assert!(
        page.body
            .contains("transform=\"translate(64 64) scale(1.873)\"")
    );
}

#[tokio::test]
async fn login_and_error_pages_carry_the_endorsement() {
    let app = open_app(OPEN).await;
    let login = self::app().await.get("/ui/login", None).await;
    let error = app.send(get_host("/ui/", "evil.example", None)).await;
    assert_eq!(error.status, StatusCode::MISDIRECTED_REQUEST);
    for page in [login, error] {
        let text = select_texts(&page, ".endorsement");
        assert_eq!(text.len(), 1, "{}", page.body);
        assert!(
            text[0].starts_with('A') && text[0].ends_with("product"),
            "{text:?}"
        );
        let alts = page.attrs(".endorsement img", "alt");
        assert_eq!(alts, ["Reyem Tech", "Reyem Tech"]);
        let srcs = page.attrs(".endorsement img", "src");
        assert!(srcs[0].starts_with("/ui/static/brand/reyem-tech-official-light."));
        assert!(srcs[1].starts_with("/ui/static/brand/reyem-tech-official-dark."));
        for w in page.attrs(".endorsement img", "width") {
            assert!(w.parse::<u32>().unwrap() >= 120, "{w}");
        }
        // The page names the product in its own logo too.
        assert_eq!(select_texts(&page, ".brand-lg"), ["axle"]);
    }
}

#[tokio::test]
async fn signed_in_pages_have_no_endorsement() {
    let app = app().await;
    let cookie = app.login().await;
    let page = app.get("/ui/", Some(&cookie)).await;
    assert!(select_texts(&page, ".endorsement").is_empty());
}
