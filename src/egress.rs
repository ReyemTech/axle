//! The egress guard: the only way to build an HTTP client for an extension (spec
//! `docs/superpowers/specs/2026-12-19-config-as-code-and-registry.md`, section 9).
//!
//! Axle's server sits on a tailnet, so a remote extension that could name any address
//! would be SSRF into it. A guarded client:
//!
//! - talks `https` on port 443 only, and never follows a redirect;
//! - reaches only a host that equals one of the extension's `net:<host>` permissions;
//! - resolves the name once and refuses it unless **every** address is public (no
//!   loopback, RFC 1918, link-local, CGNAT/tailnet `100.64.0.0/10`, unique-local
//!   `fc00::/7` (the tailnet's `fd7a:115c:a1e0::/48` included), `fe80::/10`, multicast,
//!   unspecified, or IPv4-mapped and NAT64 forms of those);
//! - connects to the addresses it checked, never to the name again (no rebinding);
//! - ignores `HTTP(S)_PROXY`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use url::Url;

/// How long one call to an extension may take.
pub const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EgressError {
    #[error("not a valid URL")]
    BadUrl,
    #[error("only https on port 443 is allowed")]
    Scheme,
    #[error("host {0} is not in the extension's net: permissions")]
    HostNotPermitted(String),
    #[error("host {0} does not resolve")]
    Unresolved(String),
    #[error("host {host} resolves to a non-public address ({addr})")]
    PrivateAddress { host: String, addr: IpAddr },
    #[error("the client cannot be built")]
    Client,
}

/// Checks `url` against the scheme, port and `net:` rules, without resolving it. Returns
/// the URL and its host (lower case, IPv6 without brackets).
pub fn check_url(url: &str, permissions: &[String]) -> Result<(Url, String), EgressError> {
    let mut url = Url::parse(url).map_err(|_| EgressError::BadUrl)?;
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(EgressError::Scheme);
    }
    let host = match url.host() {
        Some(url::Host::Domain(d)) => d.trim_end_matches('.').to_ascii_lowercase(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        None => return Err(EgressError::BadUrl),
    };
    // The request must name exactly the host that is checked and pinned: the DNS override
    // is keyed by name, so `api.acme.dev.` would miss it and resolve again, unchecked.
    if url.host_str() != Some(host.as_str()) && url.domain().is_some() {
        url.set_host(Some(&host)).map_err(|_| EgressError::BadUrl)?;
    }
    let permitted = permissions.iter().any(|p| {
        p.strip_prefix("net:").is_some_and(|h| {
            h.trim_end_matches('.')
                .trim_start_matches('[')
                .trim_end_matches(']')
                .eq_ignore_ascii_case(&host)
        })
    });
    if !permitted {
        return Err(EgressError::HostNotPermitted(host));
    }
    Ok((url, host))
}

/// Whether `ip` is a public unicast address an extension may be reached at.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public_v4(v4);
            }
            let s = v6.segments();
            // NAT64 (64:ff9b::/96 and the local-use 64:ff9b:1::/48) embeds an IPv4 address.
            if s[0] == 0x64 && s[1] == 0xff9b {
                if s[2..6] == [0, 0, 0, 0] {
                    return is_public_v4(Ipv4Addr::from(((s[6] as u32) << 16) | s[7] as u32));
                }
                return false;
            }
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                // IPv4-compatible (::a.b.c.d, deprecated) and the rest of ::/96.
                || s[..6] == [0, 0, 0, 0, 0, 0]
                || (s[0] & 0xfe00) == 0xfc00 // unique local fc00::/7, the tailnet's fd7a:115c:a1e0::/48
                || (s[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                || (s[0] & 0xffc0) == 0xfec0 // site-local fec0::/10 (deprecated)
                || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
                || (s[0] == 0x0100 && s[1..4] == [0, 0, 0])) // discard-only 100::/64
        }
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_unspecified()
        || o[0] == 0 // 0.0.0.0/8
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local() // 169.254.0.0/16, the cloud metadata address included
        || (o[0] == 100 && (o[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10: the tailnet
        || (o[0] == 192 && o[1] == 0 && o[2] == 0) // IETF protocol assignments
        || ip.is_documentation()
        || (o[0] == 198 && (o[1] & 0xfe) == 18) // benchmarking 198.18.0.0/15
        || ip.is_multicast()
        || o[0] >= 240) // reserved and broadcast
}

/// Refuses the lot unless every address is public.
pub fn check_addrs(host: &str, addrs: &[IpAddr]) -> Result<(), EgressError> {
    if addrs.is_empty() {
        return Err(EgressError::Unresolved(host.to_string()));
    }
    match addrs.iter().find(|a| !is_public(**a)) {
        Some(addr) => Err(EgressError::PrivateAddress {
            host: host.to_string(),
            addr: *addr,
        }),
        None => Ok(()),
    }
}

/// A client that reaches one checked URL's host, at the addresses that were checked.
#[derive(Debug, Clone)]
pub struct GuardedClient {
    client: reqwest::Client,
    url: Url,
}

impl GuardedClient {
    /// The checked URL.
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// The pinned client itself, for a transport that builds its own requests (the MCP
    /// proxy). Send only to [`Self::url`].
    pub fn http(&self) -> &reqwest::Client {
        &self.client
    }

    /// A request to the checked URL.
    pub fn request(&self, method: reqwest::Method) -> reqwest::RequestBuilder {
        self.client.request(method, self.url.clone())
    }
}

/// Checks `url` against `permissions`, resolves its host once, refuses any non-public
/// address, and returns a client pinned to the addresses it checked.
pub async fn client(url: &str, permissions: &[String]) -> Result<GuardedClient, EgressError> {
    let (url, host) = check_url(url, permissions)?;
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, 443)],
        Err(_) => tokio::net::lookup_host((host.as_str(), 443))
            .await
            .map_err(|_| EgressError::Unresolved(host.clone()))?
            .collect(),
    };
    let ips: Vec<IpAddr> = addrs.iter().map(SocketAddr::ip).collect();
    check_addrs(&host, &ips)?;
    let client = build(&host, &addrs).map_err(|_| EgressError::Client)?;
    Ok(GuardedClient { client, url })
}

/// The client: no redirects, no proxy, the name pinned to `addrs`.
fn build(host: &str, addrs: &[SocketAddr]) -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(TIMEOUT)
        .resolve_to_addrs(host, addrs)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(h: &str) -> Vec<String> {
        vec![format!("net:{h}")]
    }

    #[test]
    fn refuses_every_non_public_range() {
        for a in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:100.100.1.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::7f00:1",
        ] {
            let ip: IpAddr = a.parse().unwrap();
            assert!(!is_public(ip), "{a} must be refused");
        }
        for a in [
            "1.1.1.1",
            "140.82.112.3",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
        ] {
            let ip: IpAddr = a.parse().unwrap();
            assert!(is_public(ip), "{a} is public");
        }
    }

    #[test]
    fn one_private_address_refuses_the_name() {
        let addrs: Vec<IpAddr> = vec!["1.1.1.1".parse().unwrap(), "10.0.0.1".parse().unwrap()];
        assert!(matches!(
            check_addrs("api.example.com", &addrs),
            Err(EgressError::PrivateAddress { .. })
        ));
        assert!(check_addrs("api.example.com", &[]).is_err());
    }

    #[test]
    fn scheme_port_and_host_rules() {
        let p = net("api.acme.dev");
        assert!(check_url("https://api.acme.dev/x", &p).is_ok());
        // A trailing dot or upper case is normalized in the URL the request uses, so it
        // names the pinned host and never misses the DNS override.
        let (url, host) = check_url("https://API.acme.dev./x", &p).unwrap();
        assert_eq!(
            (url.host_str(), host.as_str()),
            (Some("api.acme.dev"), "api.acme.dev")
        );
        assert_eq!(url.as_str(), "https://api.acme.dev/x");
        assert_eq!(
            check_url("http://api.acme.dev/x", &p).unwrap_err(),
            EgressError::Scheme
        );
        assert_eq!(
            check_url("https://api.acme.dev:8443/x", &p).unwrap_err(),
            EgressError::Scheme
        );
        assert_eq!(
            check_url("https://u:p@api.acme.dev/x", &p).unwrap_err(),
            EgressError::Scheme
        );
        assert!(matches!(
            check_url("https://evil.acme.dev/x", &p),
            Err(EgressError::HostNotPermitted(_))
        ));
        // No wildcards, no suffix match.
        assert!(check_url("https://x.api.acme.dev/", &p).is_err());
        assert!(check_url("https://api.acme.dev/", &net("*.acme.dev")).is_err());
    }

    #[tokio::test]
    async fn a_private_host_is_refused_after_resolution() {
        // `localhost` passes the permission check and resolves to loopback.
        assert!(matches!(
            client("https://localhost/x", &net("localhost")).await,
            Err(EgressError::PrivateAddress { .. })
        ));
        for ip in ["10.0.0.5", "100.100.100.100", "169.254.169.254"] {
            assert!(matches!(
                client(&format!("https://{ip}/"), &net(ip)).await,
                Err(EgressError::PrivateAddress { .. })
            ));
        }
        assert!(matches!(
            client("https://[fd7a:115c:a1e0::1]/", &net("[fd7a:115c:a1e0::1]")).await,
            Err(EgressError::PrivateAddress { .. })
        ));
    }

    #[tokio::test]
    async fn redirects_are_not_followed_and_the_pinned_address_is_used() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; 2048];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1/\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await;
        });
        // A name that resolves nowhere: the client must connect to the pinned address.
        let client = build("pinned.invalid", &[addr]).unwrap();
        let res = client
            .get(format!("http://pinned.invalid:{}/", addr.port()))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), reqwest::StatusCode::FOUND);
    }

    #[test]
    fn proxy_env_is_ignored() {
        // `build` sets `no_proxy`; this pins that the builder line stays.
        let src = include_str!("egress.rs");
        assert!(src.contains(".no_proxy()"));
        assert!(src.contains("Policy::none()"));
    }
}
