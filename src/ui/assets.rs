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

use std::sync::LazyLock;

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
    body: &'static [u8],
    /// `<stem>.<hash>.<ext>`.
    hashed: String,
    /// A strong validator over the bytes, quoted.
    etag: String,
}

const JS: &str = "text/javascript; charset=utf-8";
const SVG: &str = "image/svg+xml";
const PNG: &str = "image/png";

/// `(name, content type, bytes)`. A name may sit in a folder (`brand/favicon.svg`); the hash
/// goes into its file name. Text and images alike are bytes.
const FILES: [(&str, &str, &[u8]); 17] = [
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
        "app.css",
        "text/css; charset=utf-8",
        include_bytes!("../../static/app.css"),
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

static ASSETS: LazyLock<Vec<Asset>> = LazyLock::new(|| {
    FILES
        .iter()
        .map(|&(name, content_type, body)| {
            let digest = Sha256::digest(body);
            let etag = format!("\"{}\"", hex(&digest[..12]));
            Asset {
                name,
                content_type,
                body,
                hashed: hashed_name(name, &content_hash(body)),
                etag,
            }
        })
        .collect()
});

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
        asset.body,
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
        for (name, _, body) in FILES {
            let hash = content_hash(body);
            assert_eq!(
                url(name),
                format!("/ui/static/{}", hashed_name(name, &hash))
            );
        }
        assert_eq!(url("nope.js"), "/ui/static/nope.js");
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
        ] {
            // Binary: not UTF-8 text (a PNG starts with 0x89).
            if ty == "image/png" {
                assert!(std::str::from_utf8(body).is_err());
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
