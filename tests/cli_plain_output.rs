//! Machine-read output never carries ANSI styles, even when the environment forces colour
//! (`CLICOLOR_FORCE=1`): hook JSON, the statusline, `token create`'s token, the piped
//! `token list` TSV, `report` and `install --refresh`. Only the human screens (`axl status`,
//! terminal tables) are styled, and only by anstream's rules.
//!
//! No pty crate is a dependency, so stdout here is always a pipe; forcing colour through the
//! environment is the strongest check a pipe allows.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const ESC: u8 = 0x1b;

/// A fresh directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).unwrap();
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("axl-plain-{name}-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `axl <args>` with a clean environment: a temp HOME, a minimal PATH, `vars`, and `stdin`.
fn axl(home: &Path, args: &[&str], vars: &[(&str, &str)], stdin: &str) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_axl"));
    cmd.args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        // Never the real release check, never a real server.
        .env("AXL_RELEASES_URL", "off")
        .env("AXL_SERVER_URL", "http://127.0.0.1:1")
        .envs(vars.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

const FORCE: (&str, &str) = ("CLICOLOR_FORCE", "1");

fn assert_plain(what: &str, out: &Output) {
    assert!(
        !out.stdout.contains(&ESC),
        "{what}: ESC in stdout: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn hooks_stay_plain_under_forced_colour() {
    let home = TempDir::new("hook");
    let payload =
        r#"{"session_id":"s1","cwd":"/tmp","hook_event_name":"SessionStart","source":"startup"}"#;
    for event in [
        "session-start",
        "user-prompt-submit",
        "stop",
        "post-tool-use",
    ] {
        let out = axl(home.path(), &["hook", event], &[FORCE], payload);
        assert!(out.status.success(), "{event}: {out:?}");
        assert_plain(event, &out);
    }
    // session-start prints the Axle rules as hook JSON even with no server.
    let out = axl(home.path(), &["hook", "session-start"], &[FORCE], payload);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("additionalContext"), "{text}");
    let out = axl(
        home.path(),
        &["hook", "session-start", "--harness", "codex"],
        &[FORCE],
        payload,
    );
    assert_plain("codex session-start", &out);
}

#[test]
fn statusline_stays_plain_under_forced_colour() {
    let home = TempDir::new("statusline");
    let payload = r#"{"model":{"display_name":"Opus"},"workspace":{"current_dir":"/tmp"}}"#;
    let out = axl(home.path(), &["statusline"], &[FORCE], payload);
    assert_plain("statusline", &out);
}

#[test]
fn token_create_and_piped_token_list_stay_plain() {
    let home = TempDir::new("token");
    let db = format!("sqlite://{}", home.path().join("axl.db").display());
    let vars = [("DATABASE_URL", db.as_str()), FORCE];
    let out = axl(
        home.path(),
        &["token", "create", "--label", "ci"],
        &vars,
        "",
    );
    assert!(out.status.success(), "{out:?}");
    assert_plain("token create", &out);
    let token = String::from_utf8(out.stdout).unwrap();
    assert_eq!(token.lines().count(), 1, "only the token: {token:?}");

    let out = axl(home.path(), &["token", "list"], &vars, "");
    assert!(out.status.success(), "{out:?}");
    assert_plain("token list", &out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("\tci\t"), "piped list stays TSV: {text:?}");
    assert!(!text.contains('│'), "no table when piped: {text:?}");
}

#[test]
fn report_and_install_refresh_stay_plain() {
    let home = TempDir::new("report");
    let out = axl(
        home.path(),
        &["report", "released", "v1.0.0", "--soft"],
        &[FORCE],
        "",
    );
    assert!(out.status.success(), "--soft never fails: {out:?}");
    assert_plain("report", &out);

    let out = axl(
        home.path(),
        &["install", "--refresh", "--dry-run"],
        &[FORCE],
        "",
    );
    assert!(out.status.success(), "{out:?}");
    assert!(!out.stdout.is_empty(), "it says what it did");
    assert_plain("install --refresh", &out);
}

#[test]
fn status_is_plain_when_piped_and_honours_no_color() {
    let home = TempDir::new("status");
    // Piped, nothing forced: anstream's auto choice strips.
    let out = axl(home.path(), &["status"], &[], "");
    assert_plain("status (piped)", &out);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("Axle status\n"), "{text}");
    assert!(text.contains("\nSummary: "), "{text}");

    // NO_COLOR wins over CLICOLOR_FORCE.
    let out = axl(home.path(), &["status"], &[FORCE, ("NO_COLOR", "1")], "");
    assert_plain("status (NO_COLOR)", &out);

    // Forced colour styles the human screen, so the check above is not vacuous.
    let out = axl(home.path(), &["status"], &[FORCE], "");
    assert!(
        out.stdout.contains(&ESC),
        "{:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// The guided flows (`install`, `upgrade`, `uninstall`) draw only for a person at a
/// terminal: piped, they print the plain lines on stdout and no flow on stderr.
#[test]
fn guided_flows_stay_plain_when_piped() {
    let home = TempDir::new("flows");
    for args in [
        &["install", "--dry-run", "--local"][..],
        &["upgrade"][..],
        &["uninstall"][..],
    ] {
        let out = axl(home.path(), args, &[FORCE], "");
        assert_plain(&args.join(" "), &out);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.stderr.contains(&ESC) && !err.contains('┌') && !err.contains('└'),
            "{args:?}: a flow on stderr: {err:?}"
        );
    }
    let out = axl(
        home.path(),
        &["install", "--dry-run", "--local"],
        &[FORCE],
        "",
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.starts_with("would install the local service on http://127.0.0.1:"),
        "{text}"
    );
    assert!(text.contains("Dry run: nothing was written.\n"), "{text}");
    assert!(text.contains("\nHarness "), "{text}");
}
