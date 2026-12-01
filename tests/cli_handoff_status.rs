//! `axl status`'s session-handoff driver line: which pane clears this machine's sessions in
//! place, and the warning when herdr's Claude hook is missing. Fakes only, never the real
//! herdr.

#[macro_use]
mod common;

use std::path::PathBuf;

use axle::cli::status::handoff_driver_line;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("axl-hstatus-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn env(pairs: Vec<(&'static str, String)>) -> impl Fn(&str) -> Option<String> {
    move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone())
}

fn claude_settings(home: &Dir, body: &str) {
    let dir = home.0.join(".claude");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("settings.json"), body).unwrap();
}

#[test]
fn status_driver_herdr() {
    let home = Dir::new();
    let bin = common::fake_bin::fake_bin(&home.0.join("bin"), "herdr", "#!/bin/sh\nexit 0\n");
    claude_settings(
        &home,
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"sh ~/.claude/hooks/herdr-agent-state.sh session"}]}]}}"#,
    );
    let l = handoff_driver_line(
        &home.0,
        None,
        &env(vec![
            ("HERDR_PANE_ID", "w1:p3".into()),
            ("HERDR_BIN_PATH", bin.to_string_lossy().into_owned()),
        ]),
    );
    assert_eq!(l.label, "Handoff driver");
    assert_eq!(l.value, "herdr pane w1:p3, usable");
    assert!(l.fix.is_none());
}

#[test]
fn status_driver_none() {
    let home = Dir::new();
    let l = handoff_driver_line(&home.0, None, &env(vec![]));
    assert_eq!(l.value, "none (you type /clear)");
    assert!(l.fix.is_none());
    // herdr named but not runnable here.
    let l = handoff_driver_line(
        &home.0,
        None,
        &env(vec![
            ("HERDR_PANE_ID", "w1:p3".into()),
            ("HERDR_BIN_PATH", "/nonexistent/herdr".into()),
        ]),
    );
    assert_eq!(
        l.value,
        "herdr pane w1:p3, but herdr cannot run here (you type /clear)"
    );
    let l = handoff_driver_line(&home.0, None, &env(vec![("TMUX_PANE", "%3".into())]));
    assert!(
        l.value
            .starts_with("tmux pane %3, only with handoff.driver = tmux (unverified)"),
        "{}",
        l.value
    );
}

#[test]
fn status_warns_missing_herdr_hook() {
    let home = Dir::new();
    let bin = common::fake_bin::fake_bin(&home.0.join("bin"), "herdr", "#!/bin/sh\nexit 0\n");
    claude_settings(&home, r#"{"hooks":{}}"#);
    let l = handoff_driver_line(
        &home.0,
        None,
        &env(vec![
            ("HERDR_PANE_ID", "w1:p3".into()),
            ("HERDR_BIN_PATH", bin.to_string_lossy().into_owned()),
        ]),
    );
    assert_eq!(
        l.value,
        "herdr pane w1:p3, usable; herdr is running here but its Claude hook \
         (herdr-agent-state.sh) is not installed: Axle cannot verify the pane and will ask \
         you to type /clear."
    );
}
