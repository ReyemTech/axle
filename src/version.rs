//! The version handshake: the server advertises its version and the oldest client it
//! accepts (`MIN_CLIENT`); every client sends its own. See
//! `docs/superpowers/specs/2026-11-29-version-handshake-design.md`.

use std::cmp::Ordering;
use std::fmt;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

/// This binary's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The oldest client version this server accepts. Bump it by hand in the change that ships
/// a protocol break; a client below it gets 426 on `/v1` and `/mcp`.
/// 0.2.16: 0.4.0 removed `/v1/findings`; older hooks still call `findings/summary`.
pub const MIN_CLIENT: &str = "0.2.16";

/// Sent by the server on every response.
pub const SERVER_VERSION_HEADER: &str = "x-axl-server-version";
/// Sent by the server on every response: `MIN_CLIENT`.
pub const MIN_CLIENT_HEADER: &str = "x-axl-min-client";
/// Sent by every client (bridge, hook, CLI) on every request.
pub const CLIENT_VERSION_HEADER: &str = "x-axl-client-version";

/// The `error` of a 426 reply.
pub const TOO_OLD_ERROR: &str = "client_too_old";

/// A semver version: `major.minor.patch`, an optional `-pre` (sorts below the release) and
/// an ignored `+build`. A leading `v` is accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl Version {
    pub fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let s = s.strip_prefix('v').unwrap_or(s);
        let s = s.split_once('+').map_or(s, |(v, _)| v);
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) if !pre.is_empty() => (core, Some(pre.to_string())),
            Some(_) => return None,
            None => (s, None),
        };
        let mut parts = core.split('.');
        let mut num = || -> Option<u64> {
            let p = parts.next()?;
            (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
                .then(|| p.parse().ok())
                .flatten()
        };
        let (major, minor, patch) = (num()?, num()?, num()?);
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => cmp_pre(a, b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Semver pre-release precedence: dot-separated identifiers, numeric ones numerically and
/// below alphanumeric ones; a shorter list sorts first when all shared ones are equal.
fn cmp_pre(a: &str, b: &str) -> Ordering {
    let mut xs = a.split('.');
    let mut ys = b.split('.');
    loop {
        match (xs.next(), ys.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let o = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// How a client's version relates to a server's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compat {
    Same,
    /// Older than the server, but at least its `min_client`.
    ClientOlder,
    /// Newer than the server: never blocks.
    ClientNewer,
    /// Below the server's `min_client`.
    TooOld,
}

/// `None` when any of the three does not parse: an unknown version never blocks.
pub fn check(client: &str, server: &str, min_client: &str) -> Option<Compat> {
    let (c, s, m) = (
        Version::parse(client)?,
        Version::parse(server)?,
        Version::parse(min_client)?,
    );
    Some(if c < m {
        Compat::TooOld
    } else {
        match c.cmp(&s) {
            Ordering::Equal => Compat::Same,
            Ordering::Less => Compat::ClientOlder,
            Ordering::Greater => Compat::ClientNewer,
        }
    })
}

/// Whether the server should refuse a request with this `X-Axl-Client-Version` value:
/// only when it parses and is below `MIN_CLIENT`.
pub fn client_too_old(client: Option<&str>) -> bool {
    match (client.and_then(Version::parse), Version::parse(MIN_CLIENT)) {
        (Some(c), Some(min)) => c < min,
        _ => false,
    }
}

/// What a server reports in its response headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerVersions {
    pub version: String,
    pub min_client: String,
}

impl ServerVersions {
    /// Both headers, or `None` (a server from before the handshake).
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let get = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Some(Self {
            version: get(SERVER_VERSION_HEADER)?,
            min_client: get(MIN_CLIENT_HEADER)?,
        })
    }

    /// How this binary relates to that server.
    pub fn compat(&self) -> Option<Compat> {
        check(VERSION, &self.version, &self.min_client)
    }
}

/// The headers every client request carries: `X-Axl-Client-Version: <VERSION>`.
pub fn client_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(
        HeaderName::from_static(CLIENT_VERSION_HEADER),
        HeaderValue::from_static(VERSION),
    );
    h
}

/// [`client_headers`] plus `X-Axl-Scope: <scope>` when there is a scope to name (a value
/// that is not a valid header is left out, and the server then uses the single grant).
pub fn scoped_client_headers(scope: Option<&str>) -> HeaderMap {
    let mut h = client_headers();
    if let Some(v) = scope.and_then(|s| HeaderValue::from_str(s.trim()).ok()) {
        h.insert(
            HeaderName::from_static(crate::shared::protocol::SCOPE_HEADER),
            v,
        );
    }
    h
}

/// The text for a client below the server's minimum, naming `axl upgrade`.
pub fn too_old_text(client: &str, server_url: &str, min_client: &str) -> String {
    format!(
        "this axl ({client}) is older than the server at {server_url} accepts (it needs \
         {min_client} or newer); run `axl upgrade`"
    )
}

static NOTICED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Prints `notice` for this reply's version headers on stderr, at most once per process.
/// Called where the CLI talks to a server, so the notice is always about the server the
/// command actually uses. Never used by the bridge or the hooks.
pub fn notice_once(server_url: &str, headers: &HeaderMap) {
    let Some(server) = ServerVersions::from_headers(headers) else {
        return;
    };
    if let Some(text) = notice(server_url, &server)
        && !NOTICED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        eprintln!("{text}");
    }
}

/// The one-line notice for an interactive command, or `None` when there is nothing to say
/// (same version, unknown versions). `TooOld` is not a notice: callers fail instead.
pub fn notice(server_url: &str, server: &ServerVersions) -> Option<String> {
    match server.compat()? {
        Compat::Same | Compat::TooOld => None,
        Compat::ClientOlder => Some(format!(
            "axl: the server at {server_url} runs axl {}, newer than this axl ({VERSION}); \
             run `axl upgrade`",
            server.version
        )),
        Compat::ClientNewer => Some(format!(
            "axl: the server at {server_url} runs axl {}, older than this axl ({VERSION}); \
             consider upgrading the server (this machine's local service: `axl service \
             restart`)",
            server.version
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap_or_else(|| panic!("{s} parses"))
    }

    #[test]
    fn parses_semver_shapes() {
        assert_eq!(
            v("1.2.3"),
            Version {
                major: 1,
                minor: 2,
                patch: 3,
                pre: None
            }
        );
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert_eq!(v(" 1.2.3 "), v("1.2.3"));
        assert_eq!(v("1.2.3+build.5"), v("1.2.3"));
        assert_eq!(v("1.2.3-rc.1").pre.as_deref(), Some("rc.1"));
        assert_eq!(v("1.2.3-rc.1+x").to_string(), "1.2.3-rc.1");
        for bad in [
            "", "1", "1.2", "1.2.3.4", "a.b.c", "1.2.x", "1.2.3-", "-1.2.3", "1..3", "1.2.+3",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn orders_like_semver() {
        assert!(v("0.1.3") < v("0.1.10"));
        assert!(v("0.2.0") > v("0.1.99"));
        assert!(v("1.0.0") > v("0.99.99"));
        assert!(v("1.0.0-rc.1") < v("1.0.0"));
        assert!(v("1.0.0-alpha") < v("1.0.0-alpha.1"));
        assert!(v("1.0.0-alpha.1") < v("1.0.0-beta"));
        assert!(v("1.0.0-rc.2") < v("1.0.0-rc.10"));
        assert!(v("1.0.0-1") < v("1.0.0-alpha"));
        assert_eq!(v("1.0.0+a").cmp(&v("1.0.0+b")), Ordering::Equal);
    }

    #[test]
    fn check_covers_every_case() {
        assert_eq!(check("0.2.0", "0.2.0", "0.1.0"), Some(Compat::Same));
        assert_eq!(check("0.1.5", "0.2.0", "0.1.0"), Some(Compat::ClientOlder));
        assert_eq!(check("0.3.0", "0.2.0", "0.1.0"), Some(Compat::ClientNewer));
        assert_eq!(check("0.0.9", "0.2.0", "0.1.0"), Some(Compat::TooOld));
        // Exactly the minimum is accepted.
        assert_eq!(check("0.1.0", "0.2.0", "0.1.0"), Some(Compat::ClientOlder));
        // A pre-release of the minimum is below it.
        assert_eq!(check("0.1.0-rc.1", "0.2.0", "0.1.0"), Some(Compat::TooOld));
        for (c, s, m) in [
            ("x", "0.2.0", "0.1.0"),
            ("0.1.0", "?", "0.1.0"),
            ("0.1.0", "0.2.0", ""),
        ] {
            assert_eq!(check(c, s, m), None, "{c} {s} {m}");
        }
    }

    #[test]
    fn this_build_meets_its_own_minimum() {
        assert!(v(VERSION) >= v(MIN_CLIENT));
        assert!(!client_too_old(Some(VERSION)));
    }

    #[test]
    fn server_refuses_only_parsed_old_versions() {
        assert!(client_too_old(Some("0.0.1")));
        assert!(!client_too_old(None));
        assert!(!client_too_old(Some("garbage")));
        assert!(!client_too_old(Some("99.0.0")));
    }

    #[test]
    fn server_versions_from_headers() {
        let mut h = HeaderMap::new();
        assert_eq!(ServerVersions::from_headers(&h), None);
        h.insert(SERVER_VERSION_HEADER, HeaderValue::from_static("0.2.0"));
        assert_eq!(ServerVersions::from_headers(&h), None, "both are needed");
        h.insert(MIN_CLIENT_HEADER, HeaderValue::from_static("0.1.0"));
        assert_eq!(
            ServerVersions::from_headers(&h),
            Some(ServerVersions {
                version: "0.2.0".into(),
                min_client: "0.1.0".into()
            })
        );
    }

    #[test]
    fn client_headers_carry_this_version() {
        let h = client_headers();
        assert_eq!(h.get("X-Axl-Client-Version").unwrap(), VERSION);
    }

    #[test]
    fn notices_name_the_way_out() {
        let sv = |version: &str, min: &str| ServerVersions {
            version: version.into(),
            min_client: min.into(),
        };
        let older = notice("http://s", &sv("999.0.0", MIN_CLIENT)).unwrap();
        assert!(
            older.contains("axl upgrade") && older.contains("999.0.0"),
            "{older}"
        );
        let newer = notice("http://s", &sv("0.0.1", "0.0.1")).unwrap();
        assert!(newer.contains("upgrading the server"), "{newer}");
        assert_eq!(notice("http://s", &sv(VERSION, MIN_CLIENT)), None);
        assert_eq!(
            notice("http://s", &sv("999.0.0", "999.0.0")),
            None,
            "too old fails"
        );
        assert_eq!(notice("http://s", &sv("junk", MIN_CLIENT)), None);
        let t = too_old_text("0.1.0", "http://s", "0.2.0");
        assert!(t.contains("axl upgrade") && t.contains("0.2.0"), "{t}");
    }
}
