//! The vendored and own static files, embedded in the binary and served under `/ui/static/`.
//!
//! Each file is served at two URLs:
//! - its hashed name, `app.<hash>.css`, which pages link to ([`url`]). The hash is of the
//!   bytes, so the URL changes exactly when the file does, and the response is cached as
//!   `immutable` for a year;
//! - its plain name, `app.css`, for pages rendered by an older server and bookmarks, with
//!   `no-cache` and an `ETag`, so a browser revalidates it and gets a 304 while it is unchanged.
//!
//! A hashed name whose hash is not the current one (a page from before an upgrade) gets the
//! current bytes with `no-cache`, never cached as immutable under the old name.
//!
//! A stylesheet links the files it uses by their plain names, quoted and relative
//! (`url("fonts/manrope-latin.woff2")`); they are rewritten to the hashed names before the
//! stylesheet itself is hashed ([`link_hashed`]), so a font change changes the CSS URL too.
//!
//! The React bundle (`ui/dist`, copied by `build.rs`) is served under `react/`: `react/app.js`,
//! `react/app.css` and the files Vite emits beside them; its stylesheet links them as
//! `url(./<file>)`, rewritten the same way. Without a build it is a stub ([`REACT_BUILT`]).

use std::borrow::Cow;
use std::sync::LazyLock;

use bytes::Bytes;

use axum::extract::Path;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

/// Hex characters of the SHA-256 digest in a hashed file name.
const HASH_LEN: usize = 10;

/// `Cache-Control` for a hashed URL: its bytes never change.
pub const IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// One embedded file.
struct Asset {
    name: &'static str,
    content_type: &'static str,
    /// The embedded bytes, or for a stylesheet the bytes with its links hashed.
    body: Bytes,
    /// `<stem>.<hash>.<ext>`.
    hashed: String,
    /// A strong validator over the bytes, quoted.
    etag: String,
}

const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const SVG: &str = "image/svg+xml";
const PNG: &str = "image/png";

/// `(name, content type, bytes)`. A name may sit in a folder (`brand/favicon.svg`); the hash
/// goes into its file name. Text and images alike are bytes.
const FILES: [(&str, &str, &[u8]); 28] = [
    (
        "htmx.min.js",
        JS,
        include_bytes!("../../static/htmx.min.js"),
    ),
    (
        "htmx-ext-sse.js",
        JS,
        include_bytes!("../../static/htmx-ext-sse.js"),
    ),
    (
        "htmx-ext-preload.js",
        JS,
        include_bytes!("../../static/htmx-ext-preload.js"),
    ),
    ("app.js", JS, include_bytes!("../../static/app.js")),
    ("picker.js", JS, include_bytes!("../../static/picker.js")),
    (
        "settings.js",
        JS,
        include_bytes!("../../static/settings.js"),
    ),
    ("app.css", CSS, include_bytes!("../../static/app.css")),
    // uPlot (MIT, static/uplot.LICENSE; vendored by scripts/vendor-static.sh): the Metrics
    // page's charts, which charts.js draws.
    (
        "uplot.min.js",
        JS,
        include_bytes!("../../static/uplot.min.js"),
    ),
    (
        "uplot.min.css",
        CSS,
        include_bytes!("../../static/uplot.min.css"),
    ),
    ("charts.js", JS, include_bytes!("../../static/charts.js")),
    // SortableJS (MIT, static/sortable.LICENSE; vendored by scripts/vendor-static.sh): drag to
    // reorder in the board's Queue view, which queue.js drives.
    (
        "sortable.min.js",
        JS,
        include_bytes!("../../static/sortable.min.js"),
    ),
    ("queue.js", JS, include_bytes!("../../static/queue.js")),
    ("chat.js", JS, include_bytes!("../../static/chat.js")),
    // The task Timeline panel's zoomable SVG chart, hand-written (no library).
    (
        "timeline.js",
        JS,
        include_bytes!("../../static/timeline.js"),
    ),
    // highlight.js (BSD-3-Clause, static/highlight.LICENSE; vendored by
    // scripts/vendor-static.sh): syntax colours for markdown code blocks, which code.js applies.
    (
        "highlight.min.js",
        JS,
        include_bytes!("../../static/highlight.min.js"),
    ),
    ("code.js", JS, include_bytes!("../../static/code.js")),
    // Manrope, headings only (SIL OFL 1.1, static/fonts/OFL.txt; vendored by
    // scripts/vendor-static.sh).
    (
        "fonts/manrope-latin.woff2",
        "font/woff2",
        include_bytes!("../../static/fonts/manrope-latin.woff2"),
    ),
    // The brand (static/brand/NOTICE.md: HivePipe and Reyem Tech marks, used with
    // permission, vendored by scripts/vendor-brand.sh).
    (
        "brand/axle-icon-color.svg",
        SVG,
        include_bytes!("../../static/brand/axle-icon-color.svg"),
    ),
    (
        "brand/axle-icon-reversed.svg",
        SVG,
        include_bytes!("../../static/brand/axle-icon-reversed.svg"),
    ),
    (
        "brand/favicon.svg",
        SVG,
        include_bytes!("../../static/brand/favicon.svg"),
    ),
    (
        "brand/favicon.ico",
        "image/x-icon",
        include_bytes!("../../static/brand/favicon.ico"),
    ),
    (
        "brand/favicon-32.png",
        PNG,
        include_bytes!("../../static/brand/favicon-32.png"),
    ),
    (
        "brand/apple-touch-icon.png",
        PNG,
        include_bytes!("../../static/brand/apple-touch-icon.png"),
    ),
    (
        "brand/pwa-192.png",
        PNG,
        include_bytes!("../../static/brand/pwa-192.png"),
    ),
    (
        "brand/pwa-512.png",
        PNG,
        include_bytes!("../../static/brand/pwa-512.png"),
    ),
    (
        "brand/pwa-maskable-512.png",
        PNG,
        include_bytes!("../../static/brand/pwa-maskable-512.png"),
    ),
    (
        "brand/reyem-tech-official-light.svg",
        SVG,
        include_bytes!("../../static/brand/reyem-tech-official-light.svg"),
    ),
    (
        "brand/reyem-tech-official-dark.svg",
        SVG,
        include_bytes!("../../static/brand/reyem-tech-official-dark.svg"),
    ),
];

// `REACT_BUILT` and `REACT_FILES`, written by build.rs.
include!(concat!(env!("OUT_DIR"), "/ui_files.rs"));

/// Every embedded file: the classic ones, then the React bundle.
fn all_files() -> impl Iterator<Item = &'static (&'static str, &'static str, &'static [u8])> {
    FILES.iter().chain(REACT_FILES.iter())
}

static ASSETS: LazyLock<Vec<Asset>> = LazyLock::new(|| {
    // Everything a stylesheet may link first, then the stylesheets with those links hashed.
    let mut assets: Vec<Asset> = all_files()
        .filter(|f| f.1 != CSS)
        .map(|&(name, content_type, body)| Asset::new(name, content_type, Bytes::from_static(body)))
        .collect();
    for &(name, content_type, body) in all_files().filter(|f| f.1 == CSS) {
        let dir = name.rsplit_once('/').map_or("", |(d, _)| d);
        let linked = match link_hashed(body, dir, &assets) {
            Cow::Borrowed(b) => Bytes::from_static(b),
            Cow::Owned(v) => Bytes::from(v),
        };
        assets.push(Asset::new(name, content_type, linked));
    }
    assets
});

impl Asset {
    fn new(name: &'static str, content_type: &'static str, body: Bytes) -> Self {
        let digest = Sha256::digest(&body);
        Asset {
            name,
            content_type,
            hashed: hashed_name(name, &content_hash(&body)),
            etag: format!("\"{}\"", hex(&digest[..12])),
            body,
        }
    }
}

/// `css` with each `url("<name>")` (or Vite's `url(./<name>)`) of an asset in `linked`
/// pointing at its hashed name instead. Names are relative to the stylesheet's folder `dir`
/// under `/ui/static/` (`""` for the classic `app.css`, `react` for the bundle's).
fn link_hashed(css: &'static [u8], dir: &str, linked: &[Asset]) -> Cow<'static, [u8]> {
    let Ok(text) = std::str::from_utf8(css) else {
        return Cow::Borrowed(css);
    };
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut out = Cow::Borrowed(text);
    for a in linked {
        let (Some(name), Some(hashed)) = (
            a.name.strip_prefix(prefix.as_str()),
            a.hashed.strip_prefix(prefix.as_str()),
        ) else {
            continue;
        };
        for (plain, to) in [
            (format!("url(\"{name}\")"), format!("url(\"{hashed}\")")),
            (format!("url(./{name})"), format!("url(./{hashed})")),
        ] {
            if out.contains(&plain) {
                out = Cow::Owned(out.replace(&plain, &to));
            }
        }
    }
    match out {
        Cow::Borrowed(_) => Cow::Borrowed(css),
        Cow::Owned(s) => Cow::Owned(s.into_bytes()),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The first [`HASH_LEN`] hex characters of the SHA-256 of `bytes`.
pub fn content_hash(bytes: &[u8]) -> String {
    let mut h = hex(&Sha256::digest(bytes)[..HASH_LEN.div_ceil(2)]);
    h.truncate(HASH_LEN);
    h
}

/// `app.css` with hash `h` is `app.h.css`: the hash goes before the last extension of the
/// file name (`brand/favicon.svg` → `brand/favicon.h.svg`; a dot in a folder is not one).
fn hashed_name(name: &str, hash: &str) -> String {
    let file = name.rsplit_once('/').map_or(name, |(_, f)| f);
    match file.contains('.').then(|| name.rsplit_once('.')).flatten() {
        Some((stem, ext)) => format!("{stem}.{hash}.{ext}"),
        None => format!("{name}.{hash}"),
    }
}

/// The URL pages link to for the embedded file `name` (`app.css` →
/// `/ui/static/app.<hash>.css`). An unknown name gets its plain URL, which 404s.
pub fn url(name: &str) -> String {
    match ASSETS.iter().find(|a| a.name == name) {
        Some(a) => format!("/ui/static/{}", a.hashed),
        None => format!("/ui/static/{name}"),
    }
}

/// The plain name a hashed-looking `file` refers to: `app.0123456789.css` → `app.css`.
fn unhashed(file: &str) -> Option<String> {
    let (rest, ext) = file.rsplit_once('.')?;
    let (stem, hash) = rest.rsplit_once('.')?;
    (hash.len() == HASH_LEN && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| format!("{stem}.{ext}"))
}

/// `GET /ui/static/{*file}`.
pub(super) async fn asset(Path(file): Path<String>, headers: HeaderMap) -> Response {
    let (asset, immutable) = match ASSETS.iter().find(|a| a.hashed == file) {
        Some(a) => (a, true),
        None => {
            let plain = unhashed(&file);
            let name = plain.as_deref().unwrap_or(&file);
            match ASSETS.iter().find(|a| a.name == name) {
                Some(a) => (a, false),
                None => return StatusCode::NOT_FOUND.into_response(),
            }
        }
    };
    serve(asset, immutable, &headers)
}

/// `GET /favicon.ico`, which browsers ask for at the root whatever the page links: the
/// brand's `.ico`, revalidated like a plain asset name.
pub(super) async fn favicon(headers: HeaderMap) -> Response {
    match ASSETS.iter().find(|a| a.name == "brand/favicon.ico") {
        Some(a) => serve(a, false, &headers),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `asset`'s bytes with its type and validator: `immutable` for its hashed URL, otherwise
/// `no-cache`, and a 304 when `If-None-Match` names its current ETag.
fn serve(asset: &Asset, immutable: bool, headers: &HeaderMap) -> Response {
    let cache = [
        (
            header::CACHE_CONTROL,
            if immutable { IMMUTABLE } else { "no-cache" },
        ),
        (header::ETAG, asset.etag.as_str()),
    ];
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == asset.etag);
    if fresh {
        return (StatusCode::NOT_MODIFIED, cache).into_response();
    }
    (
        cache,
        [(header::CONTENT_TYPE, asset.content_type)],
        asset.body.clone(),
    )
        .into_response()
}

/// The installable web app's manifest: the name, the start page, the brand colours and the
/// icons at their hashed URLs.
#[derive(askama::Template)]
#[template(path = "manifest.webmanifest", escape = "none")]
struct Manifest;

/// `GET /ui/manifest.webmanifest`. Signed out too: a browser fetches the manifest without
/// credentials.
pub(super) async fn manifest() -> Response {
    use askama::Template;
    match Manifest.render() {
        Ok(body) => (
            [
                (header::CONTENT_TYPE, "application/manifest+json"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            body,
        )
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_follows_the_bytes() {
        let a = content_hash(b"body { color: red }");
        assert_eq!(a.len(), HASH_LEN);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(a, content_hash(b"body { color: red }"));
        assert_ne!(a, content_hash(b"body { color: blue }"));
    }

    #[test]
    fn hashed_names_round_trip() {
        assert_eq!(hashed_name("app.css", "0123456789"), "app.0123456789.css");
        assert_eq!(
            hashed_name("htmx.min.js", "abcdef0123"),
            "htmx.min.abcdef0123.js"
        );
        assert_eq!(
            unhashed("htmx.min.abcdef0123.js").as_deref(),
            Some("htmx.min.js")
        );
        assert_eq!(unhashed("htmx.min.js"), None);
        assert_eq!(unhashed("app.zzzzzzzzzz.css"), None);
    }

    #[test]
    fn urls_carry_the_current_hash() {
        for &(name, ty, body) in all_files() {
            // A stylesheet's hash is of its served bytes, links hashed.
            let served = ASSETS.iter().find(|a| a.name == name).unwrap();
            if ty != CSS {
                assert_eq!(&served.body[..], body, "{name}");
            }
            let hash = content_hash(&served.body);
            assert_eq!(
                url(name),
                format!("/ui/static/{}", hashed_name(name, &hash))
            );
        }
        assert_eq!(url("nope.js"), "/ui/static/nope.js");
    }

    #[test]
    fn the_stylesheet_links_the_font_by_its_hashed_name() {
        let raw = std::str::from_utf8(include_bytes!("../../static/app.css")).unwrap();
        assert!(raw.contains(r#"url("fonts/manrope-latin.woff2")"#));
        let css = ASSETS.iter().find(|a| a.name == "app.css").unwrap();
        let css = std::str::from_utf8(&css.body).unwrap();
        let font = url("fonts/manrope-latin.woff2");
        let hashed = font.trim_start_matches("/ui/static/");
        assert!(
            unhashed(hashed).as_deref() == Some("fonts/manrope-latin.woff2"),
            "{font}"
        );
        assert!(
            css.contains(&format!(r#"url("{hashed}") format("woff2")"#)),
            "{font}"
        );
        assert!(!css.contains(r#"url("fonts/manrope-latin.woff2")"#));
        // Only the link changed.
        assert_eq!(
            css.replace(hashed, "fonts/manrope-latin.woff2"),
            raw,
            "the rest of the stylesheet is served unchanged"
        );
    }

    #[test]
    fn the_react_bundle_is_served_with_its_links_hashed() {
        for name in ["react/app.js", "react/app.css"] {
            let hashed = url(name);
            assert!(unhashed(hashed.trim_start_matches("/ui/static/")).as_deref() == Some(name));
        }
        let css = ASSETS.iter().find(|a| a.name == "react/app.css").unwrap();
        let css = std::str::from_utf8(&css.body).unwrap();
        for a in ASSETS
            .iter()
            .filter(|a| a.name.starts_with("react/") && a.content_type != CSS)
        {
            let file = a.name.trim_start_matches("react/");
            assert!(
                !css.contains(&format!("url(./{file})")),
                "{file} linked unhashed"
            );
            if css.contains(a.hashed.trim_start_matches("react/")) {
                assert!(css.contains(&format!("url(./{})", a.hashed.trim_start_matches("react/"))));
            }
        }
        // Built, the stylesheet links its font (Manrope) by the hashed name.
        if REACT_BUILT && css.contains("manrope") {
            assert!(css.contains(
                url("react/manrope-latin.woff2").trim_start_matches("/ui/static/react/")
            ));
        }
    }

    #[test]
    fn folders_keep_their_dots_out_of_the_hash() {
        assert_eq!(
            hashed_name("brand/favicon.svg", "0123456789"),
            "brand/favicon.0123456789.svg"
        );
        assert_eq!(
            hashed_name("v1.2/LICENSE", "0123456789"),
            "v1.2/LICENSE.0123456789"
        );
        assert_eq!(
            unhashed("brand/favicon.0123456789.svg").as_deref(),
            Some("brand/favicon.svg")
        );
    }

    #[tokio::test]
    async fn byte_bodies_are_served_unchanged_with_their_type() {
        use http_body_util::BodyExt;
        for (name, ty, body) in [
            (
                "brand/favicon.ico",
                "image/x-icon",
                include_bytes!("../../static/brand/favicon.ico").as_slice(),
            ),
            (
                "brand/pwa-512.png",
                "image/png",
                include_bytes!("../../static/brand/pwa-512.png").as_slice(),
            ),
            (
                "brand/favicon.svg",
                "image/svg+xml",
                include_bytes!("../../static/brand/favicon.svg").as_slice(),
            ),
            (
                "fonts/manrope-latin.woff2",
                "font/woff2",
                include_bytes!("../../static/fonts/manrope-latin.woff2").as_slice(),
            ),
        ] {
            // Binary: not UTF-8 text (a PNG starts with 0x89).
            if ty == "image/png" {
                assert!(std::str::from_utf8(body).is_err());
            }
            if ty == "font/woff2" {
                assert_eq!(&body[..4], b"wOF2", "{name}");
            }
            let hashed = url(name).trim_start_matches("/ui/static/").to_string();
            let res = asset(Path(hashed), HeaderMap::new()).await;
            assert_eq!(res.status(), StatusCode::OK, "{name}");
            assert_eq!(res.headers()[header::CONTENT_TYPE], ty, "{name}");
            assert_eq!(res.headers()[header::CACHE_CONTROL], IMMUTABLE, "{name}");
            let got = res.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&got[..], body, "{name}");
        }
    }

    #[test]
    fn the_manifest_renders_valid_json_with_hashed_icons() {
        use askama::Template;
        let json: serde_json::Value = serde_json::from_str(&Manifest.render().unwrap()).unwrap();
        assert_eq!(json["start_url"], "/ui/");
        let icons = json["icons"].as_array().unwrap();
        assert!(icons.iter().any(|i| i["purpose"] == "maskable"));
        for icon in icons {
            let src = icon["src"].as_str().unwrap();
            assert!(
                unhashed(src.trim_start_matches("/ui/static/")).is_some(),
                "{src}"
            );
        }
    }
}
