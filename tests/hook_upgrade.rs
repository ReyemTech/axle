//! SessionStart's upgrade notices, through the real binary with temp HOMEs and local stubs:
//! the refresh after a binary upgrade, "outdated" against the server and the latest release,
//! once per session, and fail-open within the hook's budget.

use crate::common;

use std::future::IntoFuture;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axle::client::{AxlDir, ClientConfig, save_config, write_token};
use axle::domain::SessionId;
use axle::install::Manifest;
use axle::version::VERSION;
use serde_json::{Value, json};

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-hook-up-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p.canonicalize().unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const OUTDATED: &str =
    "Ask the user whether to upgrade; only if they say yes, run `axl upgrade --yes`";

/// `axl hook session-start` with `stdin`, a temp HOME and `envs` (the rest cleared): the
/// injected context, and how long it took.
fn session_start(home: &Path, stdin: &str, envs: &[(&str, &str)]) -> (String, Duration) {
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_axl"))
        .args(["hook", "session-start"])
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("AXL_RELEASES_URL", "off")
        .envs(envs.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let took = started.elapsed();
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: {} / {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let ctx = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        ctx.contains("## Axle") || ctx.contains("Axle rules"),
        "rules kept: {ctx}"
    );
    (ctx, took)
}

/// A server that answers `/healthz` with `version` and everything else 404.
async fn server(version: &'static str) -> String {
    let app = axum::Router::new()
        .route(
            "/healthz",
            axum::routing::get(move || async move {
                axum::response::Response::builder()
                    .header("x-axl-server-version", version)
                    .header("x-axl-min-client", "0.0.1")
                    .body(axum::body::Body::from("ok"))
                    .unwrap()
            }),
        )
        .fallback(|| async { (axum::http::StatusCode::NOT_FOUND, "") });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

/// A releases stub redirecting to tag `v<tag>`; `hang` never answers.
async fn releases(tag: &'static str, hang: bool) -> String {
    let app = axum::Router::new().fallback(move || async move {
        if hang {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        axum::response::Response::builder()
            .status(302)
            .header(
                "location",
                format!("https://github.com/ReyemTech/axle/releases/tag/v{tag}"),
            )
            .body(axum::body::Body::empty())
            .unwrap()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/releases/latest", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, app).into_future());
    url
}

/// The bridge's session file for this test process (the hook's parent), on `server`.
fn write_session(home: &Path, server: &str) {
    let path = axle::bridge::session_file::path(home, std::process::id());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        json!({
            "session_id": SessionId::new(),
            "project_key": "github.com/acme/x",
            "server_url": server,
            "harness": "claude-code",
        })
        .to_string(),
    )
    .unwrap();
    write_token(&AxlDir::new(home), "axl_not-a-real-token").unwrap();
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_newer_release_is_noticed_on_a_fresh_start_and_cached() {
    let home = TempHome::new();
    let url = releases("999.2.0", false).await;
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || {
        session_start(&h, r#"{"source":"startup"}"#, &[("AXL_RELEASES_URL", &url)])
    })
    .await;
    assert!(
        ctx.contains(&format!("axl {VERSION} is older than 999.2.0")),
        "{ctx}"
    );
    assert!(ctx.contains(OUTDATED), "{ctx}");
    assert!(ctx.contains("restart this session"), "{ctx}");
    // Cached: with the network off, a fresh start still knows.
    let cache = axle::latest_release::read_cache(home.path()).unwrap();
    assert_eq!(cache.latest.as_deref(), Some("999.2.0"));
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || {
        session_start(
            &h,
            "{}",
            &[("AXL_RELEASES_URL", "http://127.0.0.1:9/latest")],
        )
    })
    .await;
    assert!(ctx.contains("999.2.0"), "cache hit: {ctx}");
    // Without a session file, a resume or compaction does not repeat it.
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || session_start(&h, r#"{"source":"compact"}"#, &[])).await;
    assert!(!ctx.contains(OUTDATED), "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_newer_server_is_noticed_once_per_session() {
    let home = TempHome::new();
    let srv = server("999.3.0").await;
    write_session(home.path(), &srv);
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || session_start(&h, "{}", &[])).await;
    assert!(
        ctx.contains(&format!("axl {VERSION} is older than 999.3.0")),
        "{ctx}"
    );
    assert_eq!(ctx.matches(OUTDATED).count(), 1, "{ctx}");
    // The same session again (a resume, a compaction, a second start): not repeated.
    for stdin in ["{}", r#"{"source":"compact"}"#] {
        let h = home.path().to_path_buf();
        let (ctx, _) = blocking(move || session_start(&h, stdin, &[])).await;
        assert!(!ctx.contains(OUTDATED), "{stdin}: {ctx}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_or_older_versions_say_nothing() {
    let home = TempHome::new();
    let srv = server(VERSION).await;
    write_session(home.path(), &srv);
    let url = releases("0.0.1", false).await;
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || session_start(&h, "{}", &[("AXL_RELEASES_URL", &url)])).await;
    assert!(!ctx.contains("is older than"), "{ctx}");
    assert!(!ctx.contains("Axle updated its hooks"), "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_or_hanging_checks_fail_open_inside_the_budget() {
    let home = TempHome::new();
    let hang = releases("999.0.0", true).await;
    for url in ["http://127.0.0.1:9/latest".to_string(), hang] {
        let _ = std::fs::remove_file(axle::latest_release::cache_path(home.path()));
        let h = home.path().to_path_buf();
        let (ctx, took) =
            blocking(move || session_start(&h, "{}", &[("AXL_RELEASES_URL", &url)])).await;
        assert!(!ctx.contains("is older than"), "{ctx}");
        assert!(took < Duration::from_secs(4), "{took:?}");
    }
}

/// Installs Codex with a copy of the binary at `~/old/axl`, so its config names that path.
fn install_codex_with_old_binary(home: &Path) -> PathBuf {
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    let dir = AxlDir::new(home);
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some("http://127.0.0.1:9".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, "axl_not-a-real-token").unwrap();
    let old = home.join("old").join("axl");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    if std::fs::hard_link(env!("CARGO_BIN_EXE_axl"), &old).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_axl"), &old).unwrap();
    }
    let out = Command::new(&old)
        .args(["install", "--harness", "codex"])
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    old
}

/// Sets the manifest's `installed_by` (`None`: removes it, as a pre-stamp axl wrote it).
fn stamp(home: &Path, by: Option<&str>) {
    let path = AxlDir::new(home).manifest_path();
    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    match by {
        Some(b) => v["installed_by"] = json!(b),
        None => {
            v.as_object_mut().unwrap().remove("installed_by");
        }
    }
    std::fs::write(&path, v.to_string()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upgrade_underneath_refreshes_the_hooks_and_says_so() {
    let home = TempHome::new();
    let old = install_codex_with_old_binary(home.path());
    let config = home.path().join(".codex/config.toml");
    // Homebrew replaced the binary: the manifest is from an older axl, the configs name the
    // old path, and this hook runs as the new binary.
    stamp(home.path(), Some("0.0.1"));
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || session_start(&h, "{}", &[])).await;
    assert!(
        ctx.contains(&format!(
            "Axle updated its hooks after an upgrade to v{VERSION}; ask the user to restart this session."
        )),
        "{ctx}"
    );
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains(env!("CARGO_BIN_EXE_axl")), "{text}");
    assert!(!text.contains(&*old.to_string_lossy()), "{text}");
    let m = Manifest::load(&AxlDir::new(home.path())).unwrap();
    assert_eq!(m.installed_by.as_deref(), Some(VERSION));
    // Done once: the next start finds the stamp current.
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || session_start(&h, "{}", &[])).await;
    assert!(!ctx.contains("Axle updated its hooks"), "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manifest_without_a_stamp_is_refreshed_but_a_newer_one_is_not() {
    let home = TempHome::new();
    let old = install_codex_with_old_binary(home.path());
    let config = home.path().join(".codex/config.toml");
    // Written by a newer axl: an older hook never rewrites it backwards.
    stamp(home.path(), Some("999.0.0"));
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || session_start(&h, "{}", &[])).await;
    assert!(!ctx.contains("Axle updated its hooks"), "{ctx}");
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains(&*old.to_string_lossy())
    );
    // From before `installed_by`: refreshed.
    stamp(home.path(), None);
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || session_start(&h, "{}", &[])).await;
    assert!(ctx.contains("Axle updated its hooks"), "{ctx}");
}

/// A slow `codex` on PATH (its `--version` takes 10 s) must not hold the hook: the refresh
/// keeps the delegation hooks the config has and never runs `codex`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_refresh_never_waits_for_a_slow_codex() {
    let home = TempHome::new();
    install_codex_with_old_binary(home.path());
    stamp(home.path(), Some("0.0.1"));
    let fake = home.path().join("fakebin");
    common::fake_bin::fake_bin(
        &fake,
        "codex",
        "#!/bin/sh\ntouch \"$(dirname \"$0\")/codex-ran\"\nsleep 10\necho 'codex-cli 99.0.0'\n",
    );
    let path = format!("{}:/usr/bin:/bin", fake.display());
    let h = home.path().to_path_buf();
    let (ctx, took) = blocking(move || session_start(&h, "{}", &[("PATH", &path)])).await;
    assert!(ctx.contains("Axle updated its hooks"), "{ctx}");
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert!(!fake.join("codex-ran").exists(), "the hook ran codex");
    let config = std::fs::read_to_string(home.path().join(".codex/config.toml")).unwrap();
    assert!(config.contains(env!("CARGO_BIN_EXE_axl")), "{config}");
    assert!(
        !config.contains("[[hooks.SubagentStart]]"),
        "kept the installed (no delegation) choice: {config}"
    );
}

/// The session file of this test process with `fleet_run`, as a fleet run's bridge writes it.
fn write_fleet_session(home: &Path, server: &str, fleet_run: &str) {
    let path = axle::bridge::session_file::path(home, std::process::id());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        json!({
            "session_id": SessionId::new(),
            "project_key": "github.com/acme/x",
            "server_url": server,
            "harness": "claude-code",
            "fleet_run": fleet_run,
        })
        .to_string(),
    )
    .unwrap();
}

/// A fleet run's hook (`AXL_FLEET_RUN`) never takes an ancestor session's file, whose server
/// and token are another session's (the harness spike sent a run token to the wrong server
/// that way); it takes only its own run's, and its server from `AXL_SERVER_URL`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fleet_run_hook_uses_only_its_own_run_session_on_the_run_server() {
    let home = TempHome::new();
    let newer = server("999.4.0").await;
    let notice = format!("axl {VERSION} is older than 999.4.0");
    // An interactive session's file (no fleet run) on a newer server: not this run's.
    write_session(home.path(), &newer);
    let h = home.path().to_path_buf();
    let fleet = [
        ("AXL_FLEET_RUN", "0193a1b2-run"),
        ("AXL_SERVER_URL", "http://127.0.0.1:9"),
        ("AXL_TOKEN", "axl_run_token"),
    ];
    let (ctx, _) = blocking(move || session_start(&h, "{}", &fleet)).await;
    assert!(
        !ctx.contains(&notice),
        "the ancestor's server was asked: {ctx}"
    );
    // Another run's file: not this one's either.
    write_fleet_session(home.path(), &newer, "another-run");
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || session_start(&h, "{}", &fleet)).await;
    assert!(!ctx.contains(&notice), "{ctx}");
    // Its own run's file: the server is AXL_SERVER_URL, whatever the file says.
    write_fleet_session(home.path(), "http://127.0.0.1:9", "0193a1b2-run");
    let h = home.path().to_path_buf();
    let url = newer.clone();
    let (ctx, _) = blocking(move || {
        session_start(
            &h,
            "{}",
            &[
                ("AXL_FLEET_RUN", "0193a1b2-run"),
                ("AXL_SERVER_URL", &url),
                ("AXL_TOKEN", "axl_run_token"),
            ],
        )
    })
    .await;
    assert!(ctx.contains(&notice), "{ctx}");
}

/// A fleet run's hook never runs the `install --refresh` self-upgrade: it may be another
/// `axl` than the one that installed the machine's harness configs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fleet_run_hook_never_refreshes_the_installed_configs() {
    let home = TempHome::new();
    let old = install_codex_with_old_binary(home.path());
    let config = home.path().join(".codex/config.toml");
    stamp(home.path(), Some("0.0.1"));
    let h = home.path().to_path_buf();
    let (ctx, _) = blocking(move || {
        session_start(
            &h,
            "{}",
            &[
                ("AXL_FLEET_RUN", "0193a1b2-run"),
                ("AXL_SERVER_URL", "http://127.0.0.1:9"),
            ],
        )
    })
    .await;
    assert!(!ctx.contains("Axle updated its hooks"), "{ctx}");
    let text = std::fs::read_to_string(&config).unwrap();
    assert!(text.contains(&*old.to_string_lossy()), "{text}");
    let m = Manifest::load(&AxlDir::new(home.path())).unwrap();
    assert_eq!(m.installed_by.as_deref(), Some("0.0.1"));
}
