//! `axl statusline` (the opt-in Claude Code statusline wrapper that reads the rate-limit
//! windows) and `axl install --statusline` / `axl uninstall --statusline`. Temp homes only:
//! nothing here reads or writes the real `~/.claude`.

use std::path::{Path, PathBuf};

use axle::accounts::Running;
use axle::install::Manifest;
use axle::statusline::{limits_path, run};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::macros::datetime;

const NOW: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);
const PID: u32 = 4242;

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-statusline-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(p.join(".axl").join("sessions")).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
    fn settings(&self) -> PathBuf {
        self.0.join(".claude").join("settings.json")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> Vec<u8> {
    std::fs::read("tests/fixtures/claude/statusline.json").unwrap()
}

#[test]
fn statusline_passes_original_output_through() {
    let home = Home::new();
    // The original reads the same stdin and prints bytes that are not text, then fails.
    let original = r#"wc -c | tr -d ' '; printf '\001\377 done'; exit 3"#;
    let input = fixture();
    let out = run(
        &input,
        Some(original),
        home.path(),
        Some(PID),
        &Running::default(),
        NOW,
    );
    let mut want = format!("{}\n", input.len()).into_bytes();
    want.extend_from_slice(b"\x01\xff done");
    assert_eq!(out.stdout, want);
    assert_eq!(out.code, 3);
    // No original: a minimal line of Axle's own (the model; no context in this payload).
    let out = run(
        &input,
        None,
        home.path(),
        Some(PID),
        &Running::default(),
        NOW,
    );
    assert_eq!(out.stdout, b"Opus");
    assert_eq!(out.code, 0);
}

#[test]
fn statusline_writes_limits_file() {
    let home = Home::new();
    std::fs::write(
        home.path().join(".claude.json"),
        r#"{"oauthAccount": {"accountUuid": "0000-synthetic-account", "emailAddress": "x"}}"#,
    )
    .unwrap();
    let out = run(
        &fixture(),
        Some("printf ok"),
        home.path(),
        Some(PID),
        &Running::default(),
        NOW,
    );
    assert_eq!(out.stdout, b"ok");
    let file = limits_path(home.path(), PID);
    let written: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        written,
        json!({
            "account_ref": axle::usage::limits::account_ref(Some("0000-synthetic-account")),
            "account_name": null,
            "source": "claude_statusline",
            "plan": null,
            "observed_at": "2026-12-01T12:00:00Z",
            "windows": [
                {"minutes": 300, "used_percent": 62.5, "resets_at": "2025-12-01T15:00:00Z"},
                {"minutes": 10080, "used_percent": 81.0, "resets_at": "2025-12-04T09:00:00Z"}
            ]
        })
    );
    // The account id and the email never reach the file.
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        !text.contains("synthetic") && !text.contains("email"),
        "{text}"
    );
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Without `~/.claude.json` the account is the default one.
    std::fs::remove_file(home.path().join(".claude.json")).unwrap();
    run(
        &fixture(),
        None,
        home.path(),
        Some(PID),
        &Running::default(),
        NOW,
    );
    let written: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(written["account_ref"], "default");
}

#[test]
fn statusline_limits_file_carries_account_name() {
    let home = Home::new();
    let file = limits_path(home.path(), PID);
    let written = |name: &str| -> Value {
        let account = Running::from_vars(axle::accounts::Harness::Claude, &|k| {
            (k == "AXL_ACCOUNT").then(|| name.to_string())
        });
        run(&fixture(), None, home.path(), Some(PID), &account, NOW);
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap()
    };
    // AXL_ACCOUNT=work: the name goes with the reading, for the UI.
    assert_eq!(written("work")["account_name"], "work");
    // The normal login, and a name the server would refuse, send none.
    assert!(written("default")["account_name"].is_null());
    assert!(written("me@example.com")["account_name"].is_null());
}

#[test]
fn statusline_without_rate_limits_writes_nothing() {
    let home = Home::new();
    // An API-key session: Claude Code sends no `rate_limits`.
    let mut v: Value = serde_json::from_slice(&fixture()).unwrap();
    v.as_object_mut().unwrap().remove("rate_limits");
    let input = serde_json::to_vec(&v).unwrap();
    let out = run(
        &input,
        Some("printf ok"),
        home.path(),
        Some(PID),
        &Running::default(),
        NOW,
    );
    assert_eq!(out.stdout, b"ok");
    assert!(!limits_path(home.path(), PID).exists());
    // Nor without a harness to name the file after, nor for input that is not JSON.
    run(
        &fixture(),
        None,
        home.path(),
        None,
        &Running::default(),
        NOW,
    );
    run(
        b"not json",
        None,
        home.path(),
        Some(PID),
        &Running::default(),
        NOW,
    );
    assert!(!limits_path(home.path(), PID).exists());
}

#[test]
fn statusline_fails_open() {
    let home = Home::new();
    // `~/.axl/sessions` is a file: the reading cannot be written.
    let sessions = home.path().join(".axl").join("sessions");
    std::fs::remove_dir_all(&sessions).unwrap();
    std::fs::write(&sessions, "x").unwrap();
    let out = run(
        &fixture(),
        Some("printf still-here"),
        home.path(),
        Some(PID),
        &Running::default(),
        NOW,
    );
    assert_eq!(out.stdout, b"still-here");
    assert_eq!(out.code, 0);
    // No `~/.axl` at all: nothing is created.
    let bare = std::env::temp_dir().join(format!("axl-statusline-bare-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&bare).unwrap();
    let out = run(
        &fixture(),
        Some("printf ok"),
        &bare,
        Some(PID),
        &Running::default(),
        NOW,
    );
    assert_eq!(out.stdout, b"ok");
    assert!(!bare.join(".axl").exists());
    std::fs::remove_dir_all(&bare).unwrap();
}

// ---------------------------------------------------------------- context

/// The fixture plus the `context_window` Claude Code sends.
fn with_context() -> Vec<u8> {
    let mut v: Value = serde_json::from_slice(&fixture()).unwrap();
    v["context_window"] = json!({
        "total_input_tokens": 15234, "total_output_tokens": 4521,
        "context_window_size": 1_000_000, "used_percentage": 42, "remaining_percentage": 58,
        "current_usage": {"input_tokens": 8500, "output_tokens": 1200,
                          "cache_creation_input_tokens": 5000, "cache_read_input_tokens": 2000}
    });
    serde_json::to_vec(&v).unwrap()
}

const SID: &str = "00000000-0000-4000-8000-000000000001";

fn ctx_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn statusline_writes_context_file() {
    let home = Home::new();
    let out = run(
        &with_context(),
        Some("printf ok"),
        home.path(),
        None,
        &Running::default(),
        NOW,
    );
    assert_eq!(out.stdout, b"ok");
    let path = axle::statusline::ctx_path(home.path(), SID).unwrap();
    let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        written,
        json!({"session_id": SID, "used_pct": 42.0, "total_tokens": 1_000_000,
               "at": NOW.unix_timestamp()})
    );
    assert_eq!(ctx_mode(&path), 0o600);
    // Without `~/.axl/sessions` nothing is written, and the line still prints.
    let bare = std::env::temp_dir().join(format!("axl-statusline-bare-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&bare).unwrap();
    let out = run(&with_context(), None, &bare, None, &Running::default(), NOW);
    assert_eq!(out.stdout, "Opus · ctx 42%".as_bytes());
    assert!(!bare.join(".axl").exists());
    std::fs::remove_dir_all(&bare).unwrap();
}

/// The `axl statusline -- <command>` binary, as Claude Code runs it: a temp HOME, the
/// payload on stdin.
#[test]
fn statusline_binary_passes_command_through() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let home = Home::new();
    let input = with_context();
    // The command reads the same stdin, prints bytes that are not text, then fails.
    let mut child = Command::new(env!("CARGO_BIN_EXE_axl"))
        .args([
            "statusline",
            "--",
            r#"wc -c | tr -d ' '; printf '\001\377 done'; exit 7"#,
        ])
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&input).unwrap();
    let out = child.wait_with_output().unwrap();
    let mut want = format!("{}\n", input.len()).into_bytes();
    want.extend_from_slice(b"\x01\xff done");
    assert_eq!(out.stdout, want, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(7));
    let path = axle::statusline::ctx_path(home.path(), SID).unwrap();
    let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(written["session_id"], SID);
    assert_eq!(written["used_pct"], 42.0);
    assert_eq!(ctx_mode(&path), 0o600);
}

// ---------------------------------------------------------------- install

const AXL: &str = "/opt/axl/bin/axl";

fn install(home: &Home) -> String {
    let mut out = Vec::new();
    axle::cli::statusline::install_statusline(home.path(), Path::new(AXL), false, NOW, &mut out)
        .unwrap();
    String::from_utf8(out).unwrap()
}

fn uninstall(home: &Home) -> String {
    let mut out = Vec::new();
    axle::cli::statusline::uninstall_statusline(home.path(), NOW, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn backups(home: &Home) -> Vec<String> {
    let mut b: Vec<String> = std::fs::read_dir(home.path().join(".claude"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".axl-backup-"))
        .collect();
    b.sort();
    b
}

#[test]
fn install_statusline_round_trip() {
    let home = Home::new();
    let before = "{\n  // mine\n  \"model\": \"opus\",\n  \"statusLine\": {\n    \"type\": \"command\",\n    \"command\": \"~/.claude/statusline.sh\",\n    \"padding\": 0,\n    \"refreshInterval\": 5\n  }\n}\n";
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    std::fs::write(home.settings(), before).unwrap();

    let said = install(&home);
    assert!(said.contains("Statusline reader: installed"), "{said}");
    let after = std::fs::read_to_string(home.settings()).unwrap();
    assert_eq!(
        after,
        "{\n  // mine\n  \"model\": \"opus\",\n  \"statusLine\": {\n    \"type\": \"command\",\n    \"command\": \"/opt/axl/bin/axl statusline\",\n    \"padding\": 0,\n    \"refreshInterval\": 5\n  }\n}\n"
    );
    assert_eq!(
        backups(&home),
        ["settings.json.axl-backup-20261201T120000Z"]
    );
    let manifest = Manifest::load(&axle::client::AxlDir::new(home.path())).unwrap();
    let entry = manifest.statusline.clone().expect("recorded");
    assert_eq!(entry.file, home.settings());
    assert_eq!(
        entry.original,
        Some(
            json!({"type": "command", "command": "~/.claude/statusline.sh", "padding": 0, "refreshInterval": 5})
        )
    );
    // What `axl statusline` runs as the user's own line.
    assert_eq!(
        axle::statusline::original_command(&manifest).as_deref(),
        Some("~/.claude/statusline.sh")
    );

    let said = uninstall(&home);
    assert!(said.contains("Statusline reader: removed"), "{said}");
    assert_eq!(std::fs::read_to_string(home.settings()).unwrap(), before);
    let manifest = Manifest::load(&axle::client::AxlDir::new(home.path())).unwrap();
    assert!(manifest.statusline.is_none());
}

#[test]
fn install_statusline_without_one_before() {
    let home = Home::new();
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    std::fs::write(home.settings(), "{\n  \"model\": \"opus\"\n}\n").unwrap();
    install(&home);
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(home.settings()).unwrap()).unwrap();
    assert_eq!(
        v["statusLine"],
        json!({"type": "command", "command": "/opt/axl/bin/axl statusline"})
    );
    let manifest = Manifest::load(&axle::client::AxlDir::new(home.path())).unwrap();
    assert_eq!(axle::statusline::original_command(&manifest), None);
    uninstall(&home);
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(home.settings()).unwrap()).unwrap();
    assert!(v.get("statusLine").is_none(), "{v}");
    assert_eq!(v["model"], "opus");
}

#[test]
fn install_statusline_is_idempotent() {
    let home = Home::new();
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    std::fs::write(
        home.settings(),
        r#"{"statusLine": {"type": "command", "command": "mine"}}"#,
    )
    .unwrap();
    install(&home);
    let once = std::fs::read_to_string(home.settings()).unwrap();
    let said = install(&home);
    assert!(said.contains("already installed"), "{said}");
    assert_eq!(std::fs::read_to_string(home.settings()).unwrap(), once);
    // The first record, holding the user's own line, is kept.
    let manifest = Manifest::load(&axle::client::AxlDir::new(home.path())).unwrap();
    assert_eq!(
        axle::statusline::original_command(&manifest).as_deref(),
        Some("mine")
    );
    // A line changed by hand since is left alone on uninstall.
    std::fs::write(
        home.settings(),
        r#"{"statusLine": {"type": "command", "command": "theirs-now"}}"#,
    )
    .unwrap();
    let said = uninstall(&home);
    assert!(said.contains("changed since"), "{said}");
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(home.settings()).unwrap()).unwrap();
    assert_eq!(v["statusLine"]["command"], "theirs-now");
}

#[test]
fn install_statusline_dry_run_writes_nothing() {
    let home = Home::new();
    let mut out = Vec::new();
    axle::cli::statusline::install_statusline(home.path(), Path::new(AXL), true, NOW, &mut out)
        .unwrap();
    let said = String::from_utf8(out).unwrap();
    assert!(said.contains("axl statusline"), "{said}");
    assert!(said.contains("dry run"), "{said}");
    assert!(!home.settings().exists());
    assert!(
        !home
            .path()
            .join(".axl")
            .join("install-manifest.json")
            .exists()
    );
}

#[test]
fn reinstall_records_a_statusline_changed_since() {
    let home = Home::new();
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    std::fs::write(
        home.settings(),
        r#"{"statusLine": {"type": "command", "command": "first"}}"#,
    )
    .unwrap();
    install(&home);
    // The user puts in another statusline by hand, then installs the reader again.
    std::fs::write(
        home.settings(),
        r#"{"statusLine": {"type": "command", "command": "second"}}"#,
    )
    .unwrap();
    let said = install(&home);
    assert!(said.contains("Statusline reader: installed"), "{said}");
    let manifest = Manifest::load(&axle::client::AxlDir::new(home.path())).unwrap();
    // The wrapper runs, and uninstall restores, the line it just replaced.
    assert_eq!(
        axle::statusline::original_command(&manifest).as_deref(),
        Some("second")
    );
    uninstall(&home);
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(home.settings()).unwrap()).unwrap();
    assert_eq!(v["statusLine"]["command"], "second");
}

#[test]
fn named_account_reading_uses_its_own_account_ref() {
    use axle::statusline::reading;
    let home = Home::new();
    std::fs::write(
        home.path().join(".claude.json"),
        r#"{"oauthAccount": {"accountUuid": "0000-synthetic-account"}}"#,
    )
    .unwrap();
    let on = |name: Option<&str>, dir: Option<PathBuf>| Running {
        name: name.map(str::to_string),
        config_dir: dir,
    };
    let ref_of = |r: &Running| {
        reading(&fixture(), home.path(), r, NOW)
            .unwrap()
            .account_ref
    };

    // No accounts: the ref is the hashed account id, as before.
    let unchanged = axle::usage::limits::account_ref(Some("0000-synthetic-account"));
    assert_eq!(ref_of(&on(None, None)), unchanged);
    // CLAUDE_CONFIG_DIR is honoured: its `.claude.json`, not `~/.claude.json`.
    let dir = home.path().join("elsewhere");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(".claude.json"),
        r#"{"oauthAccount": {"accountUuid": "1111-other-account"}}"#,
    )
    .unwrap();
    assert_eq!(
        ref_of(&on(None, Some(dir))),
        axle::usage::limits::account_ref(Some("1111-other-account"))
    );

    // With named accounts every account, the normal login too, has a ref of its own.
    for name in ["work", "personal"] {
        std::fs::create_dir_all(home.path().join(".axl/accounts/claude").join(name)).unwrap();
    }
    let accounts_dir = |n: &str| Some(home.path().join(".axl/accounts/claude").join(n));
    let refs = [
        ref_of(&on(None, None)),
        ref_of(&on(Some("work"), accounts_dir("work"))),
        ref_of(&on(Some("personal"), accounts_dir("personal"))),
    ];
    for r in &refs {
        assert!(axle::usage::limits::valid_account_ref(r), "{r}");
        assert_ne!(r, "default");
    }
    assert_ne!(refs[0], refs[1]);
    assert_ne!(refs[1], refs[2]);
    assert_ne!(refs[0], refs[2]);
}
