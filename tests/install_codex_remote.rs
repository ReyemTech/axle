//! `axl install`'s Codex remote-control step: it turns on the daemon's remote control only
//! with `--codex-remote-control` or a yes on a terminal, records it in the manifest, and
//! `axl uninstall` turns it off again. A fake `codex` logs every call.

use crate::common;

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use axle::install::codex::{
    Consent, REMOTE_CONTROL_KEY, REMOTE_CONTROL_QUESTION, RemoteControl, remote_control_step,
    undo_remote_control,
};
use axle::install::{EntryKind, Harness, Manifest};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).unwrap();
        let suffix: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("axl-codex-rc-{suffix}"));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One `codex` body for every test: per-test state lives next to the link (`$0`), so the
/// script is written once per process (see `common::fake_bin`). `state` says whether the
/// daemon runs, every call is logged to `calls`, and the enable and disable commands flip
/// `.codex/app-server-daemon/settings.json`.
const FAKE_CODEX: &str = r#"#!/bin/sh
dir=$(dirname "$0")
file="$dir/.codex/app-server-daemon/settings.json"
echo "$*" >> "$dir/calls"
case "$*" in
'app-server daemon version') printf '{"status":"%s"}\n' "$(cat "$dir/state")" ;;
'app-server daemon enable-remote-control') echo '{"remoteControlEnabled": true}' > "$file" ;;
'app-server daemon disable-remote-control') echo '{"remoteControlEnabled": false}' > "$file" ;;
*) exit 2 ;;
esac
"#;

/// A fake `codex` whose daemon runs (or not) with remote control as its `settings.json`
/// says; the enable and disable commands flip that file. Returns `(bin, codex_home)`.
fn fake(dir: &Path, running: bool, enabled: bool) -> (PathBuf, PathBuf) {
    let codex_home = dir.join(".codex");
    let settings = codex_home.join("app-server-daemon");
    std::fs::create_dir_all(&settings).unwrap();
    let file = settings.join("settings.json");
    std::fs::write(&file, format!("{{\"remoteControlEnabled\": {enabled}}}")).unwrap();
    let status = if running { "running" } else { "stopped" };
    std::fs::write(dir.join("state"), status).unwrap();
    let bin = common::fake_bin::fake_bin(dir, "codex", FAKE_CODEX);
    (bin, codex_home)
}

fn calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn never(_: &str) -> std::io::Result<String> {
    panic!("asked without a terminal")
}

#[test]
fn install_codex_remote_control_needs_consent() {
    let t = Temp::new();
    let (bin, home) = fake(&t.0, true, false);
    // No flag and no terminal (`--yes` alone is not consent): nothing changes.
    let consent = Consent {
        flag: false,
        interactive: false,
        ask: &never,
    };
    match remote_control_step(&bin, &home, &consent, false) {
        RemoteControl::Off(note) => assert_eq!(
            note,
            "Codex remote control is off, so Axle cannot wake idle Codex sessions; run \
             `axl install --codex-remote-control` to turn it on"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(calls(&t.0), ["app-server daemon version"]);

    // On a terminal, the question; anything but yes declines.
    let asked = RefCell::new(Vec::new());
    let no = |q: &str| {
        asked.borrow_mut().push(q.to_string());
        Ok("n".to_string())
    };
    let consent = Consent {
        flag: false,
        interactive: true,
        ask: &no,
    };
    assert!(matches!(
        remote_control_step(&bin, &home, &consent, false),
        RemoteControl::Off(_)
    ));
    assert_eq!(
        asked.borrow().as_slice(),
        [
            "Turn on remote control for Codex's app-server daemon, so Axle can wake idle \
          Codex sessions? It changes Codex's daemon settings; `axl uninstall` turns it off \
          again. [y/N]"
        ]
    );
    assert_eq!(asked.borrow()[0], REMOTE_CONTROL_QUESTION);
    assert!(!calls(&t.0).iter().any(|c| c.contains("enable")));

    // A yes turns it on and returns the manifest entry for uninstall.
    let yes = |_: &str| Ok("y".to_string());
    let consent = Consent {
        flag: false,
        interactive: true,
        ask: &yes,
    };
    let RemoteControl::Enabled(entry) = remote_control_step(&bin, &home, &consent, false) else {
        panic!("a yes enables remote control");
    };
    assert_eq!(entry.harness, Harness::Codex);
    assert_eq!(entry.kind, EntryKind::Setting);
    assert_eq!(entry.key, REMOTE_CONTROL_KEY);
    assert_eq!(entry.file, home.join("app-server-daemon/settings.json"));
    assert_eq!(
        calls(&t.0).last().map(String::as_str),
        Some("app-server daemon enable-remote-control")
    );
}

#[test]
fn install_codex_remote_control_flag_round_trip() {
    let t = Temp::new();
    let (bin, home) = fake(&t.0, true, false);
    let flag = Consent {
        flag: true,
        interactive: false,
        ask: &never,
    };
    // The dry run changes nothing.
    assert_eq!(
        remote_control_step(&bin, &home, &flag, true),
        RemoteControl::WouldEnable
    );
    assert_eq!(calls(&t.0), ["app-server daemon version"]);

    let RemoteControl::Enabled(entry) = remote_control_step(&bin, &home, &flag, false) else {
        panic!("the flag enables remote control");
    };
    // A second install finds it on and changes nothing.
    assert_eq!(
        remote_control_step(&bin, &home, &flag, false),
        RemoteControl::AlreadyOn
    );
    let mut manifest = Manifest::default();
    manifest.record(entry);
    assert_eq!(undo_remote_control(&bin, &manifest), Ok(true));
    assert_eq!(
        calls(&t.0),
        [
            "app-server daemon version",
            "app-server daemon version",
            "app-server daemon enable-remote-control",
            "app-server daemon version",
            "app-server daemon disable-remote-control",
        ]
    );
    let settings = std::fs::read_to_string(home.join("app-server-daemon/settings.json")).unwrap();
    assert!(settings.contains("false"), "{settings}");
}

#[test]
fn install_codex_leaves_remote_control_it_did_not_turn_on() {
    let t = Temp::new();
    let (bin, home) = fake(&t.0, true, true);
    let flag = Consent {
        flag: true,
        interactive: false,
        ask: &never,
    };
    assert_eq!(
        remote_control_step(&bin, &home, &flag, false),
        RemoteControl::AlreadyOn
    );
    // Not in the manifest: uninstall leaves the user's own setting alone.
    assert_eq!(undo_remote_control(&bin, &Manifest::default()), Ok(false));
    assert!(!calls(&t.0).iter().any(|c| c.contains("disable")));
}

#[test]
fn install_codex_without_daemon_only_notes() {
    let t = Temp::new();
    let (bin, home) = fake(&t.0, false, false);
    let flag = Consent {
        flag: true,
        interactive: false,
        ask: &never,
    };
    let RemoteControl::Off(note) = remote_control_step(&bin, &home, &flag, false) else {
        panic!("no daemon, nothing to turn on");
    };
    assert!(note.contains("axl codex"), "{note}");
    assert_eq!(calls(&t.0), ["app-server daemon version"]);
}
