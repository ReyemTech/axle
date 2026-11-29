//! Server URLs parsed once, by the WHATWG URL parser reqwest itself uses, so a decision
//! about a URL (is it loopback, is it the same server) and the request made to it can never
//! disagree. No host check in the client splits a URL by hand.

use url::{Host, Url};

/// `raw` as an `http`/`https` URL without userinfo, or `None`. Userinfo (`user@`,
/// `user:pass@`) is refused outright: it is never needed for an Axle server and is the usual
/// vehicle for host confusion.
pub fn parse_server(raw: &str) -> Option<Url> {
    let url = Url::parse(raw.trim()).ok()?;
    let web = matches!(url.scheme(), "http" | "https");
    let no_userinfo = url.username().is_empty() && url.password().is_none();
    (web && no_userinfo && url.host().is_some()).then_some(url)
}

/// Whether the parsed host is this machine: `localhost` (and only that name, with or without
/// one trailing dot), an IPv4 address in `127.0.0.0/8`, or IPv6 `::1`.
pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(d)) => {
            let d = d.strip_suffix('.').unwrap_or(d);
            d.eq_ignore_ascii_case("localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// The normalised `(host, port)` of a URL, port defaulted by scheme, for "same server" checks.
pub fn host_port(url: &Url) -> Option<(String, u16)> {
    let host = match url.host()? {
        Host::Domain(d) => d.strip_suffix('.').unwrap_or(d).to_ascii_lowercase(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
    };
    Some((host, url.port_or_known_default()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loop_(raw: &str) -> bool {
        parse_server(raw).is_some_and(|u| is_loopback(&u))
    }

    #[test]
    fn loopback_is_decided_by_the_parsed_host() {
        for ok in [
            "http://localhost:7420",
            "http://LOCALHOST:7420",
            "http://localhost.:7420",
            "http://127.0.0.1:7420",
            "http://127.1.2.3",
            "http://[::1]:7420",
            "http://[0:0:0:0:0:0:0:1]/",
            "http://0x7f.0.0.1/",
        ] {
            assert!(loop_(ok), "{ok}");
        }
        for bad in [
            "http://attacker.example\\@localhost:7420",
            "http://attacker.example\\@127.0.0.1",
            "http://localhost@attacker.example",
            "http://user:pw@localhost:7420",
            "http://user@127.0.0.1",
            "http://localhost.attacker.example",
            "http://127.0.0.1.nip.io",
            "http://localhost%2eattacker.example",
            "http://[::2]/",
            "http://[::ffff:7f00:1]/",
            "http://10.0.0.1",
            "ftp://localhost",
            "http://",
            "localhost:7420",
        ] {
            assert!(!loop_(bad), "{bad}");
        }
    }

    #[test]
    fn userinfo_is_refused() {
        assert!(parse_server("https://a@example.com").is_none());
        assert!(parse_server("https://:p@example.com").is_none());
        assert!(parse_server("https://example.com").is_some());
    }

    #[test]
    fn host_port_is_normalised() {
        let hp = |raw: &str| host_port(&parse_server(raw).unwrap()).unwrap();
        assert_eq!(hp("http://Example.COM."), ("example.com".into(), 80));
        assert_eq!(hp("https://example.com"), ("example.com".into(), 443));
        assert_eq!(hp("http://[::1]:7420"), ("::1".into(), 7420));
        assert_eq!(hp("http://10.0.0.5:7420/x"), ("10.0.0.5".into(), 7420));
    }
}
