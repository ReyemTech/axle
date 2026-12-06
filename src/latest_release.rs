//! The latest published axl release, for "this axl is outdated" notices.
//!
//! One `HEAD` on `https://github.com/ReyemTech/axle/releases/latest` (not the API, so no
//! rate limit and no token): GitHub answers with a redirect whose `Location` ends in the
//! release tag (`…/releases/tag/v0.2.0`). The answer is cached in
//! `~/.axl/cache/latest-release.json` for 24 hours; a failed check is retried after an hour,
//! keeping the last known release. Everything is fail-open: no network, a slow answer, an
//! odd redirect or an unwritable cache only means "unknown".

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::version::{VERSION, Version};

/// Where the latest release redirects from.
pub const RELEASES_URL: &str = "https://github.com/ReyemTech/axle/releases/latest";
/// Replaces `RELEASES_URL` (a mirror, or a local stub in tests); `off` never checks the
/// network and only reads the cache.
pub const URL_ENV: &str = "AXL_RELEASES_URL";
/// How long a successful check is trusted.
pub const TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long after a failed check the next one is tried.
pub const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60 * 60);
/// The whole check (connect included) gives up after this.
pub const CHECK_TIMEOUT: Duration = Duration::from_millis(1500);
/// What an outdated axl runs, after the user agrees.
pub const UPGRADE_COMMAND: &str = "axl upgrade --yes";

/// The cache file's contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cached {
    /// When the check ran (Unix seconds).
    pub checked_at: i64,
    /// The release version (`0.2.0`, no `v`), when known.
    pub latest: Option<String>,
    /// Whether that check succeeded (a failure is retried sooner).
    pub ok: bool,
}

/// `~/.axl/cache/latest-release.json`.
pub fn cache_path(home: &Path) -> PathBuf {
    crate::client::AxlDir::new(home)
        .root
        .join("cache")
        .join("latest-release.json")
}

/// The cache, when it is there and readable.
pub fn read_cache(home: &Path) -> Option<Cached> {
    serde_json::from_str(&std::fs::read_to_string(cache_path(home)).ok()?).ok()
}

fn write_cache(home: &Path, c: &Cached) {
    let path = cache_path(home);
    let Some(dir) = path.parent() else { return };
    if crate::client::AxlDir::new(home).ensure().is_err() || std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Ok(text) = serde_json::to_string(c) {
        let _ = crate::install::fsutil::write_atomic(&path, text.as_bytes(), 0o600);
    }
}

/// Whether `c` is still trusted at `now` (Unix seconds).
pub fn fresh(c: &Cached, now: i64) -> bool {
    let ttl = if c.ok { TTL } else { RETRY_AFTER_FAILURE };
    let age = now.saturating_sub(c.checked_at);
    (0..ttl.as_secs() as i64).contains(&age)
}

/// The latest release: from the cache while it is fresh, else from one check (which
/// refreshes the cache). `None` when unknown. Never waits longer than `CHECK_TIMEOUT`.
pub async fn latest(home: &Path, env: &(dyn Fn(&str) -> Option<String> + Sync)) -> Option<String> {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    latest_at(home, env, now).await
}

/// `latest` at `now` (Unix seconds).
pub async fn latest_at(
    home: &Path,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
    now: i64,
) -> Option<String> {
    let cached = read_cache(home);
    let url = env(URL_ENV).filter(|u| !u.trim().is_empty());
    if url.as_deref().map(str::trim) == Some("off") {
        return cached.and_then(|c| c.latest);
    }
    if let Some(c) = cached.as_ref().filter(|c| fresh(c, now)) {
        return c.latest.clone();
    }
    let url = url.unwrap_or_else(|| RELEASES_URL.to_string());
    let found = check(&url, CHECK_TIMEOUT).await;
    let previous = cached.and_then(|c| c.latest);
    let entry = Cached {
        checked_at: now,
        ok: found.is_some(),
        latest: found.or(previous),
    };
    write_cache(home, &entry);
    entry.latest
}

/// One `HEAD url` without following redirects: the version in the redirect's `Location`
/// (its last path segment, a leading `v` dropped), or `None`.
pub async fn check(url: &str, timeout: Duration) -> Option<String> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .user_agent(concat!("axl/", env!("CARGO_PKG_VERSION")))
        .build()
        .ok()?;
    let res = tokio::time::timeout(timeout, http.head(url).send())
        .await
        .ok()?
        .ok()?;
    if !res.status().is_redirection() {
        return None;
    }
    let location = res
        .headers()
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()?;
    version_from_location(location)
}

/// `…/releases/tag/v0.2.0` → `0.2.0`. Anything that is not a version is `None`.
pub fn version_from_location(location: &str) -> Option<String> {
    let path = location.split(['?', '#']).next()?.trim_end_matches('/');
    let (rest, tag) = path.rsplit_once('/')?;
    if !rest.ends_with("/tag") {
        return None;
    }
    let tag = tag.strip_prefix('v').unwrap_or(tag);
    Version::parse(tag).map(|_| tag.to_string())
}

/// Whether `candidate` is a newer version than `current`; unparsable is never newer.
pub fn newer(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate), Version::parse(current)) {
        (Some(c), Some(v)) => c > v,
        _ => false,
    }
}

/// `whoami`'s `client` object, as the bridge adds it: this axl's version, the cached latest
/// release (any age; the bridge never checks the network), whether this axl is older, and
/// the command to run after the user agrees.
pub fn client_view(home: Option<&Path>) -> serde_json::Value {
    let latest = home.and_then(read_cache).and_then(|c| c.latest);
    let outdated = latest.as_deref().is_some_and(|l| newer(l, VERSION));
    serde_json::json!({
        "version": VERSION,
        "latest": latest,
        "outdated": outdated,
        "upgrade_command": UPGRADE_COMMAND,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations() {
        let ok = |l: &str| version_from_location(l);
        assert_eq!(
            ok("https://github.com/ReyemTech/axle/releases/tag/v0.2.0").as_deref(),
            Some("0.2.0")
        );
        assert_eq!(
            ok("/ReyemTech/axle/releases/tag/0.3.1/").as_deref(),
            Some("0.3.1")
        );
        assert_eq!(ok("https://github.com/ReyemTech/axle/releases"), None);
        assert_eq!(ok("https://github.com/login?return_to=x"), None);
        assert_eq!(ok("https://github.com/x/releases/tag/nightly"), None);
    }

    #[test]
    fn newer_compares_versions() {
        assert!(newer("0.2.0", "0.1.11"));
        assert!(!newer("0.1.11", "0.1.11"));
        assert!(!newer("garbage", "0.1.0"));
    }

    #[test]
    fn freshness() {
        let c = |ok| Cached {
            checked_at: 1_000_000,
            latest: Some("0.2.0".into()),
            ok,
        };
        assert!(fresh(&c(true), 1_000_000 + 23 * 3600));
        assert!(!fresh(&c(true), 1_000_000 + 25 * 3600));
        assert!(fresh(&c(false), 1_000_000 + 1800));
        assert!(!fresh(&c(false), 1_000_000 + 3601));
        // A clock that went backwards distrusts the entry.
        assert!(!fresh(&c(true), 999_000));
    }
}
