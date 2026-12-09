//! The GitHub adapter. This is the only place GitHub's HTTP details live; the engine's
//! neutral types never name them.

use std::sync::Arc;

use crate::clock::Clock;
use crate::delivery::github::credentials::GithubCredentials;

pub mod transport;

use transport::Transport;

/// How one `GithubForge` talks to GitHub.
#[derive(Debug, Clone)]
pub struct GithubForgeOptions {
    /// Requests in flight at once on this credential.
    pub concurrency: usize,
    /// The share of the remaining rate budget the engine may spend per window; `None` is
    /// no cap.
    pub budget_percent: Option<u8>,
    /// A label for the credential (`env:AXL_GITHUB_TOKEN`), never token text.
    pub credential_label: String,
}

/// The GitHub adapter. DE 1/8 has one read credential per scope, so one forge is one
/// transport.
pub struct GithubForge {
    transport: Transport,
    host: String,
    label: String,
}

impl GithubForge {
    pub fn new(
        api_url: String,
        read: Arc<dyn GithubCredentials>,
        clock: Arc<dyn Clock>,
        opts: GithubForgeOptions,
    ) -> Self {
        let host = github_host(&api_url);
        let transport = Transport::new(api_url, read, clock, opts.concurrency, opts.budget_percent);
        Self {
            transport,
            host,
            label: opts.credential_label,
        }
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// The host this forge's repositories carry.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The label of the credential this forge reads with.
    pub fn credential_label(&self) -> &str {
        &self.label
    }
}

/// `github.com` for `https://api.github.com`; the host for a GHES base ending in `/api/v3`;
/// the URL's host (with its port) otherwise, so a loopback stub keeps its port.
pub fn github_host(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    let Ok(url) = reqwest::Url::parse(base) else {
        return base.to_string();
    };
    let host = url.host_str().unwrap_or_default();
    if host == "api.github.com" {
        return "github.com".to_string();
    }
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_host_from_api_url() {
        assert_eq!(github_host("https://api.github.com"), "github.com");
        assert_eq!(github_host("https://api.github.com/"), "github.com");
        assert_eq!(github_host("https://ghe.acme.io/api/v3"), "ghe.acme.io");
        assert_eq!(github_host("http://127.0.0.1:9000"), "127.0.0.1:9000");
    }
}
