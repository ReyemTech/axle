//! The thin `axl` runs the server's commands in `axl-server` (src/cli/forward.rs): it `exec`s
//! the one next to it, else the one on PATH, with its own arguments, and says how to install
//! one when there is none. Client commands never reach it.

#[path = "../../../tests/common/fake_bin.rs"]
mod fake_bin;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Records its pid, arguments and `AXL_FORWARDED` next to itself (`$0` is the link).
const RECORDER: &str = "#!/bin/sh\nd=${0%/*}\n\
    printf '%s\\n' \"$$\" > \"$d/pid\"\n\
    printf '%s\\n' \"$@\" > \"$d/args\"\n\
    printf '%s\\n' \"${AXL_FORWARDED-}\" > \"$d/forwarded\"\n";

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir() -> Dir {
    let base = option_env!("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let d = base.join(format!("axl-forward-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&d).unwrap();
    Dir(d.canonicalize().unwrap())
}

/// The thin binary as `<dir>/axl`, so its own path is `<dir>/axl`: a hard link, else a copy
/// made by a `cp` child, so this process never holds it open for writing (`ETXTBSY`).
fn thin_axl(d: &Path) -> PathBuf {
    let axl = d.join("axl");
    let thin = env!("CARGO_BIN_EXE_axl-thin");
    if std::fs::hard_link(thin, &axl).is_err() {
        let status = Command::new("cp").arg(thin).arg(&axl).status().unwrap();
        assert!(status.success());
    }
    axl
}

/// Runs `axl args` with `PATH` set to `path` (nothing else on it) and `HOME` in `d`.
fn run(axl: &Path, d: &Path, path: &Path, args: &[&str]) -> (Output, u32) {
    let child = Command::new(axl)
        .args(args)
        .env("PATH", path)
        .env("HOME", d)
        .env_remove("AXL_FORWARDED")
        .env_remove("DATABASE_URL")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    (child.wait_with_output().unwrap(), pid)
}

fn read(path: PathBuf) -> String {
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn server_commands_exec_the_adjacent_axl_server_with_the_same_arguments() {
    let d = dir();
    let axl = thin_axl(&d.0);
    fake_bin::fake_bin(&d.0, "axl-server", RECORDER);
    let nowhere = d.0.join("empty");
    for args in [
        &["--scope", "s", "serve", "--bind", "127.0.0.1:0"][..],
        &["token", "create", "--label", "x"],
        &["migrate"],
        &["usage", "reprice"],
    ] {
        let (out, pid) = run(&axl, &d.0, &nowhere, args);
        assert!(out.status.success(), "{args:?}: {out:?}");
        assert_eq!(read(d.0.join("args")), format!("{}\n", args.join("\n")));
        // The same process: exec, not spawn.
        assert_eq!(read(d.0.join("pid")).trim(), pid.to_string(), "{args:?}");
        assert_eq!(read(d.0.join("forwarded")).trim(), "1");
    }
}

#[test]
fn axl_server_on_path_is_found_when_none_is_adjacent() {
    let d = dir();
    let axl = thin_axl(&d.0);
    let bin = d.0.join("bin");
    fake_bin::fake_bin(&bin, "axl-server", RECORDER);
    let (out, _) = run(&axl, &d.0, &bin, &["migrate"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(read(bin.join("args")), "migrate\n");
}

#[test]
fn without_axl_server_it_exits_2_and_says_how_to_install_it() {
    let d = dir();
    let axl = thin_axl(&d.0);
    let (out, _) = run(&axl, &d.0, &d.0.join("empty"), &["serve"]);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("`axl serve` runs in axl-server"), "{err}");
    assert!(err.contains("Install it with:"), "{err}");
}

#[test]
fn client_commands_never_run_axl_server() {
    let d = dir();
    let axl = thin_axl(&d.0);
    fake_bin::fake_bin(&d.0, "axl-server", RECORDER);
    let nowhere = d.0.join("empty");
    let (out, _) = run(&axl, &d.0, &nowhere, &["server", "list"]);
    assert!(out.status.success(), "{out:?}");
    // A local `db backup` runs in the thin binary too (it only needs SQLite).
    let out = Command::new(&axl)
        .args(["db", "backup"])
        .arg(d.0.join("backup.db"))
        .env("PATH", &nowhere)
        .env("HOME", &d.0)
        .env("DATABASE_URL", "postgres://x@localhost/axl")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("pg_dump"), "{err}");
    assert!(!d.0.join("args").exists(), "axl-server ran");
}
