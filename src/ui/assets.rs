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
    body: &'static str,
    /// `<stem>.<hash>.<ext>`.
    hashed: String,
    /// A strong validator over the bytes, quoted.
    etag: String,
}

const FILES: [(&str, &str, &str); 6] = [
    (
        "htmx.min.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/htmx.min.js"),
    ),
    (
        "htmx-ext-sse.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/htmx-ext-sse.js"),
    ),
    (
        "htmx-ext-preload.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/htmx-ext-preload.js"),
    ),
    (
        "app.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/app.js"),
    ),
    (
        "picker.js",
        "text/javascript; charset=utf-8",
        include_str!("../../static/picker.js"),
    ),
    (
        "app.css",
        "text/css; charset=utf-8",
        include_str!("../../static/app.css"),
    ),
];

static ASSETS: LazyLock<Vec<Asset>> = LazyLock::new(|| {
    FILES
        .iter()
        .map(|&(name, content_type, body)| {
            let digest = Sha256::digest(body.as_bytes());
            let etag = format!("\"{}\"", hex(&digest[..12]));
            Asset {
                name,
                content_type,
                body,
                hashed: hashed_name(name, &content_hash(body.as_bytes())),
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

/// `app.css` with hash `h` is `app.h.css`: the hash goes before the last extension.
fn hashed_name(name: &str, hash: &str) -> String {
    match name.rsplit_once('.') {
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

/// `GET /ui/static/{file}`.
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
            let hash = content_hash(body.as_bytes());
            assert_eq!(
                url(name),
                format!("/ui/static/{}", hashed_name(name, &hash))
            );
        }
        assert_eq!(url("nope.js"), "/ui/static/nope.js");
    }
}
