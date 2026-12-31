//! Several subscription accounts per harness on one machine (`axl account`, `--account`).
//!
//! A named account is a harness config dir of its own, `~/.axl/accounts/<harness>/<name>/`
//! (0700), handed to the harness as `CLAUDE_CONFIG_DIR` or `CODEX_HOME`. It links the
//! shared, non-credential config of the harness's normal dir (`~/.claude`, `~/.codex`), so
//! what `axl install` wrote there (MCP server, hooks, statusline) reaches every account. Both
//! harnesses write through those links rather than replacing them (spike, 2026-12-29:
//! Claude Code 2.1 `plugin marketplace add`/`install` into `settings.json` and `plugins/`,
//! Codex 0.180 `mcp add` into `config.toml`). Credentials, sessions and history stay in each
//! account dir, written by the harness's own login; Axle never reads them.
//!
//! `default` is the harness's normal dir, never a dir under `~/.axl/accounts`.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The account a launcher started the harness on, for the hooks, statusline and bridge it
/// runs. Unset (or `default`) means the harness's normal dir.
pub const ACCOUNT_ENV: &str = "AXL_ACCOUNT";

/// The name of the harness's normal dir.
pub const DEFAULT: &str = "default";

/// Credentials in the environment would win over the account dir's own login.
const CLAUDE_TOKEN_ENV: [&str; 3] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    Claude,
    Codex,
}

impl Harness {
    pub const ALL: [Harness; 2] = [Harness::Claude, Harness::Codex];

    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim() {
            "claude" | "claude-code" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            other => Err(format!("accounts work for claude and codex, not `{other}`")),
        }
    }

    /// The name in paths, `accounts.toml` and the CLI.
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    /// The variable that points the harness at its config dir.
    pub fn dir_env(self) -> &'static str {
        match self {
            Self::Claude => "CLAUDE_CONFIG_DIR",
            Self::Codex => "CODEX_HOME",
        }
    }

    /// The harness's normal config dir, whose config every account links.
    pub fn default_dir(self, home: &Path) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude"),
            Self::Codex => home.join(".codex"),
        }
    }

    /// The entries of the normal dir an account dir links: config only, no credentials,
    /// sessions or history.
    pub fn shared(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &[
                "settings.json",
                "CLAUDE.md",
                "skills",
                "commands",
                "agents",
                "plugins",
            ],
            Self::Codex => &["config.toml", "AGENTS.md", "prompts", "skills"],
        }
    }

    /// The harness's own sign-in, run with the account dir as its config dir.
    pub fn login_args(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["auth", "login", "--claudeai"],
            Self::Codex => &["login"],
        }
    }

    pub fn logout_args(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["auth", "logout"],
            Self::Codex => &["logout"],
        }
    }

    /// Whether the account dir holds a login, from file metadata and account details only,
    /// never a token: Codex's `auth.json` exists, or Claude's `.claude.json` names an
    /// `oauthAccount` (its tokens are in the keychain or `.credentials.json`).
    pub fn signed_in(self, dir: &Path) -> bool {
        match self {
            Self::Codex => dir.join("auth.json").symlink_metadata().is_ok(),
            Self::Claude => std::fs::read(dir.join(".claude.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .is_some_and(|v| v.get("oauthAccount").is_some_and(|a| a.is_object())),
        }
    }
}

/// Environment for a login into a unique staging directory. Explicitly clear credentials
/// that could cause the CLI to skip OAuth or select an unrelated credential source.
pub fn isolated_login_env(h: Harness, stage: &Path) -> Vec<(String, Option<OsString>)> {
    let mut env = vec![(h.dir_env().to_string(), Some(stage.as_os_str().to_owned()))];
    env.push(("AXL_ACCOUNT".into(), None));
    match h {
        Harness::Claude => env.extend(CLAUDE_TOKEN_ENV.iter().map(|k| (k.to_string(), None))),
        Harness::Codex => env.extend(
            ["OPENAI_API_KEY", "CODEX_ACCESS_TOKEN"]
                .into_iter()
                .map(|k| (k.into(), None)),
        ),
    }
    env
}

/// Re-authentication holds a per-account lock while an isolated login is promoted.
pub async fn reauth<F, Fut>(home: &Path, h: Harness, name: &str, login: F) -> Result<(), String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    if !valid_name(name) {
        return Err(format!("`{name}` is not a valid account name"));
    }
    let _guard = lock_account(home, h, name)?;
    let dir = account_dir(home, h, name);
    recover_staging(&harness_dir(home, h), &dir, h, name)?;
    login().await
}

/// Locks an existing named account while its credentials or directory are changed.
pub fn lock_account(home: &Path, h: Harness, name: &str) -> Result<AccountMutationLock, String> {
    if !valid_name(name) {
        return Err(format!("`{name}` is not a valid account name"));
    }
    let dir = account_dir(home, h, name);
    let meta = dir
        .symlink_metadata()
        .map_err(|_| format!("no {} account `{name}`", h.name()))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!(
            "refusing to change unsafe account path for `{name}`"
        ));
    }
    let lock = harness_dir(home, h).join(format!(".{name}.reauth.lock"));
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock)
        .map_err(|_| format!("cannot open account lock for `{name}`"))?;
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| format!("cannot secure account lock for `{name}`"))?;
    use std::os::fd::AsRawFd;
    // The persistent inode and kernel lock avoid a PID publication window and stale-lock
    // deletion race. Closing the held file descriptor releases it even after a crash.
    let locked = unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if locked != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err(format!("account `{name}` is already being changed"));
        }
        return Err(format!("cannot lock account `{name}`"));
    }
    Ok(AccountMutationLock { _file: lock_file })
}

pub struct AccountMutationLock {
    _file: std::fs::File,
}

fn recover_staging(parent: &Path, live: &Path, h: Harness, name: &str) -> Result<(), String> {
    let prefix = format!(".{name}.reauth-");
    let entries =
        std::fs::read_dir(parent).map_err(|e| format!("cannot inspect account staging: {e}"))?;
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let stage = entry.path();
        match stage.symlink_metadata() {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
            Ok(_) => {
                std::fs::remove_file(&stage)
                    .map_err(|e| format!("cannot remove unsafe account staging entry: {e}"))?;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot inspect account staging entry: {e}")),
        }
        let backup = stage.join(".rollback");
        let committed = is_regular_file(&stage.join(".committed"));
        let backup_meta = backup.symlink_metadata().ok();
        if !committed
            && backup_meta
                .as_ref()
                .is_some_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
        {
            let files: &[&str] = match h {
                Harness::Claude => &[".credentials.json", ".claude.json"],
                Harness::Codex => &["auth.json"],
            };
            for file in files {
                let old = backup.join(file);
                if is_regular_file(&backup.join(format!("{file}.absent"))) {
                    remove_file_if_present(&live.join(file)).map_err(|e| {
                        format!("cannot clear interrupted credential promotion: {e}")
                    })?;
                }
                if is_regular_file(&old) {
                    remove_file_if_present(&live.join(file)).map_err(|e| {
                        format!("cannot clear interrupted credential promotion: {e}")
                    })?;
                    std::fs::rename(&old, live.join(file)).map_err(|e| {
                        format!("cannot restore interrupted account promotion: {e}")
                    })?;
                }
            }
        }
        std::fs::remove_dir_all(stage)
            .map_err(|e| format!("cannot clean interrupted account staging: {e}"))?;
    }
    Ok(())
}

/// Promote only verified file-backed credentials from staging, with rollback on any rename
/// failure. Claude's macOS keychain mode is path/user scoped and is deliberately unsupported.
pub fn promote_staged(h: Harness, stage: &Path, live: &Path) -> Result<(), String> {
    if h == Harness::Claude && cfg!(target_os = "macos") {
        return Err("isolated Claude re-auth is unavailable with macOS Keychain storage; use `claude auth login` in the account's normal config directory".into());
    }
    let files: &[&str] = match h {
        Harness::Claude => &[".credentials.json", ".claude.json"],
        Harness::Codex => &["auth.json"],
    };
    ensure_real_directory(stage, "staging")?;
    ensure_real_directory(live, "account")?;
    let valid = match h {
        Harness::Claude => {
            has_oauth_uuid(&stage.join(".claude.json"))
                && is_regular_file(&stage.join(".credentials.json"))
        }
        Harness::Codex => is_regular_file(&stage.join("auth.json")),
    };
    if !valid {
        return Err(format!(
            "{} login completed but file-backed credentials could not be verified; existing account was left unchanged. Recover with `{}={}` and `{}`",
            h.name(),
            h.dir_env(),
            live.display(),
            match h {
                Harness::Claude => "claude auth login --claudeai",
                Harness::Codex => "codex login",
            }
        ));
    }
    if h == Harness::Claude {
        merge_claude_account_metadata(stage, live)?;
    }
    let backup = stage.join(".rollback");
    std::fs::create_dir(&backup).map_err(|e| format!("cannot prepare promotion rollback: {e}"))?;
    let mut moved = Vec::new();
    for file in files {
        let source = stage.join(file);
        if !source.exists() {
            continue;
        }
        let destination = live.join(file);
        let old = backup.join(file);
        if let Ok(meta) = destination.symlink_metadata() {
            if meta.file_type().is_symlink() {
                let rollback = rollback_files(live, &backup, &moved);
                return Err(with_rollback_error(
                    format!("refusing to replace symlinked credential file {file}"),
                    rollback,
                ));
            }
            if let Err(e) = std::fs::rename(&destination, &old) {
                let rollback = rollback_files(live, &backup, &moved);
                return Err(with_rollback_error(
                    format!("cannot preserve existing {file} for rollback: {e}"),
                    rollback,
                ));
            }
            moved.push((*file, true));
        } else {
            // Recovery removes a half-promoted file that had no predecessor.
            if let Err(e) = std::fs::write(backup.join(format!("{file}.absent")), b"") {
                let rollback = rollback_files(live, &backup, &moved);
                return Err(with_rollback_error(
                    format!("cannot record absent {file} for rollback: {e}"),
                    rollback,
                ));
            }
            moved.push((*file, false));
        }
        if let Err(e) = std::fs::rename(&source, &destination) {
            let rollback = rollback_files(live, &backup, &moved);
            return Err(with_rollback_error(
                format!("cannot promote {file}: {e}"),
                rollback,
            ));
        }
    }
    let promoted_ok = match h {
        Harness::Claude => {
            has_oauth_uuid(&live.join(".claude.json"))
                && is_regular_file(&live.join(".credentials.json"))
        }
        Harness::Codex => is_regular_file(&live.join("auth.json")),
    };
    if !promoted_ok {
        let rollback = rollback_files(live, &backup, &moved);
        return Err(with_rollback_error(
            format!(
                "{} credentials failed post-promotion verification",
                h.name()
            ),
            rollback,
        ));
    }
    use std::os::unix::fs::OpenOptionsExt;
    let committed = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(stage.join(".committed"))
        .and_then(|mut file| {
            use std::io::Write;
            file.write_all(b"committed\n")
        });
    if let Err(e) = committed {
        let rollback = rollback_files(live, &backup, &moved);
        return Err(with_rollback_error(
            format!("cannot mark credential promotion committed: {e}"),
            rollback,
        ));
    }
    // Keep unrelated settings/history in live; discard only rollback copies after promotion.
    std::fs::remove_dir_all(&backup)
        .map_err(|e| format!("credentials promoted but rollback cleanup failed: {e}"))?;
    Ok(())
}

fn ensure_real_directory(path: &Path, label: &str) -> Result<(), String> {
    let meta = path
        .symlink_metadata()
        .map_err(|_| format!("{label} directory is unavailable"))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(format!("refusing unsafe {label} directory"));
    }
    Ok(())
}

fn is_regular_file(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && !meta.file_type().is_symlink())
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn with_rollback_error(message: String, rollback: Result<(), String>) -> String {
    match rollback {
        Ok(()) => format!("{message}; existing credentials were restored"),
        Err(e) => format!("{message}; rollback is incomplete and staging was retained: {e}"),
    }
}

fn merge_claude_account_metadata(stage: &Path, live: &Path) -> Result<(), String> {
    let staged_path = stage.join(".claude.json");
    let staged = std::fs::read(&staged_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .ok_or(
            "Claude login metadata could not be verified; existing account was left unchanged",
        )?;
    let oauth = staged
        .get("oauthAccount")
        .filter(|v| v.is_object())
        .cloned()
        .ok_or(
            "Claude login metadata could not be verified; existing account was left unchanged",
        )?;
    if oauth
        .get("accountUuid")
        .and_then(serde_json::Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(
            "Claude login identity could not be verified; existing account was left unchanged"
                .into(),
        );
    }
    let live_path = live.join(".claude.json");
    if live_path
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        return Err("existing Claude account metadata is a symlink; refusing promotion".into());
    }
    let mut merged = match std::fs::read(&live_path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .map_err(|_| "existing Claude account metadata is unreadable; refusing promotion")?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => serde_json::json!({}),
        Err(_) => {
            return Err(
                "existing Claude account metadata could not be read; refusing promotion".into(),
            );
        }
    };
    if !merged.is_object() {
        return Err(
            "existing Claude account metadata has an unsupported format; refusing promotion".into(),
        );
    }
    merged["oauthAccount"] = oauth;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = stage.join(".claude.json.promote");
    let bytes =
        serde_json::to_vec(&merged).map_err(|_| "cannot prepare Claude account metadata")?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(&bytes)
        })
        .map_err(|e| format!("cannot prepare Claude account metadata: {e}"))?;
    std::fs::rename(tmp, staged_path)
        .map_err(|e| format!("cannot stage Claude account metadata: {e}"))
}

fn rollback_files(live: &Path, backup: &Path, moved: &[(&str, bool)]) -> Result<(), String> {
    let mut errors = Vec::new();
    for (file, had_old) in moved.iter().rev() {
        let destination = live.join(file);
        if let Err(e) = remove_file_if_present(&destination) {
            errors.push(format!("cannot remove promoted {file}: {e}"));
            continue;
        }
        if *had_old && let Err(e) = std::fs::rename(backup.join(file), destination) {
            errors.push(format!("cannot restore {file}: {e}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn has_oauth_uuid(path: &Path) -> bool {
    is_regular_file(path)
        && std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| {
                v.pointer("/oauthAccount/accountUuid")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|uuid| !uuid.trim().is_empty())
}

/// Deterministic advisory groups. Only Claude's stable account UUID is currently available
/// without reading credentials or invoking a provider; unknowns are intentionally omitted.
pub fn duplicate_warnings(home: &Path) -> Vec<String> {
    let names = list(home, Harness::Claude);
    let mut ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in names {
        if let Some(id) = stable_account_identity(home, Harness::Claude, &name) {
            ids.entry(id).or_default().push(name);
        }
    }
    ids.into_values()
        .filter(|names| names.len() > 1)
        .map(|mut names| {
            names.sort();
            format!(
                "Claude accounts {} appear to use the same login",
                names.join(", ")
            )
        })
        .collect()
}

/// Stable provider identity for local comparisons. The returned value must stay in memory:
/// callers may compare it but must never display or persist it.
pub(crate) fn stable_account_identity(home: &Path, h: Harness, name: &str) -> Option<String> {
    match h {
        Harness::Claude => {
            let path = if name == DEFAULT {
                home.join(".claude.json")
            } else {
                account_dir(home, h, name).join(".claude.json")
            };
            if has_oauth_uuid(&path) {
                std::fs::read(path)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|v| {
                        v.pointer("/oauthAccount/accountUuid")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                    })
            } else {
                None
            }
        }
        // Codex's bounded `codex login status` output has no stable account metadata. Never
        // inspect auth.json, which contains credentials, or guess from plan metadata.
        Harness::Codex => None,
    }
}

/// Whether `account` (`None`: the normal login) is signed in, by [`Harness::signed_in`]. The
/// normal Claude login keeps `.claude.json` in the home dir, not in `~/.claude`.
pub fn signed_in(home: &Path, h: Harness, account: Option<&str>) -> bool {
    match (account, h) {
        (Some(name), _) => h.signed_in(&account_dir(home, h, name)),
        (None, Harness::Claude) => h.signed_in(home),
        (None, Harness::Codex) => h.signed_in(&h.default_dir(home)),
    }
}

/// An account name: 1 to 32 of `a-z`, `0-9`, `-`, `_`, starting with a letter or digit, and
/// not `default`.
pub fn valid_name(name: &str) -> bool {
    name != DEFAULT
        && (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// `~/.axl/accounts/<harness>`.
pub fn harness_dir(home: &Path, h: Harness) -> PathBuf {
    home.join(".axl").join("accounts").join(h.name())
}

/// `~/.axl/accounts/<harness>/<name>`.
pub fn account_dir(home: &Path, h: Harness, name: &str) -> PathBuf {
    harness_dir(home, h).join(name)
}

/// The named accounts of a harness, sorted.
pub fn list(home: &Path, h: Harness) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(harness_dir(home, h)) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| valid_name(n))
        .collect();
    names.sort();
    names
}

/// Creates the account dir (0700) if needed and links the shared config into it.
pub fn create(home: &Path, h: Harness, name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err(format!(
            "`{name}` is not an account name: use 1 to 32 of a-z, 0-9, - and _, not `default`"
        ));
    }
    let dir = account_dir(home, h, name);
    let made = || -> io::Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        link_shared(home, h, &dir)
    };
    made().map_err(|e| format!("cannot set up {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Links each shared entry the normal dir has and the account dir does not. Never replaces
/// what is there, so an entry the account made its own stays its own.
pub fn link_shared(home: &Path, h: Harness, dir: &Path) -> io::Result<()> {
    let shared = h.default_dir(home);
    for entry in h.shared() {
        let src = shared.join(entry);
        let dst = dir.join(entry);
        if src.symlink_metadata().is_ok() && dst.symlink_metadata().is_err() {
            std::os::unix::fs::symlink(&src, &dst)?;
        }
    }
    Ok(())
}

/// `~/.axl/accounts.toml`: machine-local account settings, no credentials.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Opt-in: a fresh launch without `--account` whose default account is at a limit
    /// starts on an account with known headroom instead (see [`choose_launch`]).
    #[serde(default)]
    pub auto_switch: bool,
    /// The account a launch without `--account` uses, per harness name.
    #[serde(default)]
    pub default: BTreeMap<String, String>,
}

pub fn settings_path(home: &Path) -> PathBuf {
    home.join(".axl").join("accounts.toml")
}

/// The settings, or the defaults when the file is missing or unreadable.
pub fn load(home: &Path) -> Settings {
    std::fs::read_to_string(settings_path(home))
        .ok()
        .and_then(|t| toml::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save(home: &Path, s: &Settings) -> Result<(), String> {
    let path = settings_path(home);
    let text = toml::to_string(s).map_err(|e| e.to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// The configured default account of a harness, while it still exists.
pub fn configured_default(home: &Path, h: Harness) -> Option<String> {
    load(home)
        .default
        .get(h.name())
        .filter(|n| account_dir(home, h, n).is_dir())
        .cloned()
}

/// Takes `--account <name>` / `--account=<name>` out of a launcher's arguments (before any
/// `--`); the rest go to the harness unchanged.
pub fn take_account_flag(args: &[String]) -> Result<(Option<String>, Vec<String>), String> {
    let mut account = None;
    let mut rest = Vec::with_capacity(args.len());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--" {
            rest.push(a.clone());
            rest.extend(it.by_ref().cloned());
            break;
        }
        let value = if a == "--account" {
            Some(
                it.next()
                    .cloned()
                    .ok_or("--account needs an account name")?,
            )
        } else {
            a.strip_prefix("--account=").map(str::to_string)
        };
        match value {
            Some(v) => account = Some(v),
            None => rest.push(a.clone()),
        }
    }
    Ok((account, rest))
}

/// The named account a launch uses: `--account` when given (`default` is the normal dir),
/// else the configured default. `None` is the harness's normal dir. An unknown name is an
/// error that lists the known ones.
pub fn choose(home: &Path, h: Harness, flag: Option<&str>) -> Result<Option<String>, String> {
    let Some(name) = flag.map(str::trim) else {
        return Ok(configured_default(home, h));
    };
    if name == DEFAULT {
        return Ok(None);
    }
    let known = list(home, h);
    if known.iter().any(|k| k == name) {
        return Ok(Some(name.to_string()));
    }
    let known = if known.is_empty() {
        "none yet".to_string()
    } else {
        known.join(", ")
    };
    Err(format!(
        "no {} account `{name}` (known: {DEFAULT}, {known}); add one with `axl account add {} {name}`",
        h.name(),
        h.name()
    ))
}

/// The environment changes for a launch on `account`: `(name, Some(value))` sets,
/// `(name, None)` removes. A named account gets its dir, `AXL_ACCOUNT`, and no credential
/// variables that would win over its login; the normal dir drops an inherited account.
pub fn launch_env(
    home: &Path,
    h: Harness,
    account: Option<&str>,
) -> Vec<(String, Option<OsString>)> {
    let mut env = Vec::new();
    match account {
        Some(name) => {
            env.push((
                h.dir_env().to_string(),
                Some(account_dir(home, h, name).into_os_string()),
            ));
            env.push((ACCOUNT_ENV.to_string(), Some(name.into())));
            if h == Harness::Claude {
                env.extend(CLAUDE_TOKEN_ENV.iter().map(|k| (k.to_string(), None)));
            }
        }
        None => {
            env.push((ACCOUNT_ENV.to_string(), None));
            // A dir inherited from a named account's session would keep that account.
            let inherited = std::env::var_os(h.dir_env()).map(PathBuf::from);
            if inherited.is_some_and(|d| d.starts_with(harness_dir(home, h))) {
                env.push((h.dir_env().to_string(), None));
            }
        }
    }
    env
}

/// The account a harness process runs on, from its environment (`AXL_ACCOUNT` and
/// `CLAUDE_CONFIG_DIR` / `CODEX_HOME`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Running {
    /// The named account; `None` is the harness's normal login.
    pub name: Option<String>,
    /// The harness's config dir when the environment moves it.
    pub config_dir: Option<PathBuf>,
}

impl Running {
    pub fn from_env(h: Harness) -> Self {
        Self::from_vars(h, &|k| std::env::var(k).ok())
    }

    pub fn from_vars(h: Harness, env: &dyn Fn(&str) -> Option<String>) -> Self {
        let set = |k: &str| env(k).filter(|v| !v.trim().is_empty());
        Self {
            name: set(ACCOUNT_ENV).filter(|n| n != DEFAULT),
            config_dir: set(h.dir_env()).map(PathBuf::from),
        }
    }

    /// The name readings carry for the UI: the named account when its name is valid, else
    /// `None` (the normal login).
    pub fn shown_name(&self) -> Option<String> {
        self.name.clone().filter(|n| valid_name(n))
    }

    /// The harness's config dir: the environment's, else the normal one.
    pub fn dir(&self, home: &Path, h: Harness) -> PathBuf {
        self.config_dir
            .clone()
            .unwrap_or_else(|| h.default_dir(home))
    }

    /// The account ref a reading of this process is sent under. Without named accounts for
    /// the harness it is what it always was: the hashed harness account id, else `default`.
    /// Once there are named accounts, each one, the normal login included, gets a ref of its
    /// own from its name and never `default`, so the server never folds two of them together.
    pub fn account_ref(&self, home: &Path, h: Harness, native_id: Option<&str>) -> String {
        if list(home, h).is_empty() {
            return crate::usage::limits::account_ref(native_id);
        }
        let name = self.name.as_deref().unwrap_or(DEFAULT);
        crate::usage::limits::account_ref(Some(&format!("axl-account:{}:{name}", h.name())))
    }
}

/// `~/.axl/sessions/<harness-pid>.account`: the account a Codex SessionStart hook saw in
/// its environment, for the bridge, which Codex starts without `AXL_ACCOUNT`.
pub fn session_account_path(home: &Path, harness_pid: u32) -> PathBuf {
    crate::bridge::session_file::path(home, harness_pid).with_extension("account")
}

/// The account recorded for a harness process, if any.
pub fn session_account(home: &Path, harness_pid: u32) -> Option<String> {
    std::fs::read_to_string(session_account_path(home, harness_pid))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|n| valid_name(n))
}

/// A window at or above this percentage, not yet reset, is at its limit.
pub const AT_LIMIT_PERCENT: f64 = 95.0;

/// `~/.axl/accounts/<harness>/.<name>.limits.json`: the last rate-limit reading of an
/// account (`default` for the normal login) on this machine, for `axl account list` and
/// auto-switch. Written by the statusline reader and the Codex bridge while the harness has
/// named accounts; `windows` as in `POST /v1/limits`.
pub fn reading_path(home: &Path, h: Harness, account: Option<&str>) -> PathBuf {
    harness_dir(home, h).join(format!(".{}.limits.json", account.unwrap_or(DEFAULT)))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Reading {
    windows: Vec<crate::usage::limits::WireWindow>,
}

/// Leaves `windows` as the account's last reading, while the harness has named accounts.
/// Silent on failure.
pub fn record_reading(
    home: &Path,
    h: Harness,
    account: Option<&str>,
    windows: &[crate::usage::limits::WireWindow],
) {
    if list(home, h).is_empty() || windows.is_empty() {
        return;
    }
    let reading = Reading {
        windows: windows.to_vec(),
    };
    if let Ok(bytes) = serde_json::to_vec(&reading) {
        let _ = write_unique(&reading_path(home, h, account), &bytes);
    }
}

/// Writes `path` (0600) through a temp file of its own, then renames it into place, so two
/// sessions on one account writing at once never share a temp file.
fn write_unique(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = PathBuf::from(tmp);
    let written = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// The window an account's last reading has at its limit at `now`: `(minutes, resets_at)`,
/// the 5-hour or weekly one at [`AT_LIMIT_PERCENT`] or more whose reset has not passed (one
/// without a reset time counts). `Err(())` when there is no reading.
fn limit_of(
    home: &Path,
    h: Harness,
    account: Option<&str>,
    now: time::OffsetDateTime,
) -> Result<Option<(i64, Option<String>)>, ()> {
    use time::format_description::well_known::Rfc3339;
    let bytes = std::fs::read(reading_path(home, h, account)).map_err(|_| ())?;
    let reading: Reading = serde_json::from_slice(&bytes).map_err(|_| ())?;
    Ok(reading
        .windows
        .into_iter()
        .filter(|w| matches!(w.minutes, 300 | 10080) && w.used_percent >= AT_LIMIT_PERCENT)
        .find(|w| {
            w.resets_at
                .as_deref()
                .and_then(|r| time::OffsetDateTime::parse(r, &Rfc3339).ok())
                .is_none_or(|r| r > now)
        })
        .map(|w| (w.minutes, w.resets_at)))
}

/// One line for `axl account list`: the last reading's highest window, if there is one.
pub fn reading_summary(home: &Path, h: Harness, account: Option<&str>) -> Option<String> {
    let bytes = std::fs::read(reading_path(home, h, account)).ok()?;
    let reading: Reading = serde_json::from_slice(&bytes).ok()?;
    let parts: Vec<String> = reading
        .windows
        .iter()
        .map(|w| {
            let name = match w.minutes {
                300 => "5-hour".to_string(),
                10080 => "weekly".to_string(),
                m => format!("{m}-minute"),
            };
            format!("{name} {:.0}%", w.used_percent)
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// The account a launch uses, and the one line to print when auto-switch moved it. With
/// `--account`, on a resume, or with auto-switch off, it is [`choose`]'s. Otherwise the
/// default is kept unless its last reading is at a limit; then the first other account (the
/// normal login, then the named ones by name) whose last reading has room. When none has,
/// the default stays. A running session is never switched: this runs only at launch.
pub fn choose_launch(
    home: &Path,
    h: Harness,
    flag: Option<&str>,
    resume: bool,
    now: time::OffsetDateTime,
) -> Result<(Option<String>, Option<String>), String> {
    let chosen = choose(home, h, flag)?;
    if flag.is_some() || resume || !load(home).auto_switch {
        return Ok((chosen, None));
    }
    let Ok(Some((minutes, resets))) = limit_of(home, h, chosen.as_deref(), now) else {
        return Ok((chosen, None));
    };
    let candidates = std::iter::once(None).chain(list(home, h).into_iter().map(Some));
    // A signed-out account cannot take the launch, so it is never a fallback.
    let candidates = candidates.filter(|c| *c != chosen && signed_in(home, h, c.as_deref()));
    for other in candidates {
        if matches!(limit_of(home, h, other.as_deref(), now), Ok(None)) {
            let window = if minutes == 300 { "5-hour" } else { "weekly" };
            let until = resets.map(|r| format!(" until {r}")).unwrap_or_default();
            let note = format!(
                "axl: {} account {} is at its {window} limit{until}; starting on {} (auto-switch)",
                h.name(),
                chosen.as_deref().unwrap_or(DEFAULT),
                other.as_deref().unwrap_or(DEFAULT),
            );
            return Ok((other, Some(note)));
        }
    }
    Ok((chosen, None))
}

/// Applies [`launch_env`]'s changes to a command.
pub fn apply(cmd: &mut tokio::process::Command, env: &[(String, Option<OsString>)]) {
    for (k, v) in env {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn interrupted_promotion_removes_files_that_were_absent() {
        let parent = tempfile::tempdir().unwrap();
        let live = parent.path().join("work");
        let backup = parent.path().join(".work.reauth-x/.rollback");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(live.join(".credentials.json"), "new").unwrap();
        std::fs::write(live.join(".claude.json"), "new").unwrap();
        std::fs::write(backup.join(".credentials.json.absent"), "").unwrap();
        std::fs::write(backup.join(".claude.json"), "old").unwrap();
        recover_staging(parent.path(), &live, Harness::Claude, "work").unwrap();
        assert!(!live.join(".credentials.json").exists());
        assert_eq!(
            std::fs::read_to_string(live.join(".claude.json")).unwrap(),
            "old"
        );
    }

    #[test]
    fn concurrent_reading_writes_never_share_a_temp_file() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".work.limits.json");
        std::thread::scope(|s| {
            for i in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for _ in 0..20 {
                        write_unique(path, format!("{{\"n\":{i}}}").as_bytes()).unwrap();
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            serde_json::from_str::<serde_json::Value>(&text).is_ok(),
            "{text}"
        );
        let left: Vec<_> = std::fs::read_dir(home.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "no temp file left behind");
    }

    #[test]
    fn names_are_plain_and_never_default() {
        for ok in ["work", "a", "personal-2", "x_y", "9lives"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in [
            "",
            "default",
            "Work",
            "-x",
            ".hidden",
            "a/b",
            &"x".repeat(33),
        ] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn account_flag_is_taken_before_double_dash_only() {
        assert_eq!(
            take_account_flag(&s(&["--account", "work", "--model", "opus"])).unwrap(),
            (Some("work".into()), s(&["--model", "opus"]))
        );
        assert_eq!(
            take_account_flag(&s(&["-c", "--account=me"])).unwrap(),
            (Some("me".into()), s(&["-c"]))
        );
        assert_eq!(
            take_account_flag(&s(&["--", "--account", "x"])).unwrap(),
            (None, s(&["--", "--account", "x"]))
        );
        assert!(take_account_flag(&s(&["--account"])).is_err());
    }

    #[test]
    fn create_links_existing_shared_entries_and_keeps_its_own() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        std::fs::create_dir_all(home.join(".codex/prompts")).unwrap();
        std::fs::write(home.join(".codex/config.toml"), "model = \"x\"\n").unwrap();
        let dir = create(home, Harness::Codex, "work").unwrap();
        assert_eq!(
            std::fs::read_link(dir.join("config.toml")).unwrap(),
            home.join(".codex/config.toml")
        );
        assert!(dir.join("prompts").symlink_metadata().unwrap().is_symlink());
        assert!(
            dir.join("AGENTS.md").symlink_metadata().is_err(),
            "missing stays missing"
        );
        // An entry of its own is never replaced.
        std::fs::write(home.join(".codex/AGENTS.md"), "shared").unwrap();
        std::fs::write(dir.join("AGENTS.md"), "own").unwrap();
        link_shared(home, Harness::Codex, &dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("AGENTS.md")).unwrap(),
            "own"
        );
        assert_eq!(list(home, Harness::Codex), ["work"]);
        assert!(create(home, Harness::Codex, "default").is_err());
    }
}
