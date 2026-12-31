//! `axl account …`, `axl claude --account` and `axl codex --account`: several subscription
//! accounts per harness, each in a config dir of its own.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::common;

struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("axl-accounts-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("bin")).unwrap();
        Self(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// A fake harness in `<home>/bin` that records its environment and arguments in
    /// `<home>/bin/<name>.log`, then runs `extra`.
    fn fake(&self, name: &str, vars: &[&str], extra: &str) {
        let mut body =
            String::from("#!/bin/sh\nlog=\"$(dirname \"$0\")/$(basename \"$0\").log\"\n");
        for v in vars {
            body.push_str(&format!("echo \"{v}=${{{v}:-}}\" >> \"$log\"\n"));
        }
        body.push_str("echo \"args=$*\" >> \"$log\"\n");
        body.push_str(extra);
        body.push('\n');
        common::fake_bin::fake_bin(&self.0.join("bin"), name, &body);
    }

    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join("bin").join(format!("{name}.log"))).unwrap_or_default()
    }

    fn axl(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_axl"))
            .args(args)
            .env_clear()
            .env("HOME", &self.0)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .env("ANTHROPIC_API_KEY", "sk-should-be-stripped")
            .output()
            .unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ok(out: &Output) -> String {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn account_add_creates_dir_links_config_and_logs_in_inside_it() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new("add");
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::write(home.path().join(".codex/config.toml"), "model = \"o3\"\n").unwrap();
    // The fake login writes an auth file nobody may read, as a real login would.
    home.fake(
        "codex",
        &["CODEX_HOME"],
        "echo '{\"tokens\":\"secret\"}' > \"$CODEX_HOME/auth.json\"; chmod 000 \"$CODEX_HOME/auth.json\"",
    );
    ok(&home.axl(&["account", "add", "codex", "work"]));

    let dir = home.path().join(".axl/accounts/codex/work");
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    assert_eq!(
        std::fs::read_link(dir.join("config.toml")).unwrap(),
        home.path().join(".codex/config.toml")
    );
    let log = home.log("codex");
    assert!(
        log.contains(&format!("CODEX_HOME={}", dir.display())),
        "{log}"
    );
    assert!(log.contains("args=login"), "{log}");

    // The list tells signed in from the file's presence; the token is never read.
    let list = ok(&home.axl(&["account", "list"]));
    assert!(list.contains("codex  work  signed in"), "{list}");
    assert_eq!(
        std::fs::metadata(dir.join("auth.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0
    );
}

#[test]
fn codex_reauth_stages_then_promotes_only_auth_and_preserves_history() {
    let home = Home::new("reauth");
    let live = home.path().join(".axl/accounts/codex/work");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(live.join("auth.json"), "old-auth").unwrap();
    std::fs::write(live.join("history.jsonl"), "history\n").unwrap();
    home.fake(
        "codex",
        &["CODEX_HOME", "OPENAI_API_KEY", "CODEX_ACCESS_TOKEN"],
        "(stat -c %a \"$CODEX_HOME\" 2>/dev/null || stat -f %Lp \"$CODEX_HOME\") >> \"$log\"; echo new-auth > \"$CODEX_HOME/auth.json\"",
    );
    let out = home.axl(&["account", "reauth", "codex", "work", "--", "--device-auth"]);
    ok(&out);
    let log = home.log("codex");
    assert!(
        log.contains("OPENAI_API_KEY=\n") && log.contains("CODEX_ACCESS_TOKEN=\n"),
        "{log}"
    );
    assert!(
        log.contains("args=-c cli_auth_credentials_store=\"file\" login --device-auth"),
        "{log}"
    );
    assert!(log.lines().any(|line| line == "700"), "{log}");
    assert_eq!(
        std::fs::read_to_string(live.join("auth.json"))
            .unwrap()
            .trim(),
        "new-auth"
    );
    assert_eq!(
        std::fs::read_to_string(live.join("history.jsonl")).unwrap(),
        "history\n"
    );
    let stage = home.path().join(".axl/accounts/codex");
    assert!(!std::fs::read_dir(stage).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".work.reauth-")
    }));
}

#[test]
fn failed_reauth_leaves_live_credentials_and_history_untouched() {
    let home = Home::new("reauth-fail");
    let live = home.path().join(".axl/accounts/codex/work");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(live.join("auth.json"), "old-auth").unwrap();
    std::fs::write(live.join("history.jsonl"), "history\n").unwrap();
    home.fake(
        "codex",
        &["CODEX_HOME"],
        "echo staged > \"$CODEX_HOME/auth.json\"; exit 9",
    );
    let out = home.axl(&["account", "reauth", "codex", "work"]);
    assert!(!out.status.success());
    assert_eq!(
        std::fs::read_to_string(live.join("auth.json")).unwrap(),
        "old-auth"
    );
    assert_eq!(
        std::fs::read_to_string(live.join("history.jsonl")).unwrap(),
        "history\n"
    );
}

#[test]
fn reauth_recovers_interrupted_promotion_backup_before_new_login() {
    let home = Home::new("reauth-recover");
    let parent = home.path().join(".axl/accounts/codex");
    let live = parent.join("work");
    let stale = parent.join(".work.reauth-stale");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(stale.join(".rollback")).unwrap();
    std::fs::write(live.join("auth.json"), "partial-new-auth").unwrap();
    std::fs::write(stale.join(".rollback/auth.json"), "old-auth").unwrap();
    home.fake(
        "codex",
        &["CODEX_HOME"],
        "echo fresh-auth > \"$CODEX_HOME/auth.json\"",
    );
    ok(&home.axl(&["account", "reauth", "codex", "work"]));
    assert_eq!(
        std::fs::read_to_string(live.join("auth.json"))
            .unwrap()
            .trim(),
        "fresh-auth"
    );
    assert!(!stale.exists());
}

#[test]
fn reauth_does_not_follow_an_unsafe_stale_staging_symlink() {
    use std::os::unix::fs::symlink;
    let home = Home::new("reauth-stale-symlink");
    let parent = home.path().join(".axl/accounts/codex");
    let live = parent.join("work");
    let outside = home.path().join("outside");
    let stale = parent.join(".work.reauth-stale");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::create_dir_all(outside.join(".rollback")).unwrap();
    std::fs::write(live.join("auth.json"), "partial-new-auth").unwrap();
    std::fs::write(outside.join(".rollback/auth.json"), "outside-data").unwrap();
    symlink(&outside, &stale).unwrap();
    home.fake("codex", &["CODEX_HOME"], "exit 9");
    let out = home.axl(&["account", "reauth", "codex", "work"]);
    assert!(!out.status.success());
    assert!(!stale.exists());
    assert_eq!(
        std::fs::read_to_string(live.join("auth.json")).unwrap(),
        "partial-new-auth"
    );
    assert_eq!(
        std::fs::read_to_string(outside.join(".rollback/auth.json")).unwrap(),
        "outside-data"
    );
}

#[test]
fn reauth_rejects_successful_login_without_verifiable_credentials() {
    let home = Home::new("reauth-unverified");
    let live = home.path().join(".axl/accounts/codex/work");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(live.join("auth.json"), "old-auth").unwrap();
    home.fake("codex", &["CODEX_HOME"], "exit 0");
    let out = home.axl(&["account", "reauth", "codex", "work"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("could not be verified"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(live.join("auth.json")).unwrap(),
        "old-auth"
    );
}

#[test]
fn reauth_refuses_symlink_account_directory_without_running_harness() {
    use std::os::unix::fs::symlink;
    let home = Home::new("reauth-symlink");
    let external = home.path().join("external");
    std::fs::create_dir_all(&external).unwrap();
    std::fs::create_dir_all(home.path().join(".axl/accounts/codex")).unwrap();
    symlink(&external, home.path().join(".axl/accounts/codex/work")).unwrap();
    home.fake("codex", &["CODEX_HOME"], "");
    let out = home.axl(&["account", "reauth", "codex", "work"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unsafe account path"));
    assert!(home.log("codex").is_empty());
}

#[test]
fn reauth_refuses_a_live_account_lock() {
    let home = Home::new("reauth-lock");
    let live = home.path().join(".axl/accounts/codex/work");
    std::fs::create_dir_all(&live).unwrap();
    let _lock =
        axle::accounts::lock_account(home.path(), axle::accounts::Harness::Codex, "work").unwrap();
    home.fake("codex", &["CODEX_HOME"], "");
    let out = home.axl(&["account", "reauth", "codex", "work"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("already being changed"));
    assert!(home.log("codex").is_empty());
}

#[cfg(target_os = "macos")]
#[test]
fn claude_reauth_is_refused_on_macos_without_touching_live_files() {
    let home = Home::new("claude-reauth-macos");
    let live = home.path().join(".axl/accounts/claude/work");
    std::fs::create_dir_all(&live).unwrap();
    let metadata = r#"{"oauthAccount":{"accountUuid":"old"},"projects":{"keep":true}}"#;
    std::fs::write(live.join(".credentials.json"), "old-secret").unwrap();
    std::fs::write(live.join(".claude.json"), metadata).unwrap();
    home.fake(
        "claude",
        &[],
        "echo new-secret > \"$CLAUDE_CONFIG_DIR/.credentials.json\"",
    );
    let out = home.axl(&["account", "reauth", "claude", "work"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("macOS Keychain storage"),
        "stderr: {stderr}"
    );
    assert!(home.log("claude").is_empty(), "the harness ran");
    assert_eq!(
        std::fs::read_to_string(live.join(".credentials.json")).unwrap(),
        "old-secret"
    );
    assert_eq!(
        std::fs::read_to_string(live.join(".claude.json")).unwrap(),
        metadata
    );
    let parent = home.path().join(".axl/accounts/claude");
    assert!(!std::fs::read_dir(parent).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".work.reauth-")
    }));
}

// macOS refuses isolated Claude re-auth (Keychain storage); see the test above.
#[cfg(not(target_os = "macos"))]
#[test]
fn claude_reauth_merges_oauth_identity_without_replacing_account_state() {
    let home = Home::new("claude-reauth");
    let live = home.path().join(".axl/accounts/claude/work");
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(live.join(".credentials.json"), "old-secret").unwrap();
    std::fs::write(
        live.join(".claude.json"),
        r#"{"oauthAccount":{"accountUuid":"old"},"projects":{"keep":true},"history":"keep"}"#,
    )
    .unwrap();
    home.fake(
        "claude",
        &["CLAUDE_CONFIG_DIR", "ANTHROPIC_API_KEY"],
        "echo new-secret > \"$CLAUDE_CONFIG_DIR/.credentials.json\"; echo '{\"oauthAccount\":{\"accountUuid\":\"new\"},\"projects\":{\"discard\":true}}' > \"$CLAUDE_CONFIG_DIR/.claude.json\"",
    );
    ok(&home.axl(&["account", "reauth", "claude", "work"]));
    let log = home.log("claude");
    assert!(log.contains("ANTHROPIC_API_KEY=\n"), "{log}");
    assert_eq!(
        std::fs::read_to_string(live.join(".credentials.json"))
            .unwrap()
            .trim(),
        "new-secret"
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(live.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        metadata
            .pointer("/oauthAccount/accountUuid")
            .and_then(|v| v.as_str()),
        Some("new")
    );
    assert_eq!(
        metadata.pointer("/projects/keep").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        metadata.get("history").and_then(|v| v.as_str()),
        Some("keep")
    );
    assert!(metadata.pointer("/projects/discard").is_none());
}

#[test]
fn claude_duplicate_warning_names_accounts_without_printing_identity() {
    let home = Home::new("duplicates");
    for n in ["alpha", "beta", "other"] {
        let dir = home.path().join(format!(".axl/accounts/claude/{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let id = if n == "other" {
            "different-secret-canary"
        } else {
            "same-secret-canary"
        };
        std::fs::write(
            dir.join(".claude.json"),
            format!(r#"{{"oauthAccount":{{"accountUuid":"{id}"}}}}"#),
        )
        .unwrap();
    }
    std::fs::create_dir_all(home.path().join(".axl/accounts/claude/unknown")).unwrap();
    let out = home.axl(&["account", "list"]);
    ok(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("alpha, beta") && err.contains("same login"),
        "{err}"
    );
    assert!(!err.contains("secret-canary"), "{err}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("secret-canary"));
}

#[test]
fn claude_launch_sets_config_dir_for_account_and_strips_flag() {
    let home = Home::new("claude");
    home.fake(
        "claude",
        &["CLAUDE_CONFIG_DIR", "AXL_ACCOUNT", "ANTHROPIC_API_KEY"],
        "",
    );
    std::fs::create_dir_all(home.path().join(".axl/accounts/claude/work")).unwrap();

    ok(&home.axl(&["claude", "--account", "work", "--model", "opus"]));
    let log = home.log("claude");
    let dir = home.path().join(".axl/accounts/claude/work");
    assert!(
        log.contains(&format!("CLAUDE_CONFIG_DIR={}", dir.display())),
        "{log}"
    );
    assert!(log.contains("AXL_ACCOUNT=work\n"), "{log}");
    assert!(
        log.contains("ANTHROPIC_API_KEY=\n"),
        "credentials stripped: {log}"
    );
    assert!(log.contains("args=--model opus\n"), "{log}");

    std::fs::remove_file(home.path().join("bin/claude.log")).unwrap();
    let out = home.axl(&["claude", "--account", "nope"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("nope") && err.contains("work"), "{err}");
    assert_eq!(home.log("claude"), "", "the fake never ran");
}

#[test]
fn codex_launch_sets_codex_home_and_account_for_named_account() {
    let home = Home::new("codex");
    // `axl codex` starts `codex app-server --listen ws://127.0.0.1:<port>` and waits for
    // its `/readyz` before the TUI runs, so the fake app-server answers it.
    home.fake(
        "codex",
        &["CODEX_HOME", "AXL_ACCOUNT"],
        r#"if [ "$1" = "app-server" ]; then exec python3 -I - "$3" <<'PY'
import http.server, sys
port = int(sys.argv[1].rsplit(":", 1)[1])
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
    def log_message(self, *a):
        pass
http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
PY
fi"#,
    );
    let dir = home.path().join(".axl/accounts/codex/work");
    std::fs::create_dir_all(&dir).unwrap();

    ok(&home.axl(&["codex", "--account", "work"]));
    let log = home.log("codex");
    assert!(
        log.contains(&format!("CODEX_HOME={}\n", dir.display())),
        "{log}"
    );
    assert!(log.contains("AXL_ACCOUNT=work\n"), "{log}");
    assert!(!log.contains("--account"), "flag stripped: {log}");
}

#[test]
fn auto_switch_is_off_by_default_and_only_picks_at_a_fresh_launch() {
    use time::format_description::well_known::Rfc3339;
    let home = Home::new("switch");
    home.fake("claude", &["AXL_ACCOUNT"], "");
    let dir = home.path().join(".axl/accounts/claude");
    for name in ["work", "personal"] {
        std::fs::create_dir_all(dir.join(name)).unwrap();
    }
    let signed_in = dir.join("personal/.claude.json");
    std::fs::write(&signed_in, r#"{"oauthAccount":{"accountUuid":"x"}}"#).unwrap();
    let at = |d: time::Duration| {
        (time::OffsetDateTime::now_utc() + d)
            .format(&Rfc3339)
            .unwrap()
    };
    let reading = |name: &str, used: f64, resets: String| {
        std::fs::write(
            dir.join(format!(".{name}.limits.json")),
            format!(
                r#"{{"windows":[{{"minutes":10080,"used_percent":{used},"resets_at":"{resets}"}}]}}"#
            ),
        )
        .unwrap();
    };
    reading("work", 100.0, at(time::Duration::days(1)));
    reading("personal", 10.0, at(time::Duration::days(3)));
    let settings = home.path().join(".axl/accounts.toml");
    std::fs::write(&settings, "[default]\nclaude = \"work\"\n").unwrap();

    // Each run: the account the fake saw, and stderr.
    let launch = |args: &[&str]| {
        let _ = std::fs::remove_file(home.path().join("bin/claude.log"));
        let mut all = vec!["claude"];
        all.extend_from_slice(args);
        let out = home.axl(&all);
        ok(&out);
        let log = home.log("claude");
        let account = log
            .lines()
            .find_map(|l| l.strip_prefix("AXL_ACCOUNT="))
            .unwrap()
            .to_string();
        (account, String::from_utf8_lossy(&out.stderr).into_owned())
    };

    // Off by default: the default, even at its limit.
    let (a, err) = launch(&[]);
    assert_eq!(a, "work");
    assert!(err.is_empty(), "{err}");

    std::fs::write(
        &settings,
        "auto_switch = true\n[default]\nclaude = \"work\"\n",
    )
    .unwrap();
    let (a, err) = launch(&[]);
    assert_eq!(a, "personal");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(
        err.contains("work") && err.contains("weekly") && err.contains("personal"),
        "{err}"
    );

    // A signed-out account is never the fallback, however much room its last reading had.
    std::fs::remove_file(&signed_in).unwrap();
    let (a, err) = launch(&[]);
    assert_eq!(a, "work");
    assert!(err.is_empty(), "{err}");
    std::fs::write(&signed_in, r#"{"oauthAccount":{"accountUuid":"x"}}"#).unwrap();

    // Never past an explicit choice or a resume.
    assert_eq!(launch(&["--account", "work"]).0, "work");
    assert_eq!(launch(&["--resume"]).0, "work");

    // Work's window has reset: it is used again.
    reading("work", 100.0, at(-time::Duration::hours(1)));
    let (a, err) = launch(&[]);
    assert_eq!(a, "work");
    assert!(err.is_empty(), "{err}");
}
