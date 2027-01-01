//! Per harness (plan §9): the version and login probes, the command line and the files it
//! needs, and reading the run's summary. Claude Code runs `sandboxed` or `full`; Codex runs
//! `full` only (the harness spike, §1.4: its sandbox keeps the clone's `.git` read-only).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use super::config::NodeConfig;
use crate::accounts;
use crate::shared::fleet::{self as wire, HarnessOffer};

/// A probe (`--version`, the login check) gets this long.
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The run's directories: `<work_root>/<run>/{clone,tmp,cfg,axle}`. `axle` holds the run's
/// skills (`axle/.claude/skills/`), added to Claude Code with `--add-dir`.
#[derive(Debug, Clone)]
pub struct RunDirs {
    pub root: PathBuf,
    pub clone: PathBuf,
    pub tmp: PathBuf,
    pub cfg: PathBuf,
    pub axle: PathBuf,
}

impl RunDirs {
    pub fn new(work_root: &Path, run: uuid::Uuid) -> Self {
        let root = work_root.join(run.to_string());
        Self {
            clone: root.join("clone"),
            tmp: root.join("tmp"),
            cfg: root.join("cfg"),
            axle: root.join("axle"),
            root,
        }
    }
}

/// Runs `bin args…` with stdin closed; `(exit success, stdout)`, `None` when it could not
/// start or ran out of time.
pub(crate) async fn probe_cmd(bin: &str, args: &[&str]) -> Option<(bool, String)> {
    probe_cmd_within(PROBE_TIMEOUT, bin, args, &[]).await
}

/// [`probe_cmd`] with its own time limit.
pub(super) async fn probe_cmd_within(
    limit: Duration,
    bin: &str,
    args: &[&str],
    env: &[(String, Option<OsString>)],
) -> Option<(bool, String)> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env_remove(crate::session_mode::SESSION_ENV)
        .kill_on_drop(true);
    accounts::apply(&mut cmd, env);
    let out = tokio::time::timeout(limit, cmd.output()).await.ok()?.ok()?;
    Some((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// The harness's login check (plan §1.1): `claude auth status --json` and `codex login
/// status` exit 0 when signed in. `env` is the account's ([`run_account`]).
pub async fn signed_in(harness: &str, bin: &str, env: &[(String, Option<OsString>)]) -> bool {
    let args: &[&str] = match harness {
        "claude-code" => &["auth", "status", "--json"],
        "codex" => &["login", "status"],
        _ => return false,
    };
    probe_cmd_within(PROBE_TIMEOUT, bin, args, env)
        .await
        .is_some_and(|(ok, _)| ok)
}

/// An account's environment changes ([`accounts::launch_env`]): `Some` sets, `None` removes.
pub type AccountEnv = Vec<(String, Option<OsString>)>;

/// The account environment a local run of `harness` starts with, and the auto-switch note:
/// the node's pin (`[harness.<h>] account`, never switched), else the machine's default
/// account with auto-switch. None for a vault-backed run, whose API key the account
/// environment would remove, or a harness without accounts.
pub fn run_account(
    home: &Path,
    cfg: &NodeConfig,
    harness: &str,
    vault_backed: bool,
    now: time::OffsetDateTime,
) -> Result<(AccountEnv, Option<String>), String> {
    let h = match harness {
        _ if vault_backed => return Ok((Vec::new(), None)),
        "claude-code" => accounts::Harness::Claude,
        "codex" => accounts::Harness::Codex,
        _ => return Ok((Vec::new(), None)),
    };
    let pin = cfg.harness(harness).account;
    let (account, note) = accounts::choose_launch(home, h, pin.as_deref(), false, now)?;
    if let Some(name) = &account {
        accounts::create(home, h, name)?;
    }
    Ok((accounts::launch_env(home, h, account.as_deref()), note))
}

/// The limits reference (`accounts::Running::account_ref`) of the account a local run of
/// `harness` would launch on now, as [`run_account`] picks it. Opaque: a hash, never the
/// account's name or identity. `None` without named accounts, where readings keep their
/// legacy refs, for a harness without accounts, or when the pin is unknown. Only a `local`
/// executor runs on this machine's accounts: a recipe's `exec-run` picks its account on the
/// target, and Docker and Kubernetes runs have none, so their offers name no account.
pub fn selected_account_ref(home: &Path, cfg: &NodeConfig, harness: &str) -> Option<String> {
    if cfg.executor() != super::config::LOCAL {
        return None;
    }
    let h = match harness {
        "claude-code" => accounts::Harness::Claude,
        "codex" => accounts::Harness::Codex,
        _ => return None,
    };
    if accounts::list(home, h).is_empty() {
        return None;
    }
    let pin = cfg.harness(harness).account;
    let now = time::OffsetDateTime::now_utc();
    let (name, _) = accounts::choose_launch(home, h, pin.as_deref(), false, now).ok()?;
    let running = accounts::Running {
        name,
        config_dir: None,
    };
    Some(running.account_ref(home, h, None))
}

/// A variable as `env` leaves it: its change if it has one, else this process's value.
pub fn account_var(env: &[(String, Option<OsString>)], key: &str) -> Option<String> {
    match env.iter().find(|(k, _)| k == key) {
        Some((_, v)) => v.as_ref().map(|v| v.to_string_lossy().into_owned()),
        None => std::env::var(key).ok(),
    }
}

/// What this node offers of `harness`: `None` when it is disabled, not installed, older
/// than `MIN_VERSIONS`, or (Codex) the node is not `full`. The login is the one of the
/// account the next run would use.
pub async fn probe(home: &Path, cfg: &NodeConfig, harness: &str) -> Option<HarnessOffer> {
    if cfg.harness(harness).enabled == Some(false) || (harness == "codex" && !cfg.full()) {
        return None;
    }
    let bin = cfg.bin(harness);
    let (ok, out) = probe_cmd(&bin, &["--version"]).await?;
    let version = out.lines().next().unwrap_or_default().trim().to_string();
    if !ok || !wire::version_accepted(harness, &version) {
        return None;
    }
    let env = match run_account(home, cfg, harness, false, time::OffsetDateTime::now_utc()) {
        Ok((env, _)) => Some(env),
        Err(e) => {
            eprintln!("axl node: {e}");
            None
        }
    };
    let ok = match env {
        Some(env) => signed_in(harness, &bin, &env).await,
        None => false,
    };
    let login = if ok { "ok" } else { "needs_login" };
    Some(HarnessOffer {
        name: harness.to_string(),
        version,
        login: login.to_string(),
        account_ref: selected_account_ref(home, cfg, harness),
    })
}

/// Offers declared for a recipe's remote environment. `None` means no declaration was made,
/// so the daemon should keep probing the local host. An empty declaration means offer none.
pub fn recipe_offers(
    cfg: &NodeConfig,
    declared: &[super::config::RecipeHarness],
) -> Vec<HarnessOffer> {
    declared
        .iter()
        .filter(|h| {
            cfg.harness(&h.name).enabled != Some(false) && (h.name != "codex" || cfg.full())
        })
        .map(|h| HarnessOffer {
            name: h.name.clone(),
            version: h.version.clone(),
            login: h.login.clone(),
            // A remote environment launches with its own login; no local account applies.
            account_ref: None,
        })
        .collect()
}

/// A harness launch: the program, its arguments, and files to write first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub program: String,
    pub args: Vec<String>,
    pub files: Vec<(PathBuf, String)>,
}

/// The hosts a `sandboxed` Claude run may reach: GitHub, the Axle server and the package
/// registries (owner decision Q4).
const ALLOWED_DOMAINS: [&str; 9] = [
    "github.com",
    "api.github.com",
    "*.githubusercontent.com",
    "crates.io",
    "static.crates.io",
    "index.crates.io",
    "registry.npmjs.org",
    "pypi.org",
    "files.pythonhosted.org",
];

/// What a launch needs beyond the config and the claim.
pub struct LaunchEnv<'a> {
    /// The installed `axl` (this process's own canonical path).
    pub axl: &'a Path,
    pub server_url: &'a str,
    /// `CARGO_HOME`, `CARGO_TARGET_DIR`: also writable under the sandbox.
    pub cargo_dirs: Vec<PathBuf>,
    /// The composed instructions: Claude Code gets them appended to its system prompt (from
    /// `cfg/instructions.md`), Codex ahead of its prompt.
    pub instructions: Option<String>,
    /// Skills were written under `dirs.axle`: Claude Code adds it with `--add-dir`.
    pub skills: bool,
    /// Installed plugins Claude Code loads for this run only (`--plugin-dir`).
    pub plugin_dirs: Vec<PathBuf>,
}

/// The command line and files for `claim` (plan §9.3).
pub fn launch(
    cfg: &NodeConfig,
    claim: &wire::ClaimedRun,
    dirs: &RunDirs,
    env: &LaunchEnv<'_>,
) -> Launch {
    let bin = cfg.bin(&claim.harness);
    let run_dir = dirs.root.display().to_string();
    let instructions = env.instructions.as_deref().filter(|t| !t.trim().is_empty());
    if claim.harness == "codex" {
        let last = dirs.tmp.join("last.txt").display().to_string();
        // Codex has no system prompt flag: the instructions go ahead of the task's prompt.
        let prompt = match instructions {
            Some(t) => format!("{t}\n\n---\n\n{}", claim.prompt),
            None => claim.prompt.clone(),
        };
        return Launch {
            program: bin,
            args: vec![
                "exec".into(),
                "--json".into(),
                "-C".into(),
                dirs.clone.display().to_string(),
                "--add-dir".into(),
                run_dir,
                "--dangerously-bypass-approvals-and-sandbox".into(),
                "-p".into(),
                wire::CODEX_PROFILE.into(),
                "-o".into(),
                last,
                prompt,
            ],
            files: Vec::new(),
        };
    }
    let mcp = dirs.cfg.join("mcp.json");
    let mcp_json = json!({"mcpServers": {"axle": {
        "command": env.axl.display().to_string(),
        "args": ["bridge", "--harness", "claude-code"],
    }}});
    let mut files = vec![(mcp.clone(), mcp_json.to_string())];
    let mut args = vec![
        "-p".to_string(),
        claim.prompt.clone(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--mcp-config".into(),
        mcp.display().to_string(),
        "--strict-mcp-config".into(),
    ];
    if cfg.full() {
        args.push("--dangerously-skip-permissions".into());
    } else {
        let settings = dirs.cfg.join("settings.json");
        files.push((settings.clone(), sandbox_settings(dirs, env).to_string()));
        let accept_edits =
            cfg.harness("claude-code").permission_mode.as_deref() == Some("acceptEdits");
        if accept_edits {
            // `auto` needs no list; `acceptEdits` denies the MCP tools unless listed (S5).
            let mut allow = vec!["mcp__axle__*".to_string()];
            allow.extend(cfg.allow.iter().cloned());
            args.extend(["--permission-mode".into(), "acceptEdits".into()]);
            args.extend(["--allowedTools".into(), allow.join(" ")]);
        } else {
            args.extend(["--permission-mode".into(), "auto".into()]);
        }
        args.extend([
            "--permission-prompts".into(),
            "none".into(),
            "--settings".into(),
            settings.display().to_string(),
        ]);
    }
    args.extend(["--add-dir".into(), run_dir]);
    if env.skills {
        args.extend(["--add-dir".into(), dirs.axle.display().to_string()]);
    }
    if let Some(text) = instructions {
        let file = dirs.cfg.join("instructions.md");
        args.extend([
            "--append-system-prompt-file".into(),
            file.display().to_string(),
        ]);
        files.push((file, text.to_string()));
    }
    for dir in &env.plugin_dirs {
        args.extend(["--plugin-dir".into(), dir.display().to_string()]);
    }
    args.extend(["-n".into(), format!("run-{}", claim.short)]);
    Launch {
        program: bin,
        args,
        files,
    }
}

/// Claude Code's `sandboxed` settings (plan §9.3).
fn sandbox_settings(dirs: &RunDirs, env: &LaunchEnv<'_>) -> Value {
    let mut write = vec![dirs.root.display().to_string()];
    write.extend(env.cargo_dirs.iter().map(|d| d.display().to_string()));
    let mut domains: Vec<String> = ALLOWED_DOMAINS.iter().map(|d| d.to_string()).collect();
    if let Some(host) = url::Url::parse(env.server_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
    {
        domains.push(host);
    }
    json!({
        "permissions": { "denyInsteadOfPrompting": true },
        "sandbox": {
            "enabled": true,
            "failIfUnavailable": true,
            "allowUnsandboxedCommands": false,
            "filesystem": { "allowWrite": write },
            "network": { "allowedDomains": domains },
        }
    })
}

/// `$CODEX_HOME/axl-fleet.config.toml`, the profile every Codex run starts with: the axle
/// MCP server is this `axl`, and gets the run's variables (Codex forwards only those listed).
pub fn codex_profile(axl: &Path) -> String {
    let q = |s: &str| serde_json::to_string(s).unwrap_or_default();
    format!(
        "# Written by `axl node` for Axle fleet runs (`codex exec -p {profile}`); `axl uninstall` \
         removes it.\n[mcp_servers.axle]\ncommand = {axl}\nargs = [\"bridge\", \"--harness\", \
         \"codex\"]\nenv_vars = [\"AXL_SERVER_URL\", \"AXL_TOKEN\", \"AXL_HOST\", {run}, \
         {epoch}]\n\n[sandbox_workspace_write]\nnetwork_access = true\n",
        profile = wire::CODEX_PROFILE,
        axl = q(&axl.display().to_string()),
        run = q(wire::RUN_ENV),
        epoch = q(wire::EPOCH_ENV),
    )
}

/// Where Codex reads profiles: `$CODEX_HOME`, else `~/.codex`.
pub fn codex_home(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    env("CODEX_HOME")
        .filter(|h| !h.trim().is_empty())
        .map_or_else(|| home.join(".codex"), PathBuf::from)
}

/// The fleet profile's path under `codex_home`.
pub fn codex_profile_path(codex_home: &Path) -> PathBuf {
    codex_home.join(format!("{}.config.toml", wire::CODEX_PROFILE))
}

/// Claude Code's result: the **last** line whose `type` is `result` (a plugin's `system` line
/// can follow it, S5): its `result` text and `is_error`.
pub fn claude_result(line: &str) -> Option<(String, bool)> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    if v["type"] != "result" {
        return None;
    }
    Some((
        v["result"].as_str().unwrap_or_default().to_string(),
        v["is_error"].as_bool().unwrap_or(false),
    ))
}

/// Codex's `thread.started` line: the thread id (its rollout file ends in it).
pub fn codex_thread(line: &str) -> Option<String> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    (v["type"] == "thread.started")
        .then(|| v["thread_id"].as_str().map(str::to_string))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn signed_in_probe_runs_on_the_account_env() {
        let check = [
            "-c",
            "test \"$CLAUDE_CONFIG_DIR\" = /acct && test -z \"$ANTHROPIC_API_KEY\"",
        ];
        let env: AccountEnv = vec![
            ("CLAUDE_CONFIG_DIR".into(), Some("/acct".into())),
            ("ANTHROPIC_API_KEY".into(), None),
        ];
        let probe = |env| probe_cmd_within(PROBE_TIMEOUT, "/bin/sh", &check, env);
        assert_eq!(probe(&env).await.map(|(ok, _)| ok), Some(true));
        assert_eq!(probe(&[]).await.map(|(ok, _)| ok), Some(false));
    }

    #[test]
    fn vault_run_keeps_its_api_key() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join(".axl/accounts/claude/work")).unwrap();
        std::fs::write(
            h.join(".axl/accounts.toml"),
            "[default]\nclaude = \"work\"\n",
        )
        .unwrap();
        let cfg = NodeConfig::new("https://axle.example", "mini");
        let now = time::OffsetDateTime::now_utc();
        // A subscription run moves to the account and drops credential variables.
        let (env, _) = run_account(h, &cfg, "claude-code", false, now).unwrap();
        assert!(
            env.contains(&("AXL_ACCOUNT".into(), Some("work".into()))),
            "{env:?}"
        );
        assert!(env.contains(&("ANTHROPIC_API_KEY".into(), None)), "{env:?}");
        // A vault-backed run changes nothing, so its key reaches the harness.
        let (env, note) = run_account(h, &cfg, "claude-code", true, now).unwrap();
        assert!(env.is_empty() && note.is_none(), "{env:?}");
        // A pin that names no account fails the run instead of falling back.
        let mut cfg = cfg;
        cfg.harness.insert(
            "claude-code".into(),
            super::super::config::HarnessConfig {
                account: Some("gone".into()),
                ..Default::default()
            },
        );
        let err = run_account(h, &cfg, "claude-code", false, now).unwrap_err();
        assert!(err.contains("no claude account `gone`"), "{err}");
    }

    #[test]
    fn offer_account_ref_follows_the_launch_choice() {
        use crate::accounts::{self as acc, Harness::Claude};
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let mut cfg = NodeConfig::new("https://axle.example", "mini");
        let now = time::OffsetDateTime::now_utc();
        // The ref of the account `run_account` launches on, from the env it sets.
        let launched = |cfg: &NodeConfig| {
            let (env, _) = run_account(h, cfg, "claude-code", false, now).unwrap();
            let name = env
                .iter()
                .find(|(k, _)| k == acc::ACCOUNT_ENV)
                .and_then(|(_, v)| v.as_ref())
                .map(|v| v.to_string_lossy().into_owned());
            acc::Running {
                name,
                config_dir: None,
            }
            .account_ref(h, Claude, None)
        };
        let named =
            |n: &str| crate::usage::limits::account_ref(Some(&format!("axl-account:claude:{n}")));
        let check = |cfg: &NodeConfig, want: &str| {
            let got = selected_account_ref(h, cfg, "claude-code");
            assert_eq!(
                got.as_deref(),
                Some(named(want).as_str()),
                "selected {want}"
            );
            assert_eq!(
                got.as_deref(),
                Some(launched(cfg).as_str()),
                "matches the launch"
            );
            let got = got.unwrap();
            assert!(got.len() == 16 && !got.contains(want), "opaque: {got}");
        };
        let reading = |account: Option<&str>, used: f64| {
            let resets = (now + time::Duration::hours(1))
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap();
            acc::record_reading(
                h,
                Claude,
                account,
                &[crate::usage::limits::WireWindow {
                    minutes: 300,
                    used_percent: used,
                    resets_at: Some(resets),
                }],
            );
        };
        // Without named accounts the offer keeps its legacy shape.
        std::fs::write(h.join(".claude.json"), r#"{"oauthAccount":{}}"#).unwrap();
        assert_eq!(selected_account_ref(h, &cfg, "claude-code"), None);
        assert_eq!(selected_account_ref(h, &cfg, "gemini"), None);
        for account in ["work", "other"] {
            let dir = acc::create(h, Claude, account).unwrap();
            std::fs::write(dir.join(".claude.json"), r#"{"oauthAccount":{}}"#).unwrap();
        }
        // The normal login once there are named accounts.
        check(&cfg, "default");
        // The node's pin.
        cfg.harness.insert(
            "claude-code".into(),
            super::super::config::HarnessConfig {
                account: Some("other".into()),
                ..Default::default()
            },
        );
        check(&cfg, "other");
        // An unknown pin fails the run, so it offers no account.
        cfg.harness.get_mut("claude-code").unwrap().account = Some("gone".into());
        assert_eq!(selected_account_ref(h, &cfg, "claude-code"), None);
        cfg.harness.get_mut("claude-code").unwrap().account = None;
        // The machine's default account.
        let mut settings = acc::Settings::default();
        settings.default.insert("claude".into(), "work".into());
        acc::save(h, &settings).unwrap();
        check(&cfg, "work");
        // Auto-switch keeps the default below its limit...
        settings.auto_switch = true;
        acc::save(h, &settings).unwrap();
        reading(Some("work"), 50.0);
        check(&cfg, "work");
        // ...and at it moves to the first signed-in account with known room: the normal
        // login has no reading, so `other`.
        reading(Some("work"), 100.0);
        reading(Some("other"), 10.0);
        check(&cfg, "other");
        // The selection changes between probes as readings arrive: with no room left
        // anywhere the default stays, and room on the normal login moves there.
        reading(Some("other"), 100.0);
        check(&cfg, "work");
        reading(None, 20.0);
        check(&cfg, "default");
        // A pin is never switched.
        cfg.harness.get_mut("claude-code").unwrap().account = Some("work".into());
        check(&cfg, "work");
        // A recipe runs on the target's accounts, not this machine's: no account, even
        // with a local default.
        cfg.harness.get_mut("claude-code").unwrap().account = None;
        cfg.recipe.insert(
            "ssh".into(),
            super::super::config::RecipeConfig {
                start: "x".into(),
                ..Default::default()
            },
        );
        cfg.executor = Some("ssh".into());
        assert_eq!(selected_account_ref(h, &cfg, "claude-code"), None);
    }

    fn claim(harness: &str) -> wire::ClaimedRun {
        wire::ClaimedRun {
            run: uuid::Uuid::now_v7(),
            epoch: 1,
            token: "axl_run_secret".into(),
            expires_at: time::OffsetDateTime::UNIX_EPOCH,
            task: uuid::Uuid::now_v7(),
            short: "axl-12345678".into(),
            project_key: "github.com/acme/web".into(),
            repo_url: "https://github.com/acme/web.git".into(),
            base_branch: None,
            harness: harness.into(),
            purpose: "work".into(),
            slot: 1,
            prompt: "[axl fleet] work it".into(),
        }
    }

    fn env() -> LaunchEnv<'static> {
        LaunchEnv {
            axl: Path::new("/opt/homebrew/bin/axl"),
            server_url: "https://axle.example:7420",
            cargo_dirs: vec![PathBuf::from("/Users/n/.cargo")],
            instructions: None,
            skills: false,
            plugin_dirs: vec![],
        }
    }

    #[test]
    fn claude_sandboxed_full_and_accept_edits() {
        let dirs = RunDirs::new(Path::new("/w"), uuid::Uuid::nil());
        let mut cfg = NodeConfig::new("https://axle.example", "mini");
        let l = launch(&cfg, &claim("claude-code"), &dirs, &env());
        assert_eq!(l.program, "claude");
        assert_eq!(&l.args[..2], ["-p", "[axl fleet] work it"]);
        let joined = l.args.join(" ");
        for want in [
            "--output-format stream-json --verbose",
            "--strict-mcp-config",
            "--permission-mode auto --permission-prompts none --settings",
            "-n run-axl-12345678",
        ] {
            assert!(joined.contains(want), "{want}: {joined}");
        }
        assert!(!joined.contains("axl_run_secret"), "no token in argv");
        let mcp: Value = serde_json::from_str(&l.files[0].1).unwrap();
        assert_eq!(
            mcp["mcpServers"]["axle"]["command"],
            "/opt/homebrew/bin/axl"
        );
        let settings: Value = serde_json::from_str(&l.files[1].1).unwrap();
        assert_eq!(settings["sandbox"]["failIfUnavailable"], true);
        let domains = settings["sandbox"]["network"]["allowedDomains"].to_string();
        assert!(domains.contains("\"axle.example\""), "{domains}");
        let write = settings["sandbox"]["filesystem"]["allowWrite"].to_string();
        assert!(write.contains("/Users/n/.cargo"), "{write}");

        cfg.harness.insert(
            "claude-code".into(),
            super::super::config::HarnessConfig {
                permission_mode: Some("acceptEdits".into()),
                ..Default::default()
            },
        );
        cfg.allow = vec!["Bash(cargo:*)".into()];
        let joined = launch(&cfg, &claim("claude-code"), &dirs, &env())
            .args
            .join(" ");
        assert!(
            joined.contains(
                "--permission-mode acceptEdits --allowedTools mcp__axle__* Bash(cargo:*)"
            ),
            "{joined}"
        );

        cfg.permission_profile = "full".into();
        let l = launch(&cfg, &claim("claude-code"), &dirs, &env());
        let joined = l.args.join(" ");
        assert!(
            joined.contains("--dangerously-skip-permissions"),
            "{joined}"
        );
        assert!(!joined.contains("--settings"), "{joined}");
        assert_eq!(l.files.len(), 1);
    }

    #[test]
    fn instructions_skills_and_plugins_reach_each_harness() {
        let dirs = RunDirs::new(Path::new("/w"), uuid::Uuid::nil());
        let cfg = NodeConfig::new("https://axle.example", "mini");
        let mut e = env();
        e.instructions = Some("## Owner instructions\n\nBe brief.".into());
        e.skills = true;
        e.plugin_dirs = vec![PathBuf::from("/w/p/impeccable")];
        let l = launch(&cfg, &claim("claude-code"), &dirs, &e);
        let joined = l.args.join(" ");
        let run = "/w/00000000-0000-0000-0000-000000000000";
        for want in [
            format!("--add-dir {run}/axle"),
            format!("--append-system-prompt-file {run}/cfg/instructions.md"),
            "--plugin-dir /w/p/impeccable".to_string(),
        ] {
            assert!(joined.contains(&want), "{want}: {joined}");
        }
        let (_, text) = l
            .files
            .iter()
            .find(|(p, _)| p.ends_with("instructions.md"))
            .unwrap();
        assert!(text.contains("Be brief."));

        // Codex: the instructions ahead of the prompt; no skills folder, no plugins.
        let l = launch(&cfg, &claim("codex"), &dirs, &e);
        let prompt = l.args.last().unwrap();
        assert!(prompt.starts_with("## Owner instructions"), "{prompt}");
        assert!(prompt.ends_with("[axl fleet] work it"), "{prompt}");
        assert!(!l.args.join(" ").contains("--plugin-dir"));
    }

    #[test]
    fn codex_runs_full_with_the_fleet_profile() {
        let dirs = RunDirs::new(Path::new("/w"), uuid::Uuid::nil());
        let cfg = NodeConfig::new("https://axle.example", "mini");
        let l = launch(&cfg, &claim("codex"), &dirs, &env());
        assert_eq!(l.program, "codex");
        let joined = l.args.join(" ");
        assert!(
            joined.starts_with("exec --json -C /w/00000000-0000-0000-0000-000000000000/clone"),
            "{joined}"
        );
        assert!(
            joined.contains("--dangerously-bypass-approvals-and-sandbox -p axl-fleet -o"),
            "{joined}"
        );
        assert_eq!(l.args.last().unwrap(), "[axl fleet] work it");
        let profile = codex_profile(Path::new("/opt/homebrew/bin/axl"));
        let parsed: toml::Table = toml::from_str(&profile).unwrap();
        assert_eq!(
            parsed["mcp_servers"]["axle"]["command"].as_str(),
            Some("/opt/homebrew/bin/axl")
        );
        assert_eq!(
            parsed["mcp_servers"]["axle"]["env_vars"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(
            parsed["sandbox_workspace_write"]["network_access"].as_bool(),
            Some(true)
        );
    }

    #[test]
    fn the_result_is_the_last_result_line_not_the_last_line() {
        let out = include_str!("../../tests/fixtures/fleet/claude-not-logged-in.jsonl");
        let last = out.lines().filter_map(claude_result).next_back().unwrap();
        assert!(last.1, "is_error");
        assert!(last.0.contains("Not logged in"), "{}", last.0);
        assert_eq!(
            claude_result(r#"{"type":"system","subtype":"ui_status"}"#),
            None
        );
        assert_eq!(
            codex_thread(r#"{"type":"thread.started","thread_id":"t1"}"#),
            Some("t1".into())
        );
    }

    #[test]
    fn auth_patterns_match_the_spike_fixtures_only() {
        for (harness, text) in [
            (
                "claude-code",
                include_str!("../../tests/fixtures/fleet/claude-not-logged-in.jsonl"),
            ),
            (
                "claude-code",
                include_str!("../../tests/fixtures/fleet/claude-invalid-api-key.jsonl"),
            ),
            (
                "codex",
                include_str!("../../tests/fixtures/fleet/codex-not-logged-in.stderr.txt"),
            ),
            (
                "codex",
                include_str!("../../tests/fixtures/fleet/codex-invalid-api-key.jsonl"),
            ),
        ] {
            assert!(wire::auth_failed_in(harness, text), "{harness}: {text}");
        }
        for noise in [
            "axl: axle server answered 401 Unauthorized",
            "mcp server github: authentication required",
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"stream disconnected\"}}",
        ] {
            assert!(!wire::auth_failed_in("claude-code", noise), "{noise}");
            assert!(!wire::auth_failed_in("codex", noise), "{noise}");
        }
    }
}
