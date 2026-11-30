//! `~/.axl/config.toml` and `~/.axl/token`: paths, private modes, and precedence.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::domain::Billing;

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:7420";

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("toml: {0}")]
    Toml(String),
    #[error("http: {0}")]
    Http(String),
    #[error("server: {0}")]
    Server(String),
    /// A problem on this machine or with what the user asked for, not the server's doing.
    #[error("{0}")]
    Usage(String),
    /// The server refused the machine name: another machine already uses it.
    #[error("{0}")]
    HostTaken(String),
    /// This axl is below the server's `min_client` (HTTP 426); the text names `axl upgrade`.
    #[error("{0}")]
    TooOld(String),
}

/// The `~/.axl` directory and the files in it.
#[derive(Debug, Clone)]
pub struct AxlDir {
    pub root: PathBuf,
}

impl AxlDir {
    pub fn new(home: &Path) -> Self {
        Self {
            root: home.join(".axl"),
        }
    }

    pub fn token_path(&self) -> PathBuf {
        self.root.join("token")
    }

    /// The token of server `name`: `~/.axl/token` for `default`, else `~/.axl/tokens/<name>`.
    pub fn token_path_for(&self, name: &str) -> PathBuf {
        if name == DEFAULT_SERVER {
            self.token_path()
        } else {
            self.root.join("tokens").join(name)
        }
    }

    /// `~/.axl/projects.toml`: repository bindings (`axl scope bind`).
    pub fn local_projects_path(&self) -> PathBuf {
        self.root.join("projects.toml")
    }

    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.root.join("install-manifest.json")
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("axl.db")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn integrations_dir(&self) -> PathBuf {
        self.root.join("integrations")
    }

    /// Creates the directory with mode 0700, and tightens an existing looser one.
    pub fn ensure(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&self.root)?.permissions().mode() & 0o777;
            if mode != 0o700 {
                std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Clone)]
pub struct UsageConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Harness name -> billing kind as written; a known kind always wins over detection. Kept
    /// as text and parsed per entry ([`UsageConfig::billing_for`]) so a typo here is ignored
    /// rather than failing the whole of config.toml (which would also lose `enabled = false`).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub billing: std::collections::BTreeMap<String, String>,
}

impl UsageConfig {
    /// The configured billing kind for `harness`, or None when unset or not a billing kind.
    pub fn billing_for(&self, harness: &str) -> Option<Billing> {
        self.billing
            .get(harness)
            .and_then(|v| v.trim().parse().ok())
    }
}

/// The name of the unnamed server: the top-level `server_url` with `~/.axl/token`, as every
/// config before named servers has it.
pub const DEFAULT_SERVER: &str = "default";

/// One named server (`[servers.<name>]`). Its token is `~/.axl/tokens/<name>`.
#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Clone)]
pub struct ServerEntry {
    pub url: String,
    /// The scope this server's requests name (`axl scope use`); `None` sends no scope, which
    /// a credential with a single grant accepts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Clone)]
pub struct ClientConfig {
    /// The unnamed `default` server's URL (see [`DEFAULT_SERVER`]).
    pub server_url: Option<String>,
    pub port: Option<u16>,
    /// This machine's name, the host part of every agent label. Written by `axl install`,
    /// `axl login` and `axl host rename`; absent on installs from before machine names,
    /// which keep the system host name (see [`resolve_host`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The `default` server's scope (`axl scope use` while it is current).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// The server commands, the bridge and the hooks use (`axl server use`); `None` is
    /// `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<UsageConfig>,
    /// Named servers (`axl server add`), by name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub servers: BTreeMap<String, ServerEntry>,
}

impl ClientConfig {
    /// Every server name this config knows: `default` first, then the named ones.
    pub fn server_names(&self) -> Vec<String> {
        std::iter::once(DEFAULT_SERVER.to_string())
            .chain(self.servers.keys().cloned())
            .collect()
    }

    /// The name of the current server (`current`, else `default`).
    pub fn current_name(&self) -> &str {
        self.current.as_deref().unwrap_or(DEFAULT_SERVER)
    }

    /// The URL of server `name`: for `default`, `server_url` or the localhost default.
    /// An unknown name is an error that lists the configured ones.
    pub fn url_of(&self, name: &str) -> Result<String, ClientError> {
        if name == DEFAULT_SERVER {
            return Ok(self
                .server_url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .unwrap_or(DEFAULT_SERVER_URL)
                .trim_end_matches('/')
                .to_string());
        }
        self.servers
            .get(name)
            .map(|s| s.url.trim().trim_end_matches('/').to_string())
            .ok_or_else(|| unknown_server(self, name))
    }

    /// Points server `name` at `url` (for `default`, `server_url`). `name` must exist.
    pub fn set_url(&mut self, name: &str, url: &str) -> Result<(), ClientError> {
        if name == DEFAULT_SERVER {
            self.server_url = Some(url.to_string());
            return Ok(());
        }
        if !self.servers.contains_key(name) {
            return Err(unknown_server(self, name));
        }
        if let Some(s) = self.servers.get_mut(name) {
            s.url = url.to_string();
        }
        Ok(())
    }

    /// The scope stored for server `name` (`axl scope use`).
    pub fn scope_of(&self, name: &str) -> Option<&str> {
        if name == DEFAULT_SERVER {
            self.scope.as_deref()
        } else {
            self.servers.get(name).and_then(|s| s.scope.as_deref())
        }
    }

    /// Stores `scope` as server `name`'s scope. `name` must exist.
    pub fn set_scope(&mut self, name: &str, scope: Option<String>) -> Result<(), ClientError> {
        if name == DEFAULT_SERVER {
            self.scope = scope;
            return Ok(());
        }
        if !self.servers.contains_key(name) {
            return Err(unknown_server(self, name));
        }
        if let Some(s) = self.servers.get_mut(name) {
            s.scope = scope;
        }
        Ok(())
    }
}

/// `unknown server "x"; configured: default, home, work`.
pub fn unknown_server(cfg: &ClientConfig, name: &str) -> ClientError {
    ClientError::Usage(format!(
        "unknown server {name:?}; configured: {} (add one with `axl server add <name> <url>`)",
        cfg.server_names().join(", ")
    ))
}

/// What one command was asked to use instead of the configured choice: the global
/// `--server` and `--scope` flags. Never written to the config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    pub server: Option<String>,
    pub scope: Option<String>,
}

static PROCESS_SELECTION: std::sync::OnceLock<Selection> = std::sync::OnceLock::new();

/// Records this process's `--server` / `--scope` (once, at startup) for every resolver
/// below that reads the configured server.
pub fn select_for_process(selection: Selection) {
    let _ = PROCESS_SELECTION.set(selection);
}

/// This process's `--server` / `--scope`, or none.
pub fn process_selection() -> Selection {
    PROCESS_SELECTION.get().cloned().unwrap_or_default()
}

/// `~/.axl/projects.toml`: repositories on this machine bound to a server and scope
/// (`axl scope bind`). Machine-local, unlike a repository's `.axl` pin.
#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Clone)]
pub struct LocalProjects {
    /// Absolute repository root -> its binding.
    #[serde(default)]
    pub repos: BTreeMap<String, RepoBinding>,
}

/// A repository's server and scope.
#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Eq, Clone)]
pub struct RepoBinding {
    pub server: String,
    pub scope: String,
}

/// A missing file is no bindings; a malformed one is an error.
pub fn load_local_projects(dir: &AxlDir) -> Result<LocalProjects, ClientError> {
    match std::fs::read_to_string(dir.local_projects_path()) {
        Ok(text) => toml::from_str(&text).map_err(|e| ClientError::Toml(e.to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(LocalProjects::default()),
        Err(e) => Err(e.into()),
    }
}

pub fn save_local_projects(dir: &AxlDir, projects: &LocalProjects) -> Result<(), ClientError> {
    let text = toml::to_string(projects).map_err(|e| ClientError::Toml(e.to_string()))?;
    dir.ensure()?;
    write_private(&dir.local_projects_path(), text.as_bytes())?;
    Ok(())
}

/// The binding of the repository that holds `cwd`: the bound root `cwd` is in, the deepest
/// one when several are. Roots are stored canonical, so `cwd` is compared as given and
/// canonicalized. An unreadable file is no binding.
pub fn binding_for(dir: &AxlDir, cwd: &Path) -> Option<RepoBinding> {
    let projects = load_local_projects(dir).ok()?;
    let real = cwd.canonicalize().ok();
    let inside = |root: &str| {
        let root = Path::new(root);
        cwd.starts_with(root) || real.as_deref().is_some_and(|r| r.starts_with(root))
    };
    projects
        .repos
        .iter()
        .filter(|(root, _)| inside(root))
        .max_by_key(|(root, _)| Path::new(root.as_str()).components().count())
        .map(|(_, b)| b.clone())
}

/// The server and scope one command, bridge or hook talks to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The server's name (`default` for the top-level `server_url`).
    pub server: String,
    /// Without a trailing `/`.
    pub url: String,
    /// Where this server's token lives.
    pub token_path: PathBuf,
    /// The scope to send in `X-Axl-Scope`; `None` sends none.
    pub scope: Option<String>,
}

/// Picks the server and scope. Server: `--server`, then the repository binding, then
/// `current`, then `default`. Scope: `--scope`, then the repository binding (when it is
/// for the chosen server), then the scope stored for the chosen server.
pub fn resolve_target(
    cfg: &ClientConfig,
    dir: &AxlDir,
    selection: &Selection,
    binding: Option<&RepoBinding>,
) -> Result<Target, ClientError> {
    let server = selection
        .server
        .clone()
        .or_else(|| binding.map(|b| b.server.clone()))
        .unwrap_or_else(|| cfg.current_name().to_string());
    let url = cfg.url_of(&server)?;
    let scope = selection
        .scope
        .clone()
        .or_else(|| {
            binding
                .filter(|b| b.server == server)
                .map(|b| b.scope.clone())
        })
        .or_else(|| cfg.scope_of(&server).map(str::to_string));
    Ok(Target {
        token_path: dir.token_path_for(&server),
        server,
        url,
        scope,
    })
}

/// [`resolve_target`] for this process: its `--server` / `--scope`, and the binding of the
/// repository `cwd` is in (`None`: the process's working directory).
pub fn target_for(dir: &AxlDir, cwd: Option<&Path>) -> Result<Target, ClientError> {
    let cfg = load_config(dir)?;
    let here = match cwd {
        Some(c) => Some(c.to_path_buf()),
        None => std::env::current_dir().ok(),
    };
    let binding = here.as_deref().and_then(|c| binding_for(dir, c));
    resolve_target(&cfg, dir, &process_selection(), binding.as_ref())
}

/// [`target_for`], failing open: a broken config or an unknown server name gives the
/// `default` server (as `server_url` worked before named servers), with a warning.
pub fn target_or_default(dir: &AxlDir, cwd: Option<&Path>) -> (Target, Option<String>) {
    match target_for(dir, cwd) {
        Ok(t) => (t, None),
        Err(e) => {
            let warning = match &e {
                ClientError::Toml(_) | ClientError::Io(_) => {
                    format!("axl: ignoring ~/.axl/config.toml: {e}")
                }
                _ => format!("axl: {e}; using the default server"),
            };
            let url = load_config(dir)
                .ok()
                .and_then(|c| c.url_of(DEFAULT_SERVER).ok())
                .unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
            (
                Target {
                    server: DEFAULT_SERVER.to_string(),
                    url,
                    token_path: dir.token_path(),
                    scope: process_selection().scope,
                },
                Some(warning),
            )
        }
    }
}

/// Why usage collection is off: `Some("AXL_USAGE=off")`, `Some("[usage] enabled = false")`,
/// or None (on). `AXL_USAGE` is off for "off", "0", "false", "no" (ASCII case-insensitive).
pub fn usage_off(axl_usage: Option<&str>, cfg: &ClientConfig) -> Option<&'static str> {
    if let Some(v) = axl_usage {
        let v = v.trim();
        if ["off", "0", "false", "no"]
            .iter()
            .any(|o| v.eq_ignore_ascii_case(o))
        {
            return Some("AXL_USAGE=off");
        }
    }
    match cfg.usage.as_ref().and_then(|u| u.enabled) {
        Some(false) => Some("[usage] enabled = false"),
        _ => None,
    }
}

/// A missing file is the default config; a malformed one is an error.
pub fn load_config(dir: &AxlDir) -> Result<ClientConfig, ClientError> {
    match std::fs::read_to_string(dir.config_path()) {
        Ok(text) => toml::from_str(&text).map_err(|e| ClientError::Toml(e.to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(ClientConfig::default()),
        Err(e) => Err(e.into()),
    }
}

pub fn save_config(dir: &AxlDir, cfg: &ClientConfig) -> Result<(), ClientError> {
    let text = toml::to_string(cfg).map_err(|e| ClientError::Toml(e.to_string()))?;
    dir.ensure()?;
    write_private(&dir.config_path(), text.as_bytes())?;
    Ok(())
}

/// `AXL_SERVER_URL` (when not blank), then the selected server's URL ([`target_for`]:
/// `--server`, the repository binding, `current`, else `config.toml`'s `server_url`), then
/// the default. Never ends in `/`. An unreadable or malformed config fails open to the
/// default, with a one-line warning on stderr (stdout is the bridge's MCP channel).
pub fn resolve_server_url(env_url: Option<&str>, dir: &AxlDir) -> String {
    let (url, warning) = resolve_server_url_with_warning(env_url, dir);
    if let Some(w) = warning {
        eprintln!("{w}");
    }
    url
}

/// As `resolve_server_url`, but returns the warning instead of printing it. The config is
/// only read (and so only warned about) when the environment does not decide the URL.
pub fn resolve_server_url_with_warning(
    env_url: Option<&str>,
    dir: &AxlDir,
) -> (String, Option<String>) {
    let non_blank = |s: &str| {
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_string())
    };
    if let Some(url) = env_url.and_then(non_blank) {
        return (url.trim_end_matches('/').to_string(), None);
    }
    let (target, warning) = target_or_default(dir, None);
    (target.url, warning)
}

/// Where this machine's name came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSource {
    /// `AXL_HOST`.
    Env,
    /// `host` in `~/.axl/config.toml`.
    Config,
    /// Neither: the system host name up to the first `.` (what every install used before
    /// machine names, so an upgrade never changes an agent's identity on its own).
    System,
}

impl HostSource {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Env => "AXL_HOST",
            Self::Config => "~/.axl/config.toml",
            Self::System => "system host name",
        }
    }
}

/// This machine's name, sanitized to the identity charset: `AXL_HOST` (when not blank),
/// then `config.toml`'s `host`, then the system host name up to the first `.`. The bridge,
/// the hook and every CLI command use this one resolver. An unreadable config falls through
/// to the system name (the bridge must start regardless).
pub fn resolve_host(env_host: Option<&str>, dir: Option<&AxlDir>) -> (String, HostSource) {
    let non_blank = |s: &str| {
        let s = s.trim();
        (!s.is_empty()).then(|| s.to_string())
    };
    if let Some(h) = env_host.and_then(non_blank) {
        return (crate::bridge::sanitize_label(&h), HostSource::Env);
    }
    if let Some(h) = dir
        .and_then(|d| load_config(d).ok())
        .and_then(|c| c.host)
        .as_deref()
        .and_then(non_blank)
    {
        return (crate::bridge::sanitize_label(&h), HostSource::Config);
    }
    (
        crate::bridge::sanitize_label(&crate::bridge::short_hostname()),
        HostSource::System,
    )
}

/// [`resolve_host`] for this process: `AXL_HOST` and `$HOME/.axl`. Without `HOME`, only
/// `AXL_HOST` and the system name.
pub fn host_from_process() -> String {
    let env_host = std::env::var("AXL_HOST").ok();
    let dir = std::env::var_os("HOME").map(|h| AxlDir::new(Path::new(&h)));
    resolve_host(env_host.as_deref(), dir.as_ref()).0
}

/// The selected server's name ([`target_or_default`]), for the token functions below.
fn selected_server(dir: &AxlDir) -> String {
    target_or_default(dir, None).0.server
}

/// `AXL_TOKEN` (when not blank), then the selected server's token file (`~/.axl/token` for
/// `default`, `~/.axl/tokens/<name>` for a named server).
pub fn read_token(env_token: Option<&str>, dir: &AxlDir) -> Result<String, String> {
    if let Some(t) = env_token.map(str::trim).filter(|t| !t.is_empty()) {
        return Ok(t.to_string());
    }
    read_token_for(None, dir, &selected_server(dir))
}

/// `AXL_TOKEN` (when not blank), then server `server`'s token file.
pub fn read_token_for(
    env_token: Option<&str>,
    dir: &AxlDir,
    server: &str,
) -> Result<String, String> {
    if let Some(t) = env_token.map(str::trim).filter(|t| !t.is_empty()) {
        return Ok(t.to_string());
    }
    let shown = if server == DEFAULT_SERVER {
        "~/.axl/token".to_string()
    } else {
        format!("~/.axl/tokens/{server}")
    };
    let missing = format!("no token (set AXL_TOKEN or write {shown})");
    match std::fs::read_to_string(dir.token_path_for(server)) {
        Ok(t) if !t.trim().is_empty() => Ok(t.trim().to_string()),
        Ok(_) => Err(missing),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(missing),
        Err(e) => Err(format!("cannot read {shown}: {e}")),
    }
}

/// Writes the selected server's token file.
pub fn write_token(dir: &AxlDir, token: &str) -> Result<(), ClientError> {
    write_token_for(dir, &selected_server(dir), token)
}

/// Writes server `server`'s token file (mode 0600, its directory 0700).
pub fn write_token_for(dir: &AxlDir, server: &str, token: &str) -> Result<(), ClientError> {
    dir.ensure()?;
    let path = dir.token_path_for(server);
    if let Some(parent) = path.parent()
        && parent != dir.root
    {
        AxlDir {
            root: parent.to_path_buf(),
        }
        .ensure()?;
    }
    write_private(&path, token.as_bytes())?;
    Ok(())
}

/// Whether the selected server's token file existed.
pub fn remove_token(dir: &AxlDir) -> Result<bool, ClientError> {
    match std::fs::remove_file(dir.token_path_for(&selected_server(dir))) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Writes `<path>.tmp` with mode 0600, then renames it over `path`.
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // A name of its own per write (process id and a per-process counter), so concurrent hooks
    // writing the same status.json or cursor never share, delete or rename each other's file.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let result = (|| {
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::write_private;

    /// Concurrent hooks write the same status.json or cursor: every write lands whole and none
    /// fails, because each one writes its own temporary file before the rename.
    #[test]
    fn concurrent_private_writes_do_not_race() {
        let dir = std::env::temp_dir().join(format!("axl-wp-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("status.json");
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let body = format!("writer{i} ").repeat(4096);
                    for _ in 0..25 {
                        write_private(&path, body.as_bytes()).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("a write failed");
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let first = text.split(' ').next().unwrap().to_string();
        assert_eq!(text, format!("{first} ").repeat(4096), "a torn write");
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            1,
            "temporary files left behind"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
