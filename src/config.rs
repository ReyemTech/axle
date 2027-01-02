use std::net::SocketAddr;

use time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("unsupported database scheme: {0}")]
    UnknownScheme(String),
    #[error(
        "AXL_MIGRATE_DATABASE_URL needs a PostgreSQL DATABASE_URL and must be a PostgreSQL URL \
         itself"
    )]
    MigrateUrl,
    #[error("missing required environment variable {0}")]
    Missing(&'static str),
    #[error("environment variable {0} must not be empty")]
    Empty(&'static str),
    #[error("{0} must be a positive whole number, got {1:?}")]
    BadNumber(&'static str, String),
    #[error("AXL_DB_MIN_CONNECTIONS ({0}) must not exceed AXL_DB_POOL_SIZE ({1})")]
    MinOverPool(u32, u32),
    #[error("invalid AXL_BIND address: {0}")]
    BadBind(String),
    #[error("--role and AXL_ROLE must be web, worker or all (api is an alias of web), got {0:?}")]
    BadRole(String),
    #[error("invalid {0} address: {1}")]
    BadAddress(&'static str, String),
    #[error("AXL_SUPERVISE must be on or off, got {0:?}")]
    BadSupervise(String),
    #[error("invalid AXL_METRICS_BIND address: {0}")]
    BadMetricsBind(String),
    #[error("AXL_METRICS_BIND must differ from the server's own address {0}")]
    MetricsBindClash(SocketAddr),
    #[error("{0} must be true or false (or on or off), got {1:?}")]
    BadBool(&'static str, String),
    #[error("invalid trusted header name: {0:?}")]
    BadHeader(String),
    #[error(
        "AXL_PUBLIC_URL must be an http(s) address with a host and no path, using only letters, \
         digits and . : / - [ ], got {0:?}"
    )]
    BadPublicUrl(String),
    #[error("AXL_GITHUB_WEBHOOK_URL must be an absolute http(s) URL, got {0:?}")]
    BadGithubWebhookUrl(String),
    #[error(
        "AXL_SECRET_KEY must be 32 bytes in standard base64 (for example: openssl rand -base64 32)"
    )]
    BadSecretKey,
    #[error("AXL_ADMIN_SECRET must be at least {0} characters")]
    ShortSecret(usize),
    #[error("AXL_UI_AUTH must be auto, none, secret or trusted-header, got {0:?}")]
    BadUiAuth(String),
    #[error("AXL_UI_AUTH={0} needs {1} to be set")]
    ModeNeeds(&'static str, &'static str),
    #[error(
        "the web UI has no sign-in configured and {0} is not a loopback address. Set \
         AXL_ADMIN_SECRET (at least 16 characters) to sign in with a secret, set \
         AXL_TRUSTED_HEADER behind an auth proxy that sets it, or set AXL_UI_AUTH=none to \
         run the UI without sign-in (only behind a VPN or a proxy that authenticates)"
    )]
    NoUiAuth(SocketAddr),
    #[error("AXL_GITHUB_POLL_SECS must be a whole number of seconds, at least 30, got {0:?}")]
    GithubPollSecs(String),
    #[error("AXL_ENGINE_RECONCILE_SECS must be a whole number of seconds, at least 60, got {0:?}")]
    EngineReconcileSecs(String),
    #[error(
        "AXL_GITHUB_API_URL must be an https address (http only for a loopback host), with no \
         user, query or fragment, got {0:?}"
    )]
    GithubApiUrl(String),
    #[error("AXL_GITHUB_APP_ID and AXL_GITHUB_APP_PRIVATE_KEY must be set together")]
    GithubAppIncomplete,
    #[error("AXL_GITHUB_APP_CLIENT_ID and AXL_GITHUB_APP_CLIENT_SECRET must be set together")]
    GithubAppOAuthIncomplete,
    #[error("AXL_GITHUB_APP_ID must be a positive integer, got {0:?}")]
    GithubAppId(String),
    #[error("AXL_GITHUB_APP_PRIVATE_KEY is not an RSA private key in PEM (PKCS#1 or PKCS#8)")]
    GithubAppKey,
}

/// The requested UI sign-in mode (`AXL_UI_AUTH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAuthMode {
    /// Trusted header if set, else the admin secret if set, else none on a loopback bind,
    /// else refuse to start.
    Auto,
    None,
    Secret,
    TrustedHeader,
}

impl UiAuthMode {
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "none" => Ok(Self::None),
            "secret" => Ok(Self::Secret),
            "trusted-header" => Ok(Self::TrustedHeader),
            _ => Err(ConfigError::BadUiAuth(raw.to_string())),
        }
    }
}

/// How a human signs in to the web UI (agent bearer tokens are unaffected).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAuth {
    /// No sign-in: every UI request is the human. An anonymous session still carries the
    /// CSRF token, and only allowlisted `Host` headers are served (DNS-rebinding guard).
    None,
    /// The login form checks this admin secret.
    Secret(String),
    /// A request carrying `header` (set by an auth proxy) is signed in; the login form takes
    /// `secret` when one is configured.
    TrustedHeader {
        header: String,
        secret: Option<String>,
    },
}

impl UiAuth {
    /// The secret the login form accepts, if any.
    pub fn secret(&self) -> Option<&str> {
        match self {
            UiAuth::None => None,
            UiAuth::Secret(s) => Some(s),
            UiAuth::TrustedHeader { secret, .. } => secret.as_deref(),
        }
    }

    /// The trusted-header-mode header name, if in that mode.
    pub fn trusted_header(&self) -> Option<&str> {
        match self {
            UiAuth::TrustedHeader { header, .. } => Some(header),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            UiAuth::None => "none",
            UiAuth::Secret(_) => "secret",
            UiAuth::TrustedHeader { .. } => "trusted-header",
        }
    }
}

/// Picks the UI sign-in mode from the request, the bind address and what is configured.
pub fn resolve_ui_auth(
    mode: UiAuthMode,
    bind: SocketAddr,
    secret: Option<String>,
    trusted_header: Option<String>,
) -> Result<UiAuth, ConfigError> {
    match mode {
        UiAuthMode::None => Ok(UiAuth::None),
        UiAuthMode::Secret => secret
            .map(UiAuth::Secret)
            .ok_or(ConfigError::ModeNeeds("secret", "AXL_ADMIN_SECRET")),
        UiAuthMode::TrustedHeader => trusted_header
            .map(|header| UiAuth::TrustedHeader { header, secret })
            .ok_or(ConfigError::ModeNeeds(
                "trusted-header",
                "AXL_TRUSTED_HEADER",
            )),
        UiAuthMode::Auto => match (trusted_header, secret) {
            (Some(header), secret) => Ok(UiAuth::TrustedHeader { header, secret }),
            (None, Some(secret)) => Ok(UiAuth::Secret(secret)),
            (None, None) if bind.ip().is_loopback() => Ok(UiAuth::None),
            (None, None) => Err(ConfigError::NoUiAuth(bind)),
        },
    }
}

/// The host part of a `Host` header or allowlist entry, lowercased and without the port
/// (`[::1]:7420` is `[::1]`, `Example.com:80` is `example.com`).
pub fn host_without_port(raw: &str) -> String {
    let raw = raw.trim();
    let host = if raw.starts_with('[') {
        raw.split_inclusive(']').next().unwrap_or(raw)
    } else {
        match raw.rsplit_once(':') {
            Some((host, port))
                if !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit()) =>
            {
                host
            }
            _ => raw,
        }
    };
    host.to_ascii_lowercase()
}

/// Hosts the UI answers to with any port: loopback names, the bind host (unless it is a
/// wildcard) and `AXL_ALLOWED_HOSTS` (comma-separated).
fn allowed_hosts(bind: SocketAddr, extra: Option<&str>) -> Vec<String> {
    let mut hosts: Vec<String> = ["localhost", "127.0.0.1", "[::1]"]
        .into_iter()
        .map(String::from)
        .collect();
    if !bind.ip().is_unspecified() {
        hosts.push(match bind {
            SocketAddr::V4(a) => a.ip().to_string(),
            SocketAddr::V6(a) => format!("[{}]", a.ip()),
        });
    }
    for entry in extra.unwrap_or_default().split(',') {
        let host = host_without_port(entry);
        if !host.is_empty() {
            hosts.push(host);
        }
    }
    hosts.sort();
    hosts.dedup();
    hosts
}

/// Command-line values that take precedence over the environment (`axl serve` flags).
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub bind: Option<SocketAddr>,
    pub trusted_header: Option<String>,
    /// `axl serve --role`: takes precedence over `AXL_ROLE`.
    pub role: Option<String>,
}

/// Shortest accepted `AXL_ADMIN_SECRET`, in characters (ignoring surrounding whitespace).
pub const ADMIN_SECRET_MIN: usize = 16;

/// A trusted-header-mode header name: blank means off; otherwise it must be a valid HTTP
/// header name.
pub fn trusted_header_name(raw: &str) -> Result<Option<String>, ConfigError> {
    let name = raw.trim();
    if name.is_empty() {
        return Ok(None);
    }
    axum::http::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| ConfigError::BadHeader(name.to_string()))?;
    Ok(Some(name.to_string()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Sqlite(String),
    Postgres(PgUrls),
}

pub use crate::shared::backup::sqlite_url_file;

/// Where a PostgreSQL server connects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgUrls {
    /// `DATABASE_URL`: the runtime role, which serves every request.
    pub url: String,
    /// `AXL_MIGRATE_DATABASE_URL`: the role that owns the schema and runs the migrations,
    /// then grants the runtime role what it needs. `None`: the runtime role migrates.
    pub migrate_url: Option<String>,
}

impl PgUrls {
    /// The runtime URL alone: it migrates too.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            migrate_url: None,
        }
    }
}

impl Backend {
    /// The database file of a SQLite URL (`sqlite://./axl.db?mode=rwc` is `./axl.db`);
    /// `None` for PostgreSQL and for an in-memory database.
    pub fn sqlite_file(&self) -> Option<std::path::PathBuf> {
        match self {
            Backend::Sqlite(url) => sqlite_url_file(url),
            Backend::Postgres(_) => None,
        }
    }

    pub fn from_url(url: &str) -> Result<Backend, ConfigError> {
        let scheme = url.split_once(':').map_or(url, |(s, _)| s);
        match scheme {
            "sqlite" => Ok(Backend::Sqlite(url.to_string())),
            "postgres" | "postgresql" => Ok(Backend::Postgres(PgUrls::new(url))),
            other => Err(ConfigError::UnknownScheme(other.to_string())),
        }
    }

    /// `from_url`, with the PostgreSQL migration URL when one is set. A migration URL is
    /// refused for SQLite, which has one role, and must itself be a PostgreSQL URL.
    pub fn from_urls(url: &str, migrate_url: Option<&str>) -> Result<Backend, ConfigError> {
        let mut backend = Self::from_url(url)?;
        let Some(migrate) = migrate_url.map(str::trim).filter(|m| !m.is_empty()) else {
            return Ok(backend);
        };
        match (&mut backend, Self::from_url(migrate)?) {
            (Backend::Postgres(urls), Backend::Postgres(_)) => {
                urls.migrate_url = Some(migrate.to_string());
            }
            _ => return Err(ConfigError::MigrateUrl),
        }
        Ok(backend)
    }
}

/// Which parts of `axl serve` run in this process (`--role`, else `AXL_ROLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerRole {
    /// Serves `/v1`, `/mcp`, `/ui` and the event streams; runs no background work.
    /// `api` is accepted as an alias (its name before 0.3).
    Web,
    /// Runs the background work (behind the leader lease on PostgreSQL) and serves only
    /// the probes and metrics.
    Worker,
    /// Both.
    All,
}

impl ServerRole {
    /// Parses `web` (or its alias `api`), `worker` or `all`, ignoring surrounding space.
    pub fn parse(raw: String) -> Result<Self, ConfigError> {
        match raw.trim() {
            "web" | "api" => Ok(Self::Web),
            "worker" => Ok(Self::Worker),
            "all" => Ok(Self::All),
            _ => Err(ConfigError::BadRole(raw)),
        }
    }

    /// The canonical name: `web`, `worker` or `all`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Worker => "worker",
            Self::All => "all",
        }
    }

    /// Whether this process serves the API, the UI and the event streams.
    pub fn serves_web(self) -> bool {
        self != Self::Worker
    }

    /// Whether this process runs background work (jobs, tickers, the delivery engine).
    pub fn runs_background(self) -> bool {
        self != Self::Web
    }
}

impl std::fmt::Display for ServerRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub backend: Backend,
    pub role: ServerRole,
    /// Maximum runtime database connections (`AXL_DB_POOL_SIZE`), unset to keep SQLx's
    /// backend default. In-memory SQLite always uses one connection.
    pub db_pool_size: Option<u32>,
    /// Connections the runtime pool keeps open (`AXL_DB_MIN_CONNECTIONS`), unset for SQLx's 0.
    pub db_min_connections: Option<u32>,
    /// Seconds an idle pool connection lives (`AXL_DB_IDLE_TIMEOUT_SECS`), unset for SQLx's 600.
    pub db_idle_timeout_secs: Option<u32>,
    /// Tokio worker threads of `axl serve` (`AXL_WORKER_THREADS`), unset for one per core.
    pub worker_threads: Option<u32>,
    /// SQLite lock wait (`AXL_SQLITE_BUSY_TIMEOUT_SECS`, default 5).
    pub sqlite_busy_timeout_secs: u32,
    pub bind: SocketAddr,
    /// How a human signs in to the web UI (`AXL_UI_AUTH`, see [`resolve_ui_auth`]).
    pub ui_auth: UiAuth,
    /// Hosts (lowercase, no port) the UI answers to when `ui_auth` is none.
    pub allowed_hosts: Vec<String>,
    pub lease_ttl: Duration,
    pub presence_stale: Duration,
    pub idle_renew_cap: Duration,
    /// Per-token sustained request rate (`AXL_RATE_LIMIT_PER_SEC`, default 20).
    pub rate_limit_per_sec: u32,
    /// Per-token burst size (`AXL_RATE_LIMIT_BURST`, default 100).
    pub rate_limit_burst: u32,
    /// The deprecated `AXL_DONE_AUTO_ACK_DAYS` (1 or more, capped at 90), `None` when unset.
    /// It is only the built-in default of the `done.auto_ack_days` setting, which the owner's
    /// defaults and each project override.
    pub done_auto_ack_days: Option<u32>,
    /// Longest chain of work requests (`AXL_WAKE_MAX_DEPTH`, default 2).
    pub wake_max_depth: u32,
    /// Days of wake log kept (`AXL_WAKE_LOG_RETENTION_DAYS`, default 30); an hourly sweep
    /// deletes older rows. 0 keeps the log forever.
    pub wake_log_retention_days: u32,
    /// Hours a wake for a session that stopped heartbeating (a sleeping laptop) is held
    /// before it is dropped (`AXL_WAKE_HOLD_HOURS`, default 24). 0 skips such wakes.
    pub wake_hold_hours: u32,
    /// Days the event outbox is kept (`AXL_OUTBOX_RETENTION_DAYS`, default 30). 0 disables
    /// pruning.
    pub outbox_retention_days: u32,
    /// A web UI request that takes at least this long logs one `slow ui request` line with
    /// its profile (`AXL_SLOW_REQUEST_MS`, default 1000; 0 turns the line off).
    pub slow_request_ms: u32,
    /// Mark the UI session cookie `Secure` (`AXL_COOKIE_SECURE`, default false). Set it
    /// whenever the UI is reached over https, e.g. behind a TLS ingress.
    pub cookie_secure: bool,
    /// The address clients reach this server at (`AXL_PUBLIC_URL`), without a trailing `/`.
    pub public_url: Option<String>,
    /// Where GitHub delivers webhooks (`AXL_GITHUB_WEBHOOK_URL`), when that public address
    /// differs from `AXL_PUBLIC_URL` (a private UI behind a public hooks host). Unset: the
    /// public URL plus the webhook path.
    pub github_webhook_url: Option<String>,
    /// Header naming the client IP behind a proxy (`AXL_TRUSTED_PROXY_HEADER`); its right-most
    /// entry keys the per-IP limits. Unset: the socket address is used and the header ignored.
    pub trusted_proxy_header: Option<String>,
    /// Price overrides merged over the built-in table (`AXL_PRICES_FILE`; blank = none).
    pub prices_file: Option<std::path::PathBuf>,
    /// Variables earlier releases read and this one ignores (set, they are named in a
    /// startup warning): `AXL_ENGINE_SHADOW`, `AXL_ENGINE_RULES_FORCE_POLLER`,
    /// `AXL_GITHUB_MAX_REQUESTS_PER_CYCLE` (DE 8/8 removed the old GitHub poller).
    pub retired_env: Vec<&'static str>,
    /// The GitHub delivery source (`AXL_GITHUB_*`).
    pub github: crate::delivery::github::GithubConfig,
    /// AXL_ENGINE_RECONCILE_SECS (default 600, at least 60).
    pub engine_reconcile: std::time::Duration,
    /// AXL_ENGINE_LOG_RETENTION_DAYS (default 30; 0 keeps forever).
    pub engine_log_retention_days: u32,
    /// How often `GET /v1/operator/events` re-checks its token (30 s; no variable, tests
    /// shorten it), so a revoked token's stream ends.
    pub operator_stream_recheck: std::time::Duration,
    /// The key that seals delivery webhook secrets (`AXL_SECRET_KEY`); webhooks are off
    /// without it.
    pub secret_key: Option<crate::delivery::seal::SecretKey>,
    /// Where the unauthenticated Prometheus listener serves `GET /metrics`
    /// (`AXL_METRICS_BIND`); unset or blank: no metrics listener.
    pub metrics_bind: Option<SocketAddr>,
    /// Under `--role all`, whether `axl serve` supervises a `web` and a `worker` child
    /// process (`AXL_SUPERVISE`, default on; `off` runs every role in one process).
    pub supervise: bool,
    /// Where the supervised worker child listens for its probes (`AXL_WORKER_BIND`); unset:
    /// loopback, the port after `bind`'s.
    pub worker_bind: Option<SocketAddr>,
    /// The supervised worker child's own metrics listener (`AXL_WORKER_METRICS_BIND`);
    /// unset: the web child's `/metrics` merges the worker's series instead.
    pub worker_metrics_bind: Option<SocketAddr>,
    /// This process is a supervised child (`AXL_SUPERVISED=1`, set by the supervisor).
    pub supervised: bool,
    /// Serve the UI component gallery at `/ui/components` (`AXL_UI_GALLERY`, default off): a
    /// development page that renders every component in every state, for visual review.
    pub ui_gallery: bool,
    /// Serve the React UI for the pages it has taken over (`AXL_UI_REACT`, default on); off,
    /// every such URL serves its classic page (as `?classic=1` does for one request).
    pub ui_react: bool,
}

/// The server cannot tell clients its own address: it is bound beyond loopback and
/// `AXL_PUBLIC_URL` is unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "set AXL_PUBLIC_URL to this server's public address (for example https://axle.example.com)"
)]
pub struct MissingPublicUrl;

/// A validated `AXL_PUBLIC_URL`: trimmed, no trailing `/`. The value is spliced into a shell
/// script, so only a conservative character set is accepted.
fn parse_public_url(raw: &str) -> Result<Option<String>, ConfigError> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let bad = || ConfigError::BadPublicUrl(raw.to_string());
    let url = value.strip_suffix('/').unwrap_or(value);
    let safe = |c: char| c.is_ascii_alphanumeric() || ".:/-[]".contains(c);
    if !url.chars().all(safe) {
        return Err(bad());
    }
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(bad)?;
    if rest.is_empty() || rest.contains('/') || rest.starts_with(':') {
        return Err(bad());
    }
    Ok(Some(url.to_string()))
}

/// A validated `AXL_GITHUB_WEBHOOK_URL`: trimmed, an absolute http(s) URL with a host.
fn parse_github_webhook_url(raw: &str) -> Result<Option<String>, ConfigError> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(None);
    }
    match url::Url::parse(value) {
        Ok(u)
            if matches!(u.scheme(), "http" | "https")
                && u.host_str().is_some_and(|h| !h.is_empty()) =>
        {
            Ok(Some(value.to_string()))
        }
        _ => Err(ConfigError::BadGithubWebhookUrl(raw.to_string())),
    }
}

const DEFAULT_BIND: &str = "127.0.0.1:7420";

/// A required variable that is set and not blank.
fn required(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
) -> Result<String, ConfigError> {
    let value = get(name).ok_or(ConfigError::Missing(name))?;
    if value.trim().is_empty() {
        return Err(ConfigError::Empty(name));
    }
    Ok(value)
}

/// An optional positive integer variable, `default` when unset.
fn positive(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: u32,
) -> Result<u32, ConfigError> {
    match get(name) {
        None => Ok(default),
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(ConfigError::BadNumber(name, raw)),
        },
    }
}

/// An optional positive integer variable, `None` when unset.
fn optional_positive(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
) -> Result<Option<u32>, ConfigError> {
    get(name).map(|_| positive(get, name, 1)).transpose()
}

/// `AXL_WORKER_THREADS`, read before the runtime (and so before `ServerConfig`) exists.
pub fn worker_threads_from_env() -> Result<Option<u32>, ConfigError> {
    optional_positive(&|k: &str| std::env::var(k).ok(), "AXL_WORKER_THREADS")
}

/// An optional integer variable, 0 or more, `default` when unset.
fn non_negative(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: u32,
) -> Result<u32, ConfigError> {
    match get(name) {
        None => Ok(default),
        Some(raw) => raw
            .trim()
            .parse::<u32>()
            .map_err(|_| ConfigError::BadNumber(name, raw)),
    }
}

/// An optional boolean variable (`true`/`false`/`1`/`0`, any case), `default` when unset.
/// An optional socket address variable: unset or blank is `None`.
fn optional_addr(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
) -> Result<Option<SocketAddr>, ConfigError> {
    match get(name).filter(|raw| !raw.trim().is_empty()) {
        None => Ok(None),
        Some(raw) => parse_addr(&raw)
            .map(Some)
            .ok_or(ConfigError::BadAddress(name, raw)),
    }
}

fn boolean(
    get: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: bool,
) -> Result<bool, ConfigError> {
    match get(name) {
        None => Ok(default),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "on" => Ok(true),
            "false" | "0" | "off" => Ok(false),
            _ => Err(ConfigError::BadBool(name, raw)),
        },
    }
}

/// The backend named by `DATABASE_URL` (what the admin commands need, without the server's
/// other settings).
pub fn backend_from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Backend, ConfigError> {
    Backend::from_urls(
        &required(&get, "DATABASE_URL")?,
        get("AXL_MIGRATE_DATABASE_URL").as_deref(),
    )
}

pub fn backend_from_env() -> Result<Backend, ConfigError> {
    backend_from_lookup(|k| std::env::var(k).ok())
}

impl ServerConfig {
    /// Whether the heartbeat path is trimmed (Postgres only, where each store call is its own
    /// transaction): presence written every half `presence_stale`, an unchanged report not
    /// rewritten, and no summary reads for a bridge that asks for none. SQLite keeps every
    /// heartbeat in full.
    pub fn trims_heartbeats(&self) -> bool {
        matches!(self.backend, Backend::Postgres(_))
    }

    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Builds config from an arbitrary variable lookup (testable without mutating the process env).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        Self::from_lookup_with(get, Overrides::default())
    }

    /// Like [`ServerConfig::from_env`], with `axl serve` flags taking precedence.
    pub fn from_env_with(overrides: Overrides) -> Result<Self, ConfigError> {
        Self::from_lookup_with(|k| std::env::var(k).ok(), overrides)
    }

    pub fn from_lookup_with(
        get: impl Fn(&str) -> Option<String>,
        overrides: Overrides,
    ) -> Result<Self, ConfigError> {
        let url = required(&get, "DATABASE_URL")?;
        let role = overrides
            .role
            .clone()
            .or_else(|| get("AXL_ROLE"))
            .map(ServerRole::parse)
            .transpose()?
            .unwrap_or(ServerRole::All);
        let mode = if role == ServerRole::Worker {
            UiAuthMode::None
        } else {
            match get("AXL_UI_AUTH") {
                Some(raw) => UiAuthMode::parse(&raw)?,
                None => UiAuthMode::Auto,
            }
        };
        // A set secret must be usable, unless the UI is explicitly without sign-in.
        let admin_secret = match get("AXL_ADMIN_SECRET") {
            Some(_) if mode == UiAuthMode::None => None,
            Some(_) => {
                let secret = required(&get, "AXL_ADMIN_SECRET")?;
                if secret.trim().chars().count() < ADMIN_SECRET_MIN {
                    return Err(ConfigError::ShortSecret(ADMIN_SECRET_MIN));
                }
                Some(secret)
            }
            None => None,
        };
        let bind = match overrides.bind {
            Some(bind) => bind,
            None => parse_bind(&get("AXL_BIND").unwrap_or_else(|| DEFAULT_BIND.to_string()))?,
        };
        let metrics_bind = parse_metrics_bind(get("AXL_METRICS_BIND").as_deref(), bind)?;
        let trusted_header = match overrides
            .trusted_header
            .or_else(|| get("AXL_TRUSTED_HEADER"))
        {
            Some(raw) => trusted_header_name(&raw)?,
            None => None,
        };
        let public_url = match get("AXL_PUBLIC_URL") {
            Some(raw) => parse_public_url(&raw)?,
            None => None,
        };
        let trusted_proxy_header = match get("AXL_TRUSTED_PROXY_HEADER") {
            Some(raw) => trusted_header_name(&raw)?,
            None => None,
        };
        let db_pool_size = optional_positive(&get, "AXL_DB_POOL_SIZE")?;
        let db_min_connections = get("AXL_DB_MIN_CONNECTIONS")
            .map(|_| non_negative(&get, "AXL_DB_MIN_CONNECTIONS", 0))
            .transpose()?;
        if let (Some(min), Some(size)) = (db_min_connections, db_pool_size)
            && min > size
        {
            return Err(ConfigError::MinOverPool(min, size));
        }
        let db_idle_timeout_secs = optional_positive(&get, "AXL_DB_IDLE_TIMEOUT_SECS")?;
        let worker_threads = optional_positive(&get, "AXL_WORKER_THREADS")?;
        let sqlite_busy_timeout_secs = positive(&get, "AXL_SQLITE_BUSY_TIMEOUT_SECS", 5)?;
        Ok(Self {
            backend: Backend::from_urls(&url, get("AXL_MIGRATE_DATABASE_URL").as_deref())?,
            role,
            db_pool_size,
            db_min_connections,
            db_idle_timeout_secs,
            worker_threads,
            sqlite_busy_timeout_secs,
            bind,
            ui_auth: resolve_ui_auth(mode, bind, admin_secret, trusted_header)?,
            allowed_hosts: allowed_hosts(bind, get("AXL_ALLOWED_HOSTS").as_deref()),
            lease_ttl: Duration::minutes(15),
            presence_stale: Duration::seconds(90),
            idle_renew_cap: Duration::hours(2),
            rate_limit_per_sec: positive(&get, "AXL_RATE_LIMIT_PER_SEC", 20)?,
            rate_limit_burst: positive(&get, "AXL_RATE_LIMIT_BURST", 100)?,
            done_auto_ack_days: match get("AXL_DONE_AUTO_ACK_DAYS") {
                None => None,
                Some(_) => Some(positive(&get, "AXL_DONE_AUTO_ACK_DAYS", 7)?.min(90)),
            },
            wake_max_depth: positive(&get, "AXL_WAKE_MAX_DEPTH", 2)?,
            wake_log_retention_days: non_negative(&get, "AXL_WAKE_LOG_RETENTION_DAYS", 30)?,
            wake_hold_hours: non_negative(&get, "AXL_WAKE_HOLD_HOURS", 24)?,
            outbox_retention_days: non_negative(&get, "AXL_OUTBOX_RETENTION_DAYS", 30)?,
            slow_request_ms: non_negative(&get, "AXL_SLOW_REQUEST_MS", 1000)?,
            cookie_secure: boolean(&get, "AXL_COOKIE_SECURE", false)?,
            public_url,
            github_webhook_url: match get("AXL_GITHUB_WEBHOOK_URL") {
                Some(raw) => parse_github_webhook_url(&raw)?,
                None => None,
            },
            trusted_proxy_header,
            prices_file: get("AXL_PRICES_FILE")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from),
            retired_env: [
                "AXL_ENGINE_SHADOW",
                "AXL_ENGINE_RULES_FORCE_POLLER",
                "AXL_GITHUB_MAX_REQUESTS_PER_CYCLE",
            ]
            .into_iter()
            .filter(|name| get(name).is_some())
            .collect(),
            github: crate::delivery::github::GithubConfig::from_lookup(&get)?,
            engine_reconcile: match get("AXL_ENGINE_RECONCILE_SECS") {
                None => std::time::Duration::from_secs(600),
                Some(raw) => match raw.trim().parse::<u64>() {
                    Ok(n) if n >= 60 => std::time::Duration::from_secs(n),
                    _ => return Err(ConfigError::EngineReconcileSecs(raw)),
                },
            },
            engine_log_retention_days: non_negative(&get, "AXL_ENGINE_LOG_RETENTION_DAYS", 30)?,
            operator_stream_recheck: std::time::Duration::from_secs(30),
            secret_key: match get("AXL_SECRET_KEY") {
                Some(raw) if !raw.trim().is_empty() => {
                    Some(crate::delivery::seal::SecretKey::from_base64(&raw)?)
                }
                _ => None,
            },
            metrics_bind,
            supervise: match get("AXL_SUPERVISE") {
                None => true,
                Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                    "" | "on" | "true" | "1" => true,
                    "off" | "false" | "0" => false,
                    _ => return Err(ConfigError::BadSupervise(raw)),
                },
            },
            worker_bind: optional_addr(&get, "AXL_WORKER_BIND")?,
            worker_metrics_bind: optional_addr(&get, "AXL_WORKER_METRICS_BIND")?,
            supervised: get(crate::supervise::SUPERVISED_ENV).is_some_and(|v| v.trim() == "1"),
            ui_gallery: boolean(&get, "AXL_UI_GALLERY", false)?,
            ui_react: boolean(&get, "AXL_UI_REACT", true)?,
        })
    }

    /// The address to give clients: `AXL_PUBLIC_URL` if set; on a loopback bind, the request's
    /// `Host` when it names a loopback host, else the bind address; otherwise an error (a
    /// `Host` header on a reachable server is client-controlled and the scheme is unknown
    /// behind a TLS proxy).
    pub fn advertised_url(&self, host_header: Option<&str>) -> Result<String, MissingPublicUrl> {
        if let Some(url) = &self.public_url {
            return Ok(url.clone());
        }
        if !self.bind.ip().is_loopback() {
            return Err(MissingPublicUrl);
        }
        if let Some(host) = host_header.map(str::trim)
            && matches!(
                host_without_port(host).as_str(),
                "127.0.0.1" | "localhost" | "[::1]"
            )
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".:-[]".contains(c))
        {
            return Ok(format!("http://{host}"));
        }
        Ok(format!("http://{}", self.bind))
    }

    /// Whether the UI answers a request for `host` (a `Host` header value, port allowed).
    pub fn host_allowed(&self, host: &str) -> bool {
        let host = host_without_port(host);
        self.allowed_hosts.contains(&host)
    }

    /// The UI has no sign-in and is reachable beyond this machine.
    pub fn ui_exposed_without_auth(&self) -> bool {
        self.ui_auth == UiAuth::None && !self.bind.ip().is_loopback()
    }
}

/// An `AXL_BIND` value: a socket address, or `localhost:<port>` (loopback IPv4).
fn parse_bind(raw: &str) -> Result<SocketAddr, ConfigError> {
    parse_addr(raw).ok_or_else(|| ConfigError::BadBind(raw.to_string()))
}

/// An `AXL_METRICS_BIND` value, in the same forms as `AXL_BIND`; unset or blank is `None`
/// (no metrics listener). It may not be the server's own address `bind` (port 0, "any free
/// port", never clashes).
fn parse_metrics_bind(
    raw: Option<&str>,
    bind: SocketAddr,
) -> Result<Option<SocketAddr>, ConfigError> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(None);
    };
    let addr = parse_addr(raw).ok_or_else(|| ConfigError::BadMetricsBind(raw.to_string()))?;
    let overlaps =
        addr.ip() == bind.ip() || addr.ip().is_unspecified() || bind.ip().is_unspecified();
    if addr.port() != 0 && addr.port() == bind.port() && overlaps {
        return Err(ConfigError::MetricsBindClash(bind));
    }
    Ok(Some(addr))
}

/// A socket address, or `localhost:<port>` (loopback IPv4).
fn parse_addr(raw: &str) -> Option<SocketAddr> {
    if let Ok(addr) = raw.trim().parse() {
        return Some(addr);
    }
    raw.trim()
        .strip_prefix("localhost:")
        .and_then(|port| port.parse::<u16>().ok())
        .map(|port| SocketAddr::from(([127, 0, 0, 1], port)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::Duration;

    #[test]
    fn sqlite_url_selects_sqlite() {
        assert!(matches!(
            Backend::from_url("sqlite://./axl.db").unwrap(),
            Backend::Sqlite(_)
        ));
    }
    #[test]
    fn sqlite_url_names_its_file() {
        use std::path::PathBuf;
        let f = |u: &str| sqlite_url_file(u);
        assert_eq!(f("sqlite://./axl.db"), Some(PathBuf::from("./axl.db")));
        assert_eq!(
            f("sqlite:///data/axl.db?mode=rwc"),
            Some(PathBuf::from("/data/axl.db"))
        );
        assert_eq!(f("sqlite:axl.db"), Some(PathBuf::from("axl.db")));
        assert_eq!(f("sqlite::memory:"), None);
        assert_eq!(f("sqlite://x.db?mode=memory&cache=shared"), None);
        assert_eq!(f("postgres://x/y"), None);
        // As SQLx reads it: no host part, percent-decoded.
        assert_eq!(
            f("sqlite://localhost/var/axl.db"),
            Some(PathBuf::from("localhost/var/axl.db"))
        );
        assert_eq!(
            f("sqlite://my%20dir/a.db"),
            Some(PathBuf::from("my dir/a.db"))
        );
    }
    #[test]
    fn postgres_url_selects_postgres() {
        assert!(matches!(
            Backend::from_url("postgres://u@h/db").unwrap(),
            Backend::Postgres(_)
        ));
    }
    #[test]
    fn migrate_url_is_postgres_only() {
        let lookup = |db: &'static str, migrate: Option<&'static str>| {
            move |k: &str| match k {
                "DATABASE_URL" => Some(db.to_string()),
                "AXL_MIGRATE_DATABASE_URL" => migrate.map(str::to_string),
                _ => None,
            }
        };
        assert_eq!(
            backend_from_lookup(lookup("postgres://app@h/db", Some("postgres://owner@h/db")))
                .unwrap(),
            Backend::Postgres(PgUrls {
                url: "postgres://app@h/db".into(),
                migrate_url: Some("postgres://owner@h/db".into()),
            })
        );
        // Blank is unset.
        assert_eq!(
            backend_from_lookup(lookup("postgres://app@h/db", Some(" "))).unwrap(),
            Backend::Postgres(PgUrls::new("postgres://app@h/db"))
        );
        for (db, migrate) in [
            ("sqlite://./axl.db", "postgres://owner@h/db"),
            ("postgres://app@h/db", "sqlite://./other.db"),
        ] {
            assert!(matches!(
                backend_from_lookup(lookup(db, Some(migrate))),
                Err(ConfigError::MigrateUrl)
            ));
        }
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("postgres://app@h/db".into()),
            "AXL_MIGRATE_DATABASE_URL" => Some("postgres://owner@h/db".into()),
            _ => None,
        })
        .unwrap();
        assert!(matches!(
            config.backend,
            Backend::Postgres(PgUrls {
                migrate_url: Some(_),
                ..
            })
        ));
    }
    #[test]
    fn unknown_scheme_errors_with_scheme() {
        let e = Backend::from_url("mysql://x").unwrap_err();
        assert!(e.to_string().contains("mysql"));
    }
    #[test]
    fn defaults() {
        let c = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite://./axl.db".into()),
            "AXL_ADMIN_SECRET" => Some("s3cret-s3cret-s3cret".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.lease_ttl, Duration::minutes(15));
        assert_eq!(c.presence_stale, Duration::seconds(90));
        assert_eq!(c.idle_renew_cap, Duration::hours(2));
        assert_eq!(c.bind.to_string(), "127.0.0.1:7420");
        assert_eq!(c.rate_limit_per_sec, 20);
        assert_eq!(c.rate_limit_burst, 100);
        assert_eq!(c.done_auto_ack_days, None);
        assert_eq!(c.wake_log_retention_days, 30);
        assert_eq!(c.wake_hold_hours, 24);
        assert_eq!(c.outbox_retention_days, 30);
        assert_eq!(c.slow_request_ms, 1000);
        assert_eq!(c.db_pool_size, None);
        assert_eq!(c.sqlite_busy_timeout_secs, 5);
        assert!(!c.cookie_secure);
        assert_eq!(c.ui_auth, UiAuth::Secret("s3cret-s3cret-s3cret".into()));
    }

    #[test]
    fn engine_config_defaults() {
        let c = ServerConfig::from_lookup(lookup(&[
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ]))
        .unwrap();
        assert_eq!(c.engine_reconcile, std::time::Duration::from_secs(600));
        assert_eq!(c.engine_log_retention_days, 30);
        assert!(c.retired_env.is_empty());
    }

    #[test]
    fn engine_config_parses() {
        let base = [
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };
        let c = with(&[
            ("AXL_ENGINE_RECONCILE_SECS", "120"),
            ("AXL_ENGINE_LOG_RETENTION_DAYS", "0"),
        ])
        .unwrap();
        assert_eq!(c.engine_reconcile, std::time::Duration::from_secs(120));
        assert_eq!(c.engine_log_retention_days, 0);
        let c = with(&[
            ("AXL_ENGINE_SHADOW", "true"),
            ("AXL_GITHUB_MAX_REQUESTS_PER_CYCLE", "1"),
        ])
        .unwrap();
        assert_eq!(
            c.retired_env,
            vec!["AXL_ENGINE_SHADOW", "AXL_GITHUB_MAX_REQUESTS_PER_CYCLE"]
        );
        let e = with(&[("AXL_ENGINE_RECONCILE_SECS", "59")]).unwrap_err();
        assert!(matches!(e, ConfigError::EngineReconcileSecs(_)), "{e}");
    }

    #[test]
    fn wake_log_retention_days() {
        let base = [
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };
        for (raw, days) in [("7", 7), ("0", 0), (" 90 ", 90)] {
            let c = with(&[("AXL_WAKE_LOG_RETENTION_DAYS", raw)]).unwrap();
            assert_eq!(c.wake_log_retention_days, days, "{raw:?}");
        }
        for bad in ["-1", "month", "1.5", ""] {
            let e = with(&[("AXL_WAKE_LOG_RETENTION_DAYS", bad)]).unwrap_err();
            assert!(
                matches!(e, ConfigError::BadNumber("AXL_WAKE_LOG_RETENTION_DAYS", _)),
                "{bad:?}: {e}"
            );
        }
    }

    #[test]
    fn outbox_retention_days_accepts_zero_or_positive_whole_days() {
        let base = [
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };
        for (raw, days) in [("7", 7), ("0", 0), (" 90 ", 90)] {
            let c = with(&[("AXL_OUTBOX_RETENTION_DAYS", raw)]).unwrap();
            assert_eq!(c.outbox_retention_days, days, "{raw:?}");
        }
        for bad in ["-1", "month", "1.5", ""] {
            let e = with(&[("AXL_OUTBOX_RETENTION_DAYS", bad)]).unwrap_err();
            assert!(
                matches!(e, ConfigError::BadNumber("AXL_OUTBOX_RETENTION_DAYS", _)),
                "{bad:?}: {e}"
            );
        }
    }

    #[test]
    fn database_pool_and_sqlite_busy_timeout() {
        let with = |extra: &[(&'static str, &'static str)]| {
            let base = [
                ("DATABASE_URL", "sqlite://./axl.db"),
                ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
            ];
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };

        let config = with(&[
            ("AXL_DB_POOL_SIZE", "7"),
            ("AXL_SQLITE_BUSY_TIMEOUT_SECS", "12"),
        ])
        .unwrap();
        assert_eq!(config.db_pool_size, Some(7));
        assert_eq!(config.sqlite_busy_timeout_secs, 12);
        assert_eq!(
            (
                config.db_min_connections,
                config.db_idle_timeout_secs,
                config.worker_threads
            ),
            (None, None, None)
        );

        let config = with(&[
            ("AXL_DB_POOL_SIZE", "7"),
            ("AXL_DB_MIN_CONNECTIONS", "7"),
            ("AXL_DB_IDLE_TIMEOUT_SECS", "30"),
            ("AXL_WORKER_THREADS", " 3 "),
        ])
        .unwrap();
        assert_eq!(config.db_min_connections, Some(7));
        assert_eq!(config.db_idle_timeout_secs, Some(30));
        assert_eq!(config.worker_threads, Some(3));
        // A minimum of 0 is SQLx's own default, so it is accepted.
        let config = with(&[("AXL_DB_MIN_CONNECTIONS", "0")]).unwrap();
        assert_eq!(config.db_min_connections, Some(0));

        for (name, value) in [
            ("AXL_DB_POOL_SIZE", "0"),
            ("AXL_SQLITE_BUSY_TIMEOUT_SECS", "0"),
            ("AXL_DB_IDLE_TIMEOUT_SECS", "0"),
            ("AXL_WORKER_THREADS", "0"),
            ("AXL_DB_POOL_SIZE", "lots"),
            ("AXL_DB_MIN_CONNECTIONS", "-1"),
            ("AXL_DB_MIN_CONNECTIONS", "some"),
            ("AXL_DB_IDLE_TIMEOUT_SECS", "1m"),
            ("AXL_WORKER_THREADS", "many"),
        ] {
            assert!(
                matches!(
                    with(&[(name, value)]),
                    Err(ConfigError::BadNumber(got, _)) if got == name
                ),
                "{name}={value}"
            );
        }
        assert!(matches!(
            with(&[("AXL_DB_POOL_SIZE", "4"), ("AXL_DB_MIN_CONNECTIONS", "5")]),
            Err(ConfigError::MinOverPool(5, 4))
        ));
    }

    #[test]
    fn done_auto_ack_days() {
        let base = [
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };
        assert_eq!(
            with(&[("AXL_DONE_AUTO_ACK_DAYS", "3")])
                .unwrap()
                .done_auto_ack_days,
            Some(3)
        );
        assert_eq!(
            with(&[("AXL_DONE_AUTO_ACK_DAYS", "1")])
                .unwrap()
                .done_auto_ack_days,
            Some(1)
        );
        // The setting takes at most 90 days, so the fallback is capped there.
        assert_eq!(
            with(&[("AXL_DONE_AUTO_ACK_DAYS", "365")])
                .unwrap()
                .done_auto_ack_days,
            Some(90)
        );
        for bad in ["0", "-1", "week", "1.5", ""] {
            let e = with(&[("AXL_DONE_AUTO_ACK_DAYS", bad)]).unwrap_err();
            assert!(
                matches!(e, ConfigError::BadNumber("AXL_DONE_AUTO_ACK_DAYS", _)),
                "{bad}: {e}"
            );
            assert!(e.to_string().contains("AXL_DONE_AUTO_ACK_DAYS"));
        }
    }

    #[test]
    fn wake_max_depth() {
        let base = [
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };
        assert_eq!(with(&[]).unwrap().wake_max_depth, 2);
        assert_eq!(
            with(&[("AXL_WAKE_MAX_DEPTH", "3")]).unwrap().wake_max_depth,
            3
        );
        let e = with(&[("AXL_WAKE_MAX_DEPTH", "0")]).unwrap_err();
        assert!(matches!(e, ConfigError::BadNumber("AXL_WAKE_MAX_DEPTH", _)));
    }

    #[test]
    fn cookie_secure_and_trusted_header() {
        let base = [
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };
        let c = with(&[
            ("AXL_COOKIE_SECURE", "TRUE"),
            ("AXL_TRUSTED_HEADER", " X-Forwarded-User "),
        ])
        .unwrap();
        assert!(c.cookie_secure);
        assert_eq!(c.ui_auth.trusted_header(), Some("X-Forwarded-User"));
        assert_eq!(c.ui_auth.secret(), Some("s3cret-s3cret-s3cret"));
        assert!(!with(&[("AXL_COOKIE_SECURE", "0")]).unwrap().cookie_secure);
        assert_eq!(
            with(&[("AXL_TRUSTED_HEADER", "  ")])
                .unwrap()
                .ui_auth
                .name(),
            "secret"
        );
        let e = with(&[("AXL_TRUSTED_HEADER", "x user")]).unwrap_err();
        assert!(
            matches!(e, ConfigError::BadHeader(ref h) if h == "x user"),
            "{e}"
        );
        let e = with(&[("AXL_COOKIE_SECURE", "yes")]).unwrap_err();
        assert!(
            matches!(e, ConfigError::BadBool("AXL_COOKIE_SECURE", _)),
            "{e}"
        );
        assert!(with(&[]).unwrap().ui_react, "the React UI is on by default");
        assert!(!with(&[("AXL_UI_REACT", "off")]).unwrap().ui_react);
        assert!(with(&[("AXL_UI_REACT", "on")]).unwrap().ui_react);
    }

    #[test]
    fn rate_limit_overrides_and_bad_values() {
        let base = [
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };
        let c = with(&[
            ("AXL_RATE_LIMIT_PER_SEC", "5"),
            ("AXL_RATE_LIMIT_BURST", "7"),
        ])
        .unwrap();
        assert_eq!((c.rate_limit_per_sec, c.rate_limit_burst), (5, 7));
        for (name, value) in [
            ("AXL_RATE_LIMIT_PER_SEC", "0"),
            ("AXL_RATE_LIMIT_PER_SEC", "fast"),
            ("AXL_RATE_LIMIT_BURST", "0"),
            ("AXL_RATE_LIMIT_BURST", "-1"),
        ] {
            let e = with(&[(name, value)]).unwrap_err();
            assert!(
                matches!(e, ConfigError::BadNumber(n, _) if n == name),
                "{e}"
            );
            assert!(e.to_string().contains(name), "{e}");
        }
    }
    #[test]
    fn missing_required_vars_error() {
        assert!(ServerConfig::from_lookup(|_| None).is_err());
    }

    fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            vars.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn secret_key_config() {
        let base = [("DATABASE_URL", "sqlite://./axl.db")];
        assert!(
            ServerConfig::from_lookup(lookup(&base))
                .unwrap()
                .secret_key
                .is_none()
        );
        // A blank value counts as unset.
        let blank = [base[0], ("AXL_SECRET_KEY", " ")];
        assert!(
            ServerConfig::from_lookup(lookup(&blank))
                .unwrap()
                .secret_key
                .is_none()
        );
        let good = [
            base[0],
            (
                "AXL_SECRET_KEY",
                "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",
            ),
        ];
        assert!(
            ServerConfig::from_lookup(lookup(&good))
                .unwrap()
                .secret_key
                .is_some()
        );
        for bad in [
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHg==",
            "not base64!",
        ] {
            let vars = [base[0], ("AXL_SECRET_KEY", bad)];
            let e = ServerConfig::from_lookup(lookup(&vars)).unwrap_err();
            assert!(e.to_string().contains("AXL_SECRET_KEY"), "{e}");
        }
    }

    #[test]
    fn empty_admin_secret_is_rejected() {
        let e = ServerConfig::from_lookup(lookup(&[
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "  "),
        ]))
        .unwrap_err();
        assert!(matches!(e, ConfigError::Empty("AXL_ADMIN_SECRET")), "{e}");
        assert!(e.to_string().contains("AXL_ADMIN_SECRET"));
    }

    #[test]
    fn empty_database_url_is_rejected() {
        let e = ServerConfig::from_lookup(lookup(&[
            ("DATABASE_URL", ""),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ]))
        .unwrap_err();
        assert!(matches!(e, ConfigError::Empty("DATABASE_URL")), "{e}");
        assert!(matches!(
            backend_from_lookup(lookup(&[("DATABASE_URL", "")])),
            Err(ConfigError::Empty("DATABASE_URL"))
        ));
        assert!(matches!(
            backend_from_lookup(lookup(&[])),
            Err(ConfigError::Missing("DATABASE_URL"))
        ));
    }

    #[test]
    fn bind_override_and_bad_bind() {
        let c = ServerConfig::from_lookup(lookup(&[
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
            ("AXL_BIND", "0.0.0.0:8080"),
        ]))
        .unwrap();
        assert_eq!(c.bind.to_string(), "0.0.0.0:8080");

        let e = ServerConfig::from_lookup(lookup(&[
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
            ("AXL_BIND", "localhost"),
        ]))
        .unwrap_err();
        assert!(
            matches!(e, ConfigError::BadBind(ref b) if b == "localhost"),
            "{e}"
        );
    }

    #[test]
    fn metrics_bind() {
        let with = |extra: &[(&'static str, &'static str)]| {
            let base = [
                ("DATABASE_URL", "sqlite://./axl.db"),
                ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
            ];
            let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
            ServerConfig::from_lookup(lookup(&vars))
        };
        // Off by default, and when blank.
        assert_eq!(with(&[]).unwrap().metrics_bind, None);
        assert_eq!(
            with(&[("AXL_METRICS_BIND", "  ")]).unwrap().metrics_bind,
            None
        );
        assert_eq!(
            with(&[("AXL_METRICS_BIND", "0.0.0.0:9420")])
                .unwrap()
                .metrics_bind
                .map(|a| a.to_string()),
            Some("0.0.0.0:9420".into())
        );
        assert_eq!(
            with(&[("AXL_METRICS_BIND", "localhost:9420")])
                .unwrap()
                .metrics_bind
                .map(|a| a.to_string()),
            Some("127.0.0.1:9420".into())
        );
        assert_eq!(
            with(&[("AXL_METRICS_BIND", "[::1]:9420")])
                .unwrap()
                .metrics_bind
                .map(|a| a.to_string()),
            Some("[::1]:9420".into())
        );
        let e = with(&[("AXL_METRICS_BIND", "9420")]).unwrap_err();
        assert!(
            matches!(e, ConfigError::BadMetricsBind(ref b) if b == "9420"),
            "{e}"
        );
        // The server's own address, directly or through a wildcard, is refused.
        for clash in ["127.0.0.1:7420", "0.0.0.0:7420", "localhost:7420"] {
            let e = with(&[("AXL_METRICS_BIND", clash)]).unwrap_err();
            assert!(
                matches!(e, ConfigError::MetricsBindClash(_)),
                "{clash}: {e}"
            );
        }
        // Port 0 picks a free port, so it never clashes.
        assert!(
            with(&[
                ("AXL_BIND", "127.0.0.1:0"),
                ("AXL_METRICS_BIND", "127.0.0.1:0")
            ])
            .unwrap()
            .metrics_bind
            .is_some()
        );
    }

    #[test]
    fn short_admin_secret_is_rejected() {
        let with = |secret: &'static str| {
            ServerConfig::from_lookup(lookup(&[
                ("DATABASE_URL", "sqlite://./axl.db"),
                ("AXL_ADMIN_SECRET", secret),
            ]))
        };
        let e = with("fifteen-chars-x").unwrap_err();
        assert!(matches!(e, ConfigError::ShortSecret(16)), "{e}");
        assert!(e.to_string().contains("AXL_ADMIN_SECRET"), "{e}");
        assert!(e.to_string().contains("16"), "{e}");
        // Surrounding whitespace does not count.
        assert!(matches!(
            with("   fifteen-chars-x   "),
            Err(ConfigError::ShortSecret(16))
        ));
        assert_eq!(
            with("sixteen-chars-xx").unwrap().ui_auth.secret(),
            Some("sixteen-chars-xx")
        );
    }

    const SECRET: &str = "s3cret-s3cret-s3cret";

    /// The resolved UI sign-in mode name (or the error) for these variables plus a DB URL.
    fn ui_auth(vars: &[(&str, &str)]) -> Result<&'static str, ConfigError> {
        let all: Vec<(&str, &str)> = [("DATABASE_URL", "sqlite://./axl.db")]
            .iter()
            .chain(vars)
            .copied()
            .collect();
        ServerConfig::from_lookup(lookup(&all)).map(|c| c.ui_auth.name())
    }

    #[test]
    fn ui_auth_resolution_table() {
        let lo = ("AXL_BIND", "127.0.0.1:7420");
        let lo6 = ("AXL_BIND", "[::1]:7420");
        let lo_name = ("AXL_BIND", "localhost:7420");
        let lo_other = ("AXL_BIND", "127.0.0.2:7420");
        let any = ("AXL_BIND", "0.0.0.0:7420");
        let lan = ("AXL_BIND", "192.168.1.5:7420");
        let secret = ("AXL_ADMIN_SECRET", SECRET);
        let header = ("AXL_TRUSTED_HEADER", "X-Forwarded-User");
        let mode = |m| ("AXL_UI_AUTH", m);
        let ok: &[(&[(&str, &str)], &str)] = &[
            // auto: nothing set, loopback (and the default bind) -> none
            (&[], "none"),
            (&[lo], "none"),
            (&[lo6], "none"),
            (&[lo_name], "none"),
            (&[lo_other], "none"),
            (&[mode("AUTO"), lo], "none"),
            (&[mode(""), lo], "none"),
            // auto: secret, then trusted header wins
            (&[secret, lo], "secret"),
            (&[secret, any], "secret"),
            (&[header, any], "trusted-header"),
            (&[header, secret, lan], "trusted-header"),
            // explicit none anywhere, even with a secret set (even a short one)
            (&[mode("none"), any], "none"),
            (&[mode("none"), lan, secret], "none"),
            (&[mode("none"), ("AXL_ADMIN_SECRET", "short")], "none"),
            (&[mode("none"), header, any], "none"),
            // explicit secret / trusted-header
            (&[mode("secret"), secret, any], "secret"),
            (&[mode("secret"), secret, header, any], "secret"),
            (&[mode("trusted-header"), header, any], "trusted-header"),
        ];
        for (vars, want) in ok {
            assert_eq!(ui_auth(vars).unwrap(), *want, "{vars:?}");
        }

        // auto with nothing configured off loopback refuses, naming the three ways out.
        for bind in [any, lan, ("AXL_BIND", "[::]:7420")] {
            let e = ui_auth(&[bind]).unwrap_err();
            assert!(matches!(e, ConfigError::NoUiAuth(_)), "{e}");
            let msg = e.to_string();
            for way in ["AXL_ADMIN_SECRET", "AXL_TRUSTED_HEADER", "AXL_UI_AUTH=none"] {
                assert!(msg.contains(way), "{msg}");
            }
        }
        // explicit modes need their setting, even on loopback
        let e = ui_auth(&[mode("secret"), lo]).unwrap_err();
        assert!(
            matches!(e, ConfigError::ModeNeeds("secret", "AXL_ADMIN_SECRET")),
            "{e}"
        );
        let e = ui_auth(&[mode("trusted-header"), secret]).unwrap_err();
        assert!(
            matches!(e, ConfigError::ModeNeeds(_, "AXL_TRUSTED_HEADER")),
            "{e}"
        );
        // a bad mode, and a short secret still rejected outside none mode
        let e = ui_auth(&[mode("open")]).unwrap_err();
        assert!(
            matches!(e, ConfigError::BadUiAuth(ref m) if m == "open"),
            "{e}"
        );
        assert!(matches!(
            ui_auth(&[mode("secret"), ("AXL_ADMIN_SECRET", "short")]),
            Err(ConfigError::ShortSecret(16))
        ));
        assert!(matches!(
            ui_auth(&[("AXL_ADMIN_SECRET", "short"), lo]),
            Err(ConfigError::ShortSecret(16))
        ));
    }

    #[test]
    fn cli_overrides_feed_ui_auth_resolution() {
        let vars = [("DATABASE_URL", "sqlite://./axl.db")];
        // --bind off loopback with nothing configured refuses ...
        let e = ServerConfig::from_lookup_with(
            lookup(&vars),
            Overrides {
                bind: Some("0.0.0.0:7420".parse().unwrap()),
                trusted_header: None,
                role: None,
            },
        )
        .unwrap_err();
        assert!(matches!(e, ConfigError::NoUiAuth(_)), "{e}");
        // ... and --trusted-header is a way out.
        let c = ServerConfig::from_lookup_with(
            lookup(&vars),
            Overrides {
                bind: Some("0.0.0.0:7420".parse().unwrap()),
                trusted_header: Some("X-User".into()),
                role: None,
            },
        )
        .unwrap();
        assert_eq!(c.ui_auth.trusted_header(), Some("X-User"));
        assert_eq!(c.bind.to_string(), "0.0.0.0:7420");
    }

    #[test]
    fn role_flag_wins_over_env_and_api_is_an_alias_of_web() {
        let role = |env: Option<&str>, flag: Option<&str>| {
            let mut vars = vec![("DATABASE_URL", "sqlite://./axl.db")];
            if let Some(env) = env {
                vars.push(("AXL_ROLE", env));
            }
            ServerConfig::from_lookup_with(
                lookup(&vars),
                Overrides {
                    role: flag.map(String::from),
                    ..Overrides::default()
                },
            )
            .map(|c| c.role)
        };
        assert_eq!(role(None, None).unwrap(), ServerRole::All);
        assert_eq!(role(Some("api"), None).unwrap(), ServerRole::Web);
        assert_eq!(role(Some(" web "), None).unwrap(), ServerRole::Web);
        assert_eq!(role(Some("worker"), None).unwrap(), ServerRole::Worker);
        assert_eq!(role(Some("worker"), Some("web")).unwrap(), ServerRole::Web);
        assert_eq!(role(Some("web"), Some("all")).unwrap(), ServerRole::All);
        assert_eq!(role(None, Some("api")).unwrap(), ServerRole::Web);
        // A bad flag is refused even when the variable is fine, and the error names both.
        let e = role(Some("web"), Some("api-only")).unwrap_err();
        assert!(matches!(e, ConfigError::BadRole(_)), "{e}");
        let text = e.to_string();
        for word in ["--role", "AXL_ROLE", "web", "worker", "all", "api"] {
            assert!(text.contains(word), "{text}");
        }
        assert_eq!(ServerRole::Web.to_string(), "web");
        assert!(ServerRole::All.serves_web() && ServerRole::All.runs_background());
        assert!(!ServerRole::Web.runs_background() && !ServerRole::Worker.serves_web());
    }

    #[test]
    fn exposed_without_auth() {
        let c = |vars: &[(&str, &str)]| {
            let all: Vec<(&str, &str)> = [("DATABASE_URL", "sqlite://./axl.db")]
                .iter()
                .chain(vars)
                .copied()
                .collect();
            ServerConfig::from_lookup(lookup(&all)).unwrap()
        };
        assert!(!c(&[]).ui_exposed_without_auth());
        assert!(
            c(&[("AXL_UI_AUTH", "none"), ("AXL_BIND", "0.0.0.0:7420")]).ui_exposed_without_auth()
        );
        assert!(
            !c(&[("AXL_ADMIN_SECRET", SECRET), ("AXL_BIND", "0.0.0.0:7420")])
                .ui_exposed_without_auth()
        );
    }

    #[test]
    fn host_allowlist() {
        let c = ServerConfig::from_lookup(lookup(&[
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_UI_AUTH", "none"),
            ("AXL_BIND", "10.0.0.7:7420"),
            ("AXL_ALLOWED_HOSTS", " Axle.Internal , axle.lan:8443,, "),
        ]))
        .unwrap();
        for host in [
            "localhost",
            "localhost:7420",
            "127.0.0.1:9",
            "[::1]",
            "[::1]:7420",
            "10.0.0.7:7420",
            "axle.internal",
            "AXLE.INTERNAL:443",
            "axle.lan",
        ] {
            assert!(c.host_allowed(host), "{host}");
        }
        for host in [
            "",
            "evil.example",
            "localhost.evil.example",
            "127.0.0.2",
            "10.0.0.8:7420",
            "axle.internal.evil",
        ] {
            assert!(!c.host_allowed(host), "{host}");
        }
        // A wildcard bind adds no host of its own.
        let c = ServerConfig::from_lookup(lookup(&[
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_UI_AUTH", "none"),
            ("AXL_BIND", "0.0.0.0:7420"),
        ]))
        .unwrap();
        assert!(!c.host_allowed("0.0.0.0:7420"));
        assert_eq!(c.allowed_hosts, ["127.0.0.1", "[::1]", "localhost"]);
    }

    fn cfg(extra: &[(&'static str, &'static str)]) -> Result<ServerConfig, ConfigError> {
        let base = [
            ("DATABASE_URL", "sqlite://./axl.db"),
            ("AXL_ADMIN_SECRET", "s3cret-s3cret-s3cret"),
        ];
        let vars: Vec<(&str, &str)> = base.iter().chain(extra).copied().collect();
        ServerConfig::from_lookup(lookup(&vars))
    }

    #[test]
    fn public_url_parsed_and_trimmed() {
        let c = cfg(&[("AXL_PUBLIC_URL", " https://axle.example.com/ ")]).unwrap();
        assert_eq!(c.public_url.as_deref(), Some("https://axle.example.com"));
        let c = cfg(&[("AXL_PUBLIC_URL", "http://10.0.0.7:7420")]).unwrap();
        assert_eq!(c.public_url.as_deref(), Some("http://10.0.0.7:7420"));
        assert_eq!(cfg(&[]).unwrap().public_url, None);
        assert_eq!(cfg(&[("AXL_PUBLIC_URL", "  ")]).unwrap().public_url, None);
    }

    #[test]
    fn public_url_rejects_unsafe_values() {
        for bad in [
            "https://a.example/'x",
            "https://a b",
            "ftp://a",
            "https://a.example/sub",
            "https://$(id)",
            "https://",
            "axle.example.com",
        ] {
            let e = cfg(&[("AXL_PUBLIC_URL", bad)]).unwrap_err();
            assert!(matches!(e, ConfigError::BadPublicUrl(_)), "{bad}: {e}");
            assert!(e.to_string().contains("AXL_PUBLIC_URL"), "{e}");
        }
    }

    #[test]
    fn github_webhook_url_parsed() {
        let c = cfg(&[(
            "AXL_GITHUB_WEBHOOK_URL",
            " https://hooks.example.com/v1/forge/github/webhook ",
        )])
        .unwrap();
        assert_eq!(
            c.github_webhook_url.as_deref(),
            Some("https://hooks.example.com/v1/forge/github/webhook")
        );
        assert_eq!(cfg(&[]).unwrap().github_webhook_url, None);
        let c = cfg(&[("AXL_GITHUB_WEBHOOK_URL", "  ")]).unwrap();
        assert_eq!(c.github_webhook_url, None);
        for bad in [
            "hooks.example.com/x",
            "ftp://hooks.example.com",
            "https://",
            "/v1/x",
        ] {
            let e = cfg(&[("AXL_GITHUB_WEBHOOK_URL", bad)]).unwrap_err();
            assert!(
                matches!(e, ConfigError::BadGithubWebhookUrl(_)),
                "{bad}: {e}"
            );
        }
    }

    #[test]
    fn trusted_proxy_header_parsed() {
        let c = cfg(&[("AXL_TRUSTED_PROXY_HEADER", " X-Forwarded-For ")]).unwrap();
        assert_eq!(c.trusted_proxy_header.as_deref(), Some("X-Forwarded-For"));
        assert_eq!(cfg(&[]).unwrap().trusted_proxy_header, None);
        assert!(cfg(&[("AXL_TRUSTED_PROXY_HEADER", "x y")]).is_err());
    }

    #[test]
    fn advertised_url_rules() {
        let c = cfg(&[]).unwrap();
        assert_eq!(
            c.advertised_url(Some("localhost:7420")).unwrap(),
            "http://localhost:7420"
        );
        assert_eq!(
            c.advertised_url(Some("evil.example")).unwrap(),
            "http://127.0.0.1:7420"
        );
        assert_eq!(c.advertised_url(None).unwrap(), "http://127.0.0.1:7420");
        let lan = cfg(&[("AXL_BIND", "0.0.0.0:7420")]).unwrap();
        let e = lan.advertised_url(Some("localhost")).unwrap_err();
        assert!(e.to_string().contains("AXL_PUBLIC_URL"));
        let public = cfg(&[
            ("AXL_BIND", "0.0.0.0:7420"),
            ("AXL_PUBLIC_URL", "https://axle.example.com"),
        ])
        .unwrap();
        assert_eq!(
            public.advertised_url(Some("evil.example")).unwrap(),
            "https://axle.example.com"
        );
    }
}
