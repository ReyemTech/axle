//! `axl install --refresh`: re-applies the config to the harnesses the manifest records, and
//! nothing else. Temp HOMEs only; the service factory and the prompt panic if touched, so a
//! refresh that tried to log in, set up local mode or ask would fail the test.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use axle::cli::install::{RESTART_PREFIX, RefreshReport, refresh};
use axle::cli::{InstallArgs, InstallEnv, LoginHooks, Outcome, Prompt, install};
use axle::client::{AxlDir, ClientConfig, save_config, write_token};
use axle::daemon::{NoServiceManager, ServiceControl};
use axle::install::{Harness, Manifest};
use axle::version::VERSION;
use time::macros::datetime;

struct TempHome(PathBuf);

impl TempHome {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-refresh-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p.canonicalize().unwrap())
    }
    fn path(&self) -> &Path {
        &self.0
    }
    /// A stand-in `axl` file at `rel`, for `current_exe` (never executed).
    fn exe(&self, rel: &str) -> PathBuf {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct NoPrompt;

impl Prompt for NoPrompt {
    fn choose(&self, question: &str, _: &[&str]) -> io::Result<usize> {
        panic!("refresh must never ask: {question}")
    }
    fn ask(&self, question: &str) -> io::Result<String> {
        panic!("refresh must never ask: {question}")
    }
}

fn no_service() -> Result<Box<dyn ServiceControl>, NoServiceManager> {
    panic!("refresh must never touch the background service")
}

fn hooks() -> LoginHooks {
    LoginHooks {
        open: Box::new(|url| panic!("refresh must never log in ({url})")),
        interval: None,
    }
}

/// Runs `refresh` as `exe`, on an interactive terminal (which it must ignore).
fn run_refresh(home: &TempHome, exe: PathBuf, dry_run: bool) -> (RefreshReport, String) {
    let mut out = Vec::new();
    let report = {
        let mut env = InstallEnv {
            home: home.path().to_path_buf(),
            path_env: Some(OsString::new()),
            current_exe: exe,
            interactive: true,
            prompt: &NoPrompt,
            out: &mut out,
            service: &no_service,
            reviewer_service: None,
            login_hooks: hooks(),
            now: datetime!(2026-12-05 10:00:00 UTC),
        };
        refresh(&mut env, dry_run).unwrap()
    };
    (report, String::from_utf8(out).unwrap())
}

/// Every file under `root`: relative path -> bytes (directories map to nothing).
fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            let meta = std::fs::symlink_metadata(&p).unwrap();
            if meta.is_dir() {
                out.insert(rel, Vec::new());
                walk(root, &p, out);
            } else if meta.file_type().is_symlink() {
                let t = std::fs::read_link(&p).unwrap();
                out.insert(rel, t.as_os_str().as_encoded_bytes().to_vec());
            } else {
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Installs Codex for `exe` the normal way, against a configured (unreachable) server, so
/// the manifest records it.
async fn install_codex(home: &TempHome, exe: PathBuf) {
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    std::fs::write(home.path().join(".codex/config.toml"), "model = \"o3\"\n").unwrap();
    let dir = AxlDir::new(home.path());
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some("http://127.0.0.1:9".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, "axl_not-a-real-token").unwrap();
    let mut out = Vec::new();
    let mut env = InstallEnv {
        home: home.path().to_path_buf(),
        path_env: Some(OsString::new()),
        current_exe: exe,
        interactive: false,
        prompt: &NoPrompt,
        out: &mut out,
        service: &no_service,
        reviewer_service: None,
        login_hooks: hooks(),
        now: datetime!(2026-12-05 09:00:00 UTC),
    };
    let report = install(
        &mut env,
        InstallArgs {
            server: None,
            code: None,
            harness: vec![Harness::Codex],
            local: false,
            dry_run: false,
            yes: true,
            force: false,
            port: None,
            host: None,
            codex_remote_control: false,
            codex_launcher: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(report.exit_code(), ExitCode::SUCCESS);
}

#[test]
fn without_a_manifest_it_does_nothing() {
    let home = TempHome::new();
    // A harness is on this machine, but install never set it up: refresh leaves it alone.
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    let before = snapshot(home.path());
    let exe = home.path().join("bin/axl");
    let (report, out) = run_refresh(&home, exe, false);
    assert!(report.rows.is_none());
    assert!(report.changed().is_empty());
    assert_eq!(report.exit_code(), ExitCode::SUCCESS);
    assert!(out.contains("Nothing installed"), "{out}");
    assert!(!out.contains(RESTART_PREFIX), "{out}");
    assert_eq!(snapshot(home.path()), before, "wrote something: {out}");
}

#[tokio::test]
async fn refresh_reapplies_recorded_harnesses_and_is_idempotent() {
    let home = TempHome::new();
    let old = home.exe("old/axl");
    install_codex(&home, old.clone()).await;
    // Claude Code appears after install: detected, but not recorded, so never touched.
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    let codex_config = home.path().join(".codex/config.toml");
    assert!(
        std::fs::read_to_string(&codex_config)
            .unwrap()
            .contains(&*old.to_string_lossy())
    );

    // The upgraded axl lives elsewhere: refresh points Codex at it.
    let new = home.exe("new/axl");
    let (report, out) = run_refresh(&home, new.clone(), false);
    assert_eq!(report.changed(), vec![Harness::Codex], "{out}");
    let rows = report.rows.as_ref().unwrap();
    assert_eq!(rows.len(), 1, "only recorded harnesses: {rows:?}");
    assert_eq!(rows[0].outcome, Outcome::Configured);
    assert!(out.contains(&format!("{RESTART_PREFIX}Codex")), "{out}");
    let config = std::fs::read_to_string(&codex_config).unwrap();
    assert!(config.contains(&*new.to_string_lossy()), "{config}");
    assert!(!config.contains(&*old.to_string_lossy()), "{config}");
    assert!(config.contains("model = \"o3\""), "kept the user's setting");
    assert!(
        snapshot(&home.path().join(".claude")).is_empty(),
        "touched an unrecorded harness"
    );
    let manifest = Manifest::load(&AxlDir::new(home.path())).unwrap();
    assert_eq!(manifest.installed_by.as_deref(), Some(VERSION));

    // A second run changes nothing and says so.
    let before = snapshot(home.path());
    let (again, out) = run_refresh(&home, new, false);
    assert!(again.changed().is_empty(), "{out}");
    assert!(out.contains("no harness config changed"), "{out}");
    assert!(!out.contains(RESTART_PREFIX), "{out}");
    assert_eq!(snapshot(home.path()), before);
}

#[tokio::test]
async fn dry_run_writes_nothing() {
    let home = TempHome::new();
    install_codex(&home, home.exe("old/axl")).await;
    let before = snapshot(home.path());
    let (report, out) = run_refresh(&home, home.exe("new/axl"), true);
    assert_eq!(report.changed(), vec![Harness::Codex]);
    assert!(out.contains("Would update: Codex"), "{out}");
    assert!(!out.contains(RESTART_PREFIX), "{out}");
    // Only the new stand-in exe was added.
    let mut after = snapshot(home.path());
    after.retain(|k, _| !k.starts_with("new"));
    assert_eq!(after, before);
}

#[tokio::test]
async fn a_manifest_from_before_installed_by_loads_and_gets_stamped() {
    let home = TempHome::new();
    let exe = home.exe("bin/axl");
    install_codex(&home, exe.clone()).await;
    let dir = AxlDir::new(home.path());
    // Strip the stamp, as an older axl wrote it.
    let mut json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.manifest_path()).unwrap()).unwrap();
    assert_eq!(json["installed_by"], VERSION);
    json.as_object_mut().unwrap().remove("installed_by");
    std::fs::write(dir.manifest_path(), json.to_string()).unwrap();
    let old = Manifest::load(&dir).unwrap();
    assert_eq!(old.installed_by, None);
    assert_eq!(old.harnesses(), vec![Harness::Codex]);

    // Nothing in the configs changes, but the stamp is written.
    let (report, out) = run_refresh(&home, exe, false);
    assert!(report.changed().is_empty(), "{out}");
    let stamped = Manifest::load(&dir).unwrap();
    assert_eq!(stamped.installed_by.as_deref(), Some(VERSION));
    assert_eq!(stamped.entries, old.entries);
}

/// The real binary, with no config, no token and no manifest: exits 0 having written nothing
/// (in particular no `~/.axl`, no token, no launchd or systemd unit: no local mode).
#[test]
fn the_binary_never_enters_local_mode() {
    let home = TempHome::new();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    let before = snapshot(home.path());
    let out = Command::new(env!("CARGO_BIN_EXE_axl"))
        .args(["install", "--refresh"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("Nothing installed"), "{stdout}");
    assert_eq!(snapshot(home.path()), before, "{stdout}\n{stderr}");
}

#[test]
fn refresh_conflicts_with_server_options() {
    let home = TempHome::new();
    for extra in [
        &["--local"][..],
        &["--server", "http://127.0.0.1:9"][..],
        &["--harness", "codex"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_axl"))
            .args(["install", "--refresh"])
            .args(extra)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .output()
            .unwrap();
        assert!(!out.status.success(), "{extra:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("cannot be used with"),
            "{extra:?}"
        );
    }
    assert!(snapshot(home.path()).is_empty());
}

/// Runs the real binary at `exe` with a temp `HOME`, a configured (unreachable) server and
/// token already in place, and `envs`.
fn axl_at(exe: &Path, home: &TempHome, args: &[&str], envs: &[(&str, PathBuf)]) -> String {
    let out = Command::new(exe)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .envs(envs.iter().map(|(k, v)| (*k, v.as_os_str())))
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{args:?}: {stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

/// Copilot and DeepSeek take their directory from `$COPILOT_HOME` / `$DSH_HOME`. A refresh
/// from a shell where those differ (here: unset) still updates the directories install
/// wrote to, and creates nothing at the defaults.
#[test]
fn refresh_uses_the_recorded_dirs_not_the_current_env() {
    let home = TempHome::new();
    let dir = AxlDir::new(home.path());
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some("http://127.0.0.1:9".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, "axl_not-a-real-token").unwrap();
    let copilot = home.path().join("custom-copilot");
    let dsh = home.path().join("custom-dsh");
    std::fs::create_dir_all(&copilot).unwrap();
    std::fs::create_dir_all(&dsh).unwrap();
    // Install with an "old" axl at another path, under the custom directories.
    let old = home.path().join("old").join("axl");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    if std::fs::hard_link(env!("CARGO_BIN_EXE_axl"), &old).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_axl"), &old).unwrap();
    }
    let custom = [("COPILOT_HOME", copilot.clone()), ("DSH_HOME", dsh.clone())];
    axl_at(
        &old,
        &home,
        &["install", "--harness", "copilot", "--harness", "deepseek"],
        &custom,
    );
    let copilot_mcp = copilot.join("mcp-config.json");
    let dsh_patch = dsh.join("cordis.patch.yml");
    for f in [&copilot_mcp, &dsh_patch] {
        let text = std::fs::read_to_string(f).unwrap();
        assert!(
            text.contains(&*old.to_string_lossy()),
            "{}: {text}",
            f.display()
        );
    }

    // Refresh from the new binary, with neither variable set.
    let new = PathBuf::from(env!("CARGO_BIN_EXE_axl"));
    let out = axl_at(&new, &home, &["install", "--refresh"], &[]);
    assert!(
        out.contains(&format!("{RESTART_PREFIX}Copilot CLI, DeepSeek")),
        "{out}"
    );
    for f in [&copilot_mcp, &dsh_patch] {
        let text = std::fs::read_to_string(f).unwrap();
        assert!(
            text.contains(&*new.to_string_lossy()),
            "{}: {text}",
            f.display()
        );
        assert!(
            !text.contains(&*old.to_string_lossy()),
            "{}: {text}",
            f.display()
        );
    }
    assert!(!home.path().join(".copilot").exists(), "{out}");
    assert!(!home.path().join(".dsh").exists(), "{out}");

    // A different value at refresh time is ignored the same way.
    let elsewhere = home.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let out = axl_at(
        &new,
        &home,
        &["install", "--refresh"],
        &[
            ("COPILOT_HOME", elsewhere.clone()),
            ("DSH_HOME", elsewhere.clone()),
        ],
    );
    assert!(out.contains("no harness config changed"), "{out}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0, "{out}");
}

/// Installs under two `$COPILOT_HOME` (and `$DSH_HOME`) values leave two recorded
/// directories each; a refresh updates all of them, not just the first.
#[test]
fn refresh_updates_every_recorded_dir() {
    let home = TempHome::new();
    let dir = AxlDir::new(home.path());
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some("http://127.0.0.1:9".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, "axl_not-a-real-token").unwrap();
    let old = home.path().join("old").join("axl");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    if std::fs::hard_link(env!("CARGO_BIN_EXE_axl"), &old).is_err() {
        std::fs::copy(env!("CARGO_BIN_EXE_axl"), &old).unwrap();
    }
    let mut files = Vec::new();
    for n in ["one", "two"] {
        let copilot = home.path().join(format!("copilot-{n}"));
        let dsh = home.path().join(format!("dsh-{n}"));
        std::fs::create_dir_all(&copilot).unwrap();
        std::fs::create_dir_all(&dsh).unwrap();
        axl_at(
            &old,
            &home,
            &["install", "--harness", "copilot", "--harness", "deepseek"],
            &[("COPILOT_HOME", copilot.clone()), ("DSH_HOME", dsh.clone())],
        );
        files.push(copilot.join("mcp-config.json"));
        files.push(dsh.join("cordis.patch.yml"));
    }
    let new = PathBuf::from(env!("CARGO_BIN_EXE_axl"));
    let out = axl_at(&new, &home, &["install", "--refresh"], &[]);
    assert!(
        out.contains(&format!("{RESTART_PREFIX}Copilot CLI, DeepSeek")),
        "{out}"
    );
    for f in &files {
        let text = std::fs::read_to_string(f).unwrap();
        assert!(
            text.contains(&*new.to_string_lossy()),
            "{}: {text}",
            f.display()
        );
        assert!(
            !text.contains(&*old.to_string_lossy()),
            "{}: {text}",
            f.display()
        );
    }
    let out = axl_at(&new, &home, &["install", "--refresh"], &[]);
    assert!(out.contains("no harness config changed"), "{out}");
}

/// `install --harness copilot` from another axl, with `$COPILOT_HOME` moved since the last
/// install: Copilot goes into the new directory and the one installed before names the new
/// axl too, so the manifest's one `axl` is true of every config.
#[test]
fn a_harness_install_from_another_axl_repoints_its_recorded_dirs() {
    let home = TempHome::new();
    let dir = AxlDir::new(home.path());
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some("http://127.0.0.1:9".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, "axl_not-a-real-token").unwrap();
    let first = home.path().join("first-copilot");
    let second = home.path().join("second-copilot");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let old = home.path().join("old").join("axl");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_axl"), &old).unwrap();
    let harness = ["install", "--harness", "copilot"];
    axl_at(&old, &home, &harness, &[("COPILOT_HOME", first.clone())]);
    let new = PathBuf::from(env!("CARGO_BIN_EXE_axl"));
    axl_at(&new, &home, &harness, &[("COPILOT_HOME", second.clone())]);
    for d in [&first, &second] {
        let text = std::fs::read_to_string(d.join("mcp-config.json")).unwrap();
        assert!(
            text.contains(&*new.to_string_lossy()),
            "{}: {text}",
            d.display()
        );
        assert!(
            !text.contains(&*old.to_string_lossy()),
            "{}: {text}",
            d.display()
        );
    }
    let m = Manifest::load(&dir).unwrap();
    assert_eq!(m.axl.as_deref(), Some(new.as_path()));
}

/// Hermes installed under a custom `$HERMES_HOME`, then another axl installs only Claude
/// Code without that variable: Hermes is repointed in the recorded directory, and
/// `~/.hermes` is left as it was.
#[test]
fn a_partial_install_from_another_axl_repoints_hermes_in_its_recorded_dir() {
    let home = TempHome::new();
    let dir = AxlDir::new(home.path());
    save_config(
        &dir,
        &ClientConfig {
            server_url: Some("http://127.0.0.1:9".into()),
            ..ClientConfig::default()
        },
    )
    .unwrap();
    write_token(&dir, "axl_not-a-real-token").unwrap();
    let custom = home.path().join("custom-hermes");
    let default = home.path().join(".hermes");
    std::fs::create_dir_all(&custom).unwrap();
    std::fs::create_dir_all(&default).unwrap();
    std::fs::create_dir_all(home.path().join(".claude")).unwrap();
    let old = home.path().join("old").join("axl");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_axl"), &old).unwrap();
    axl_at(
        &old,
        &home,
        &["install", "--harness", "hermes"],
        &[("HERMES_HOME", custom.clone())],
    );
    let new = PathBuf::from(env!("CARGO_BIN_EXE_axl"));
    axl_at(&new, &home, &["install", "--harness", "claude-code"], &[]);
    let text = std::fs::read_to_string(custom.join("config.yaml")).unwrap();
    assert!(text.contains(&*new.to_string_lossy()), "{text}");
    assert!(!text.contains(&*old.to_string_lossy()), "{text}");
    assert!(snapshot(&default).is_empty(), "{:?}", snapshot(&default));
}
