//! `axl login` (one-time code or browser device flow) and `axl logout`.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use super::flow::Level;
use super::install::Prompt;
use crate::bridge::{default_hostname, sanitize_label, short_hostname};
use crate::client::{
    Api, AxlDir, ClientConfig, ClientError, HostSource, PollStatus, load_config, read_token,
    remove_token, resolve_host, resolve_server_url, resolve_server_url_with_warning, save_config,
    target_or_default, write_token,
};

use crate::shared::protocol::UNKNOWN;

/// How many names a person may try before login gives up.
const HOST_ATTEMPTS: usize = 5;

/// Added to the poll interval each time the server says `slow_down` (RFC 8628).
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);
/// Poll interval when the server names none.
const DEFAULT_POLL: Duration = Duration::from_secs(7);
/// Bounds on what a server may tell us: the device flow lasts at most this long (the server
/// uses 10 minutes) and polls between these intervals.
const MAX_EXPIRES: Duration = Duration::from_secs(15 * 60);
const MIN_INTERVAL: Duration = Duration::from_secs(1);
const MAX_INTERVAL: Duration = Duration::from_secs(60);

/// The poll interval to use for a server-supplied `interval` in seconds.
fn clamp_interval(secs: u64) -> Duration {
    if secs == 0 {
        DEFAULT_POLL
    } else {
        Duration::from_secs(secs).clamp(MIN_INTERVAL, MAX_INTERVAL)
    }
}

/// How long the device flow may last for a server-supplied `expires_in` in seconds.
fn clamp_expires(secs: u64) -> Duration {
    Duration::from_secs(secs).clamp(Duration::from_secs(1), MAX_EXPIRES)
}

/// Consecutive transport failures tolerated while polling.
const POLL_FAILURES: u32 = 5;

#[derive(Default)]
pub struct LoginArgs {
    pub url: Option<String>,
    pub code: Option<String>,
    pub no_browser: bool,
    pub force: bool,
    /// This machine's name (`--host`); otherwise the suggestion, which a person may edit.
    pub host: Option<String>,
    /// Take the suggested name without asking (`--yes`).
    pub yes: bool,
}

#[derive(Debug)]
pub struct LoginOutcome {
    pub server_url: String,
    pub host: String,
}

/// Injection points, so tests neither open a browser nor wait seconds between polls.
pub struct LoginHooks {
    /// Opens a URL in the user's browser.
    pub open: Box<dyn Fn(&str) + Send + Sync>,
    /// Overrides the server's poll interval.
    pub interval: Option<Duration>,
}

impl Default for LoginHooks {
    fn default() -> Self {
        Self {
            open: Box::new(open_browser),
            interval: None,
        }
    }
}

/// `open` on macOS, `xdg-open` elsewhere. Best effort: the URL is printed regardless.
pub(crate) fn open_browser(url: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|mut child| {
            // Reap it without blocking the login.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        });
}

pub async fn login(
    home: &Path,
    args: LoginArgs,
    out: &mut dyn Write,
) -> Result<LoginOutcome, ClientError> {
    login_with(home, args, out, LoginHooks::default()).await
}

fn usage(msg: impl Into<String>) -> ClientError {
    ClientError::Usage(msg.into())
}

/// A server URL as the user typed it, without trailing slashes; must be http(s).
pub(crate) fn normalise_url(raw: &str) -> Result<String, ClientError> {
    let url = raw.trim().trim_end_matches('/');
    let ok = ["http://", "https://"]
        .iter()
        .any(|p| url.len() > p.len() && url[..p.len()].eq_ignore_ascii_case(p));
    if ok {
        Ok(url.to_string())
    } else {
        Err(usage(format!(
            "server URL must start with http:// or https://, got {raw:?}"
        )))
    }
}

/// Where this machine's saved token may be offered to see if it already works on `new`
/// (switching from `current`): the parsed URL to send the probe to, or `None`. Decided only
/// from the WHATWG-parsed scheme, host and port (`client::url`), and the probe goes to that
/// same parsed URL, so the check and the request cannot disagree. Allowed over https; over
/// plain http only to a loopback host, or to the same normalised host and port the machine
/// already used over http. A URL with userinfo is never used.
pub(crate) fn token_probe_url(current: &str, new: &str) -> Option<reqwest::Url> {
    use crate::client::url::{host_port, is_loopback, parse_server};
    let target = parse_server(new)?;
    let allowed = match target.scheme() {
        "https" => true,
        "http" => {
            is_loopback(&target)
                || parse_server(current).is_some_and(|old| {
                    old.scheme() == "http" && host_port(&old) == host_port(&target)
                })
        }
        _ => false,
    };
    allowed.then_some(target)
}

/// The name login suggests for this machine (`--host` aside): `AXL_HOST` or the configured
/// `host`; else, on a machine that already has a token (an install from before machine
/// names), the system host name it has used so far, so its agents keep their identity; else
/// the better default (`default_hostname`).
pub fn suggested_host(dir: &AxlDir, env_host: Option<&str>) -> String {
    match resolve_host(env_host, Some(dir)) {
        (h, HostSource::Env | HostSource::Config) => h,
        (_, HostSource::System) if read_token(None, dir).is_ok() => {
            sanitize_label(&short_hostname())
        }
        _ => default_hostname(),
    }
}

/// A name as typed, or `None` when it cannot be one.
fn typed_host(raw: &str) -> Option<String> {
    let h = sanitize_label(raw);
    (!raw.trim().is_empty() && h != UNKNOWN).then_some(h)
}

/// Asks for this machine's name, offering `suggested`; empty takes it.
pub(crate) fn ask_host(
    prompt: &dyn Prompt,
    question: &str,
    suggested: &str,
) -> Result<String, ClientError> {
    prompt
        .input(question, Some(suggested), valid_host)
        .map_err(ClientError::Io)
}

/// [`typed_host`] as a prompt validator.
fn valid_host(raw: &str) -> Result<String, String> {
    typed_host(raw).ok_or_else(|| "Use letters, digits, dots, dashes or underscores.".to_string())
}

/// `old` after a login to `url` as `host`: the selected server (`--server`, the repository
/// binding, `current`, else `default`) now points at `url`; everything else is kept.
fn connected_config(
    dir: &AxlDir,
    old: &ClientConfig,
    url: &str,
    host: &str,
) -> Result<ClientConfig, ClientError> {
    let mut cfg = old.clone();
    let server = target_or_default(dir, None).0.server;
    cfg.set_url(&server, url)?;
    cfg.host = Some(host.to_string());
    Ok(cfg)
}

pub async fn login_with(
    home: &Path,
    args: LoginArgs,
    out: &mut dyn Write,
    hooks: LoginHooks,
) -> Result<LoginOutcome, ClientError> {
    login_with_prompt(home, args, out, hooks, None).await
}

/// `login_with`, asking on `prompt` (an interactive terminal) for the machine name, and for
/// another one when the server says another machine already uses it. Without a prompt, or
/// with `--yes`, the suggested name (or `--host`) is used and a clash is an error.
pub async fn login_with_prompt(
    home: &Path,
    args: LoginArgs,
    out: &mut dyn Write,
    hooks: LoginHooks,
    prompt: Option<&dyn Prompt>,
) -> Result<LoginOutcome, ClientError> {
    let dir = AxlDir::new(home);
    let url = match &args.url {
        Some(u) => normalise_url(u)?,
        None => resolve_server_url(std::env::var("AXL_SERVER_URL").ok().as_deref(), &dir),
    };

    // Refuse to quietly repoint a machine that already has a token for another server.
    if !args.force && read_token(None, &dir).is_ok() {
        let (current, _) = resolve_server_url_with_warning(None, &dir);
        if current != url {
            return Err(usage(format!(
                "already connected to {current}; pass --force to switch"
            )));
        }
    }

    // Read the config before anything is redeemed: a malformed file must not burn a code.
    let old = load_config(&dir).map_err(|e| {
        usage(format!(
            "cannot read {}: {e}; fix or remove it, then run `axl login` again",
            dir.config_path().display()
        ))
    })?;
    let api = Api::new(&url);
    api.readyz().await?;

    // Switching servers with a saved token and no code: the token may already work there
    // (`axl move` carries token hashes). Ask the new server first; keep the token and only
    // repoint when it accepts it, otherwise log in as usual.
    let env_host = std::env::var("AXL_HOST").ok();
    if args.code.is_none()
        && let Ok(saved) = read_token(None, &dir)
    {
        let (current, _) = resolve_server_url_with_warning(None, &dir);
        let accepted = match token_probe_url(&current, &url) {
            Some(target) if current != url => {
                Api::new(target.as_str()).whoami(&saved).await.is_ok()
            }
            _ => false,
        };
        if accepted {
            // The machine keeps its name: `--host`, else the one it has.
            let host = match &args.host {
                Some(h) => {
                    typed_host(h).ok_or_else(|| usage(format!("{h:?} cannot name a machine")))?
                }
                None => suggested_host(&dir, env_host.as_deref()),
            };
            let cfg = connected_config(&dir, &old, &url, &host)?;
            save_config(&dir, &cfg)?;
            super::flow::current().say(
                out,
                Level::Success,
                format!("Connected to {url} as {host}, with this machine's existing token"),
            );
            return Ok(LoginOutcome {
                server_url: url,
                host,
            });
        }
    }

    // This machine's current token proves a re-login on the same machine, so its own use of
    // the name is no clash. Only ever sent to the server it belongs to.
    let (current_url, _) = resolve_server_url_with_warning(None, &dir);
    let current = read_token(None, &dir).ok().filter(|_| current_url == url);
    let ask = prompt.filter(|_| !args.yes);
    let mut host = match &args.host {
        Some(h) => typed_host(h).ok_or_else(|| usage(format!("{h:?} cannot name a machine")))?,
        None => {
            let suggested = suggested_host(&dir, env_host.as_deref());
            match ask {
                Some(p) => ask_host(p, "Name this machine", &suggested)?,
                None => suggested,
            }
        }
    };
    let mut attempts = 0;
    let token = loop {
        attempts += 1;
        let got = match args.code.as_deref() {
            Some(code) => api.enroll(code.trim(), &host, current.as_deref()).await,
            None => {
                device_flow(
                    &api,
                    &host,
                    current.as_deref(),
                    args.no_browser,
                    out,
                    &hooks,
                )
                .await
            }
        };
        match got {
            Ok(token) => break token,
            Err(ClientError::HostTaken(why)) => match ask {
                Some(p) if attempts < HOST_ATTEMPTS => {
                    super::flow::current().say(out, Level::Warning, &why);
                    host = ask_host(p, "Another name for this machine", &format!("{host}-2"))?;
                }
                _ => {
                    return Err(usage(format!("{why}. Run again with --host <name>.")));
                }
            },
            Err(e) => return Err(e),
        }
    };

    // The URL the user typed is what we saved, not whatever the server advertises.
    let cfg = connected_config(&dir, &old, &url, &host)?;
    save_config(&dir, &cfg)?;
    if let Err(e) = write_token(&dir, &token) {
        let _ = save_config(&dir, &old);
        return Err(e);
    }
    super::flow::current().say(out, Level::Success, format!("Connected to {url} as {host}"));
    Ok(LoginOutcome {
        server_url: url,
        host,
    })
}

async fn device_flow(
    api: &Api,
    host: &str,
    current: Option<&str>,
    no_browser: bool,
    out: &mut dyn Write,
    hooks: &LoginHooks,
) -> Result<String, ClientError> {
    let start = api.login_start(host, current).await?;
    let f = super::flow::current();
    f.note(
        out,
        "Approve this machine",
        &format!("Open    {}\nCode    {}", start.verify_url, start.user_code),
        &format!(
            "To connect this machine, open {} and enter the code {}\n",
            start.verify_url, start.user_code
        ),
    );
    let web = start.verify_url.to_ascii_lowercase();
    if !no_browser && (web.starts_with("http://") || web.starts_with("https://")) {
        (hooks.open)(&start.verify_url);
    }
    if !f.styled() {
        let _ = writeln!(out, "Waiting for approval...");
        let _ = out.flush();
    }
    let spinner = f.spinner("Waiting for approval in the browser");
    let token = poll_approval(api, &start, current, hooks).await;
    match &token {
        Ok(_) => spinner.stop("Approved"),
        Err(_) => spinner.error("Not approved"),
    }
    token
}

/// Polls the device flow until the code is approved, denied or expires.
async fn poll_approval(
    api: &Api,
    start: &crate::client::DeviceStartReply,
    current: Option<&str>,
    hooks: &LoginHooks,
) -> Result<String, ClientError> {
    let mut interval = hooks
        .interval
        .unwrap_or_else(|| clamp_interval(start.interval));
    let deadline = Instant::now() + clamp_expires(start.expires_in);
    let mut failures = 0;
    loop {
        tokio::time::sleep(interval).await;
        if Instant::now() >= deadline {
            return Err(usage("login timed out; run `axl login` again"));
        }
        match api.login_poll(&start.device_code, current).await {
            Ok(PollStatus::Token(token)) => return Ok(token),
            Ok(PollStatus::Pending) => failures = 0,
            Ok(PollStatus::SlowDown) => {
                failures = 0;
                interval = (interval + SLOW_DOWN_STEP).min(MAX_INTERVAL);
            }
            Ok(PollStatus::RateLimited(wait)) => {
                failures = 0;
                let wait = wait
                    .map_or(Duration::ZERO, |s| Duration::from_secs(s).min(MAX_INTERVAL))
                    .min(deadline.saturating_duration_since(Instant::now()));
                tokio::time::sleep(wait).await;
                interval = (interval + SLOW_DOWN_STEP.min(interval)).min(MAX_INTERVAL);
            }
            Ok(PollStatus::Denied) => return Err(usage("login was denied")),
            Ok(PollStatus::Expired) => {
                return Err(usage("login code expired; run `axl login` again"));
            }
            Err(e @ ClientError::Http(_)) => {
                failures += 1;
                if failures >= POLL_FAILURES {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

pub async fn logout(home: &Path, revoke: bool, out: &mut dyn Write) -> Result<(), ClientError> {
    let dir = AxlDir::new(home);
    let token = read_token(None, &dir).ok();
    if revoke && let Some(token) = &token {
        let url = resolve_server_url(std::env::var("AXL_SERVER_URL").ok().as_deref(), &dir);
        match Api::for_target(&dir, &url).revoke_self(token).await {
            Ok(()) => {
                let _ = writeln!(out, "Revoked this machine's token on {url}");
            }
            // Already dead on the server: nothing left to revoke.
            Err(ClientError::Server(m)) if m == "unauthorized" => {}
            // Keep the local token so the user can retry.
            Err(e) => return Err(e),
        }
    }
    if remove_token(&dir)? {
        let _ = writeln!(out, "Logged out");
    } else {
        let _ = writeln!(out, "Not logged in");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_supplied_timings_are_clamped() {
        assert_eq!(clamp_interval(0), DEFAULT_POLL);
        assert_eq!(clamp_interval(1), Duration::from_secs(1));
        assert_eq!(clamp_interval(7), Duration::from_secs(7));
        assert_eq!(clamp_interval(u64::MAX), MAX_INTERVAL);
        assert_eq!(clamp_expires(0), Duration::from_secs(1));
        assert_eq!(clamp_expires(600), Duration::from_secs(600));
        assert_eq!(clamp_expires(u64::MAX), MAX_EXPIRES);
        // Adding a clamped value to Instant::now() cannot overflow.
        let _ = Instant::now() + clamp_expires(u64::MAX);
    }

    #[test]
    fn saved_token_is_offered_only_over_a_safe_path() {
        let ok = |current: &str, new: &str| token_probe_url(current, new).is_some();
        let old_http = "http://10.0.0.5:7420";
        // https: always.
        assert!(ok(old_http, "https://axle.example.com"));
        assert!(ok("https://a.example", "HTTPS://b.example/"));
        // Plain http to loopback, by the parsed host.
        assert!(ok("https://axle.example.com", "http://127.0.0.1:7420"));
        assert!(ok("https://axle.example.com", "http://LOCALHOST:7421"));
        assert!(ok("https://axle.example.com", "http://localhost.:7421"));
        assert!(ok("https://axle.example.com", "http://[::1]:7420"));
        // Plain http to the same normalised host and port as before.
        assert!(ok(old_http, "http://10.0.0.5:7420/"));
        assert!(ok("http://Axle.Example:80", "http://axle.example."));
        // Plain http anywhere else: never.
        for bad in [
            "http://10.0.0.5:8000",
            "http://10.0.0.6:7420",
            "http://attacker.example\\@localhost:7420",
            "http://attacker.example\\@127.0.0.1:7420",
            "http://localhost@attacker.example",
            "http://user@localhost:7420",
            "http://user:pw@127.0.0.1:7420",
            "http://localhost.attacker.example",
            "http://127.0.0.1.nip.io",
            "http://localhost%2eattacker.example",
            "http://[::2]:7420",
            "http://[::ffff:7f00:1]:7420",
            "https://user@axle.example.com",
            "ftp://localhost",
        ] {
            assert!(!ok(old_http, bad), "{bad}");
        }
        assert!(!ok("https://10.0.0.5", "http://10.0.0.5"));
        assert!(!ok("https://axle.example.com", "http://axle.example.com"));
        // The probe goes to the parsed URL: the backslash trick resolves to the attacker's
        // host there too, which is why it is refused above.
        let parsed =
            crate::client::url::parse_server("http://attacker.example\\@localhost:7420").unwrap();
        assert_eq!(parsed.host_str(), Some("attacker.example"));
    }
}
