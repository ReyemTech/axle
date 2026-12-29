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
