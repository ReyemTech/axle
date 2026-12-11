//! The GitHub source: PR state, CI, reviews and merges, read with a token by polling.
//!
//! Credentials come only through `credentials::GithubCredentials`. `client::GithubClient`
//! sends conditional GETs to `AXL_GITHUB_API_URL`; `poller::Poller` plans each cycle under
//! an adaptive cap (`budget`) and hands what it read to `DeliveryService`.

pub mod api;
pub mod app;
pub mod app_sync;
pub mod budget;
pub mod client;
pub mod contain;
pub mod credentials;
pub mod findings;
pub mod permissions;
pub mod poller;
pub mod resolver;
pub mod verify;

use std::time::Duration;

use crate::config::ConfigError;
use credentials::SecretToken;

/// The default API base.
pub const DEFAULT_API_URL: &str = "https://api.github.com";
/// `AXL_GITHUB_POLL_SECS` default and floor.
pub const DEFAULT_POLL_SECS: u64 = 90;
pub const MIN_POLL_SECS: u64 = 30;
/// `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` default, which is also the highest value allowed.
pub const MAX_REQUESTS_CEILING: u32 = 100;
/// The lowest `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE`: one CI read (check runs and combined
/// status, planned together), which a lower ceiling could never fit.
pub const MIN_REQUESTS_PER_CYCLE: u32 = 2;

/// The GitHub source's settings (`ServerConfig.github`).
#[derive(Debug, Clone)]
pub struct GithubConfig {
    /// `AXL_GITHUB_TOKEN`; `None` when unset or blank (the source is then off).
    pub token: Option<SecretToken>,
    /// `AXL_GITHUB_MERGE_TOKEN`: the write-capable token the task page's **Merge PR** uses;
    /// `None` when unset or blank (nothing merges from the UI).
    pub merge_token: Option<SecretToken>,
    /// `AXL_GITHUB_POLL_SECS`.
    pub poll: Duration,
    /// `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE`: lowers the per-cycle ceiling.
    pub max_requests: u32,
    /// `AXL_GITHUB_API_URL`, without a trailing `/`.
    pub api_url: String,
    /// `AXL_GITHUB_APP_ID` with `AXL_GITHUB_APP_PRIVATE_KEY`: a GitHub App from env, which
    /// overrides a stored one. `None` when neither is set.
    pub app: Option<app::AppSecrets>,
    /// `AXL_GITHUB_WEBHOOK_SECRET`: overrides a stored App's webhook secret.
    pub webhook_secret: Option<SecretToken>,
    /// `AXL_GITHUB_APP_CLIENT_ID` with `AXL_GITHUB_APP_CLIENT_SECRET`: the App's OAuth client,
    /// which overrides a stored one (the install callback confirms installs with it).
    pub app_oauth: Option<app::OAuthClient>,
}

impl Default for GithubConfig {
    fn default() -> Self {
        Self {
            token: None,
            merge_token: None,
            poll: Duration::from_secs(DEFAULT_POLL_SECS),
            max_requests: MAX_REQUESTS_CEILING,
            api_url: DEFAULT_API_URL.to_string(),
            app: None,
            webhook_secret: None,
            app_oauth: None,
        }
    }
}

impl GithubConfig {
    /// Reads the eight variables; an invalid value is an error naming its variable.
    pub fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let secret = |name: &str| {
            get(name)
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .map(SecretToken::new)
        };
        let token = secret("AXL_GITHUB_TOKEN");
        let merge_token = secret("AXL_GITHUB_MERGE_TOKEN");
        let poll = match get("AXL_GITHUB_POLL_SECS") {
            None => DEFAULT_POLL_SECS,
            Some(raw) => match raw.trim().parse::<u64>() {
                Ok(n) if n >= MIN_POLL_SECS => n,
                _ => return Err(ConfigError::GithubPollSecs(raw)),
            },
        };
        let max_requests = match get("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE") {
            None => MAX_REQUESTS_CEILING,
            Some(raw) => match raw.trim().parse::<u32>() {
                Ok(n) if (MIN_REQUESTS_PER_CYCLE..=MAX_REQUESTS_CEILING).contains(&n) => n,
                _ => return Err(ConfigError::GithubMaxRequests(raw)),
            },
        };
        let api_url = match get("AXL_GITHUB_API_URL") {
            None => DEFAULT_API_URL.to_string(),
            Some(raw) => parse_api_url(&raw).ok_or(ConfigError::GithubApiUrl(raw))?,
        };
        let webhook_secret = secret("AXL_GITHUB_WEBHOOK_SECRET");
        let non_blank = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let app = match (
            non_blank("AXL_GITHUB_APP_ID"),
            non_blank("AXL_GITHUB_APP_PRIVATE_KEY"),
        ) {
            (None, None) => None,
            (Some(id), Some(key)) => {
                let id = id.trim().to_string();
                if !id.parse::<u64>().is_ok_and(|n| n > 0) {
                    return Err(ConfigError::GithubAppId(id));
                }
                let webhook = webhook_secret.as_ref().map(|s| s.expose().to_string());
                Some(
                    app::AppSecrets::new(id, key.trim(), webhook)
                        .map_err(|_| ConfigError::GithubAppKey)?,
                )
            }
            _ => return Err(ConfigError::GithubAppIncomplete),
        };
        let app_oauth = match (
            non_blank("AXL_GITHUB_APP_CLIENT_ID"),
            non_blank("AXL_GITHUB_APP_CLIENT_SECRET"),
        ) {
            (None, None) => None,
            (Some(id), Some(secret)) => app::OAuthClient::new(&id, &secret),
            _ => return Err(ConfigError::GithubAppOAuthIncomplete),
        };
        Ok(Self {
            token,
            merge_token,
            poll: Duration::from_secs(poll),
            max_requests,
            api_url,
            app,
            webhook_secret,
            app_oauth,
        })
    }
}

/// An API base: `https://<host>[:port][/path]`, or `http://` when the host is loopback (the
/// tests' stub). No userinfo, query or fragment. Returned without a trailing `/`.
fn parse_api_url(raw: &str) -> Option<String> {
    let url = raw.trim().trim_end_matches('/');
    let (https, rest) = match url.strip_prefix("https://") {
        Some(r) => (true, r),
        None => (false, url.strip_prefix("http://")?),
    };
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) || url.contains(['?', '#']) {
        return None;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = crate::config::host_without_port(authority);
    if host.is_empty() {
        return None;
    }
    let loopback = host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    (https || loopback).then(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(vars: &[(&str, &str)]) -> Result<GithubConfig, ConfigError> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        GithubConfig::from_lookup(&|k: &str| {
            vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        })
    }

    #[test]
    fn github_config_defaults() {
        let c = cfg(&[]).unwrap();
        assert!(c.token.is_none());
        assert_eq!(c.poll, Duration::from_secs(90));
        assert_eq!(c.max_requests, 100);
        assert_eq!(c.api_url, "https://api.github.com");
        assert!(cfg(&[("AXL_GITHUB_TOKEN", "  ")]).unwrap().token.is_none());
        let t = cfg(&[("AXL_GITHUB_TOKEN", "ghp_x\n")])
            .unwrap()
            .token
            .unwrap();
        assert_eq!(t.expose(), "ghp_x");
    }

    #[test]
    fn github_poll_floor() {
        let e = cfg(&[("AXL_GITHUB_POLL_SECS", "29")]).unwrap_err();
        assert!(e.to_string().contains("AXL_GITHUB_POLL_SECS"), "{e}");
        assert!(cfg(&[("AXL_GITHUB_POLL_SECS", "abc")]).is_err());
        let c = cfg(&[("AXL_GITHUB_POLL_SECS", "30")]).unwrap();
        assert_eq!(c.poll, Duration::from_secs(30));
    }

    #[test]
    fn github_max_requests_range() {
        for bad in ["0", "1", "101", "-1", "x"] {
            let e = cfg(&[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", bad)]).unwrap_err();
            assert!(e.to_string().contains("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE"));
        }
        let c = cfg(&[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "25")]).unwrap();
        assert_eq!(c.max_requests, 25);
    }

    #[test]
    fn github_max_requests_fits_one_ci_read() {
        // CI is two requests (check runs and combined status); a ceiling of one never fits.
        let e = cfg(&[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "1")]).unwrap_err();
        let words = e.to_string();
        assert!(
            words.contains("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE"),
            "{words}"
        );
        assert!(words.contains("2 to 100"), "{words}");
        let c = cfg(&[("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "2")]).unwrap();
        assert_eq!(c.max_requests, 2);
    }

    #[test]
    fn github_api_url_rules() {
        for ok in [
            "http://127.0.0.1:9000",
            "http://localhost:9000/",
            "http://[::1]:9000",
            "https://ghe.example.com/api/v3",
        ] {
            assert!(cfg(&[("AXL_GITHUB_API_URL", ok)]).is_ok(), "{ok}");
        }
        assert_eq!(
            cfg(&[("AXL_GITHUB_API_URL", "http://localhost:9000/")])
                .unwrap()
                .api_url,
            "http://localhost:9000"
        );
        for bad in [
            "http://example.com",
            "ftp://x",
            "https://u:p@api.github.com",
            "https://api.github.com?x=1",
            "https://",
        ] {
            let e = cfg(&[("AXL_GITHUB_API_URL", bad)]).unwrap_err();
            assert!(e.to_string().contains("AXL_GITHUB_API_URL"), "{bad}: {e}");
        }
    }

    #[test]
    fn github_app_oauth_config() {
        let c = cfg(&[
            ("AXL_GITHUB_APP_CLIENT_ID", "Iv1.abc"),
            ("AXL_GITHUB_APP_CLIENT_SECRET", "shh"),
        ])
        .unwrap();
        assert_eq!(c.app_oauth.expect("oauth").client_id, "Iv1.abc");
        assert!(cfg(&[]).unwrap().app_oauth.is_none());
        for one in ["AXL_GITHUB_APP_CLIENT_ID", "AXL_GITHUB_APP_CLIENT_SECRET"] {
            let e = cfg(&[(one, "x")]).unwrap_err();
            assert!(matches!(e, ConfigError::GithubAppOAuthIncomplete), "{e}");
        }
    }

    #[test]
    fn github_app_config() {
        let pem = app::test_pem();
        let c = cfg(&[
            ("AXL_GITHUB_APP_ID", " 123 "),
            ("AXL_GITHUB_APP_PRIVATE_KEY", &pem),
            ("AXL_GITHUB_WEBHOOK_SECRET", "whsec\n"),
        ])
        .unwrap();
        let app = c.app.expect("app");
        assert_eq!(app.app_id, "123");
        assert!(app.webhook_secret().is_some());
        assert!(c.webhook_secret.is_some());
        assert!(cfg(&[]).unwrap().app.is_none());

        let e = cfg(&[("AXL_GITHUB_APP_ID", "123")]).unwrap_err();
        assert!(matches!(e, ConfigError::GithubAppIncomplete), "{e}");
        let e = cfg(&[("AXL_GITHUB_APP_PRIVATE_KEY", &pem)]).unwrap_err();
        assert!(matches!(e, ConfigError::GithubAppIncomplete), "{e}");
        for bad in ["abc", "0", "-4"] {
            let e = cfg(&[
                ("AXL_GITHUB_APP_ID", bad),
                ("AXL_GITHUB_APP_PRIVATE_KEY", &pem),
            ])
            .unwrap_err();
            assert!(matches!(e, ConfigError::GithubAppId(_)), "{bad}: {e}");
        }
        let e = cfg(&[
            ("AXL_GITHUB_APP_ID", "123"),
            ("AXL_GITHUB_APP_PRIVATE_KEY", "not a key SECRETX"),
        ])
        .unwrap_err();
        assert!(matches!(e, ConfigError::GithubAppKey), "{e}");
        assert!(!e.to_string().contains("SECRETX"), "{e}");
        // Neither the key nor the webhook secret shows in the config's Debug output.
        let c = cfg(&[
            ("AXL_GITHUB_APP_ID", "123"),
            ("AXL_GITHUB_APP_PRIVATE_KEY", &pem),
            ("AXL_GITHUB_WEBHOOK_SECRET", "whsecSECRET"),
        ])
        .unwrap();
        let shown = format!("{c:?}");
        assert!(!shown.contains("PRIVATE KEY"), "{shown}");
        assert!(!shown.contains("whsecSECRET"), "{shown}");
    }

    #[test]
    fn config_debug_hides_token() {
        let c = cfg(&[("AXL_GITHUB_TOKEN", "ghp_SECRET123")]).unwrap();
        let shown = format!("{c:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
    }
}
