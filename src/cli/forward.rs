//! Forwarding the server's commands from a thin `axl` (built without the `server` feature) to
//! `axl-server`: `serve`, `migrate`, `token`, `usage` and `stats`. The thin binary `exec`s
//! `axl-server` with the same arguments and environment, so the process keeps its PID,
//! signals and stdio: launchd and systemd units, Docker's PID 1 and `kubectl exec` behave as
//! if `axl` itself served.

use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

use super::upgrade::{INSTALLER, InstallMethod, detect};

/// The binary that runs the server's commands.
pub const SERVER_BIN: &str = "axl-server";

/// Set on the forwarded process, so an `axl-server` that is itself thin refuses instead of
/// forwarding again.
pub const FORWARDED_ENV: &str = "AXL_FORWARDED";

fn executable(p: &Path) -> bool {
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// `axl-server` next to `exe` (its canonical path, so a Homebrew symlink finds the Cellar
/// copy), else the first executable `axl-server` on `path_env`.
pub fn server_path(exe: &Path, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let exe = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    exe.parent()
        .map(|dir| dir.join(SERVER_BIN))
        .filter(|p| executable(p))
        .or_else(|| {
            std::env::split_paths(path_env?)
                .map(|dir| dir.join(SERVER_BIN))
                .find(|p| executable(p))
        })
}

/// The command that installs `axl-server` for the `axl` at `exe`, installed with `method`.
/// Homebrew and the shell installer install it beside `axl` (a dist alias of the full
/// binary); `cargo install` and a bare archive do not, so their commands put it there
/// (`--force`: cargo skips a version it already installed, even if `axl` is now thin).
pub fn install_hint(method: &InstallMethod, exe: &Path) -> String {
    // Next to the canonical `axl`, where `server_path` looks first.
    let exe = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let dir = exe.parent().unwrap_or(Path::new(".")).display();
    match method {
        InstallMethod::Homebrew => "brew upgrade reyemtech/tap/axle".to_string(),
        InstallMethod::Installer => INSTALLER.to_string(),
        InstallMethod::Cargo => {
            format!("cargo install axle-mcp --locked --force && ln -sf axl '{dir}/{SERVER_BIN}'")
        }
        InstallMethod::Unknown => {
            let (version, target) = (crate::version::VERSION, env!("AXL_TARGET"));
            format!(
                "curl --proto '=https' --tlsv1.2 -LsSf \
                 https://github.com/ReyemTech/axle/releases/download/v{version}/axle-mcp-{target}.tar.xz \
                 | tar -xJOf - axle-mcp-{target}/axl > '{dir}/{SERVER_BIN}' && chmod +x '{dir}/{SERVER_BIN}'"
            )
        }
    }
}

/// Where `axl <cmd>` goes from the thin `axl` at `exe`, or the error it exits 2 with.
/// `forwarded`: this process was itself started by forwarding. `method` is asked only when
/// no `axl-server` is found.
pub fn target(
    cmd: &str,
    exe: &Path,
    path_env: Option<&OsStr>,
    forwarded: bool,
    method: impl FnOnce() -> InstallMethod,
) -> Result<PathBuf, String> {
    if forwarded {
        return Err(format!(
            "axl: {SERVER_BIN} at {} is not a server build; it forwarded back to itself. \
             Install a full {SERVER_BIN}",
            exe.display()
        ));
    }
    server_path(exe, path_env).ok_or_else(|| {
        format!(
            "axl: `axl {cmd}` runs in {SERVER_BIN}, which is not next to {} or on PATH. \
             Install it with: {}",
            exe.display(),
            install_hint(&method(), exe)
        )
    })
}

/// Replaces this process with `axl-server` and this process's arguments; on any failure
/// prints why and exits 2.
pub fn exec_server(cmd: &str) -> ! {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("axl"));
    let method = || {
        let canonical = exe.canonicalize().unwrap_or_else(|_| exe.clone());
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        detect(&canonical, &home, &|k| std::env::var(k).ok())
    };
    let forwarded = std::env::var_os(FORWARDED_ENV).is_some();
    let path = match target(
        cmd,
        &exe,
        std::env::var_os("PATH").as_deref(),
        forwarded,
        method,
    ) {
        Ok(path) => path,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let e = std::process::Command::new(&path)
        .args(std::env::args_os().skip(1))
        .env(FORWARDED_ENV, "1")
        .exec();
    eprintln!("axl: running {} failed: {e}", path.display());
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fake_bin::fake_bin;

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("axl-forward-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap()
    }

    #[test]
    fn adjacent_beats_path_and_non_executables_are_skipped() {
        let here = temp();
        let on_path = temp();
        let exe = here.join("axl");
        std::fs::write(&exe, "").unwrap();
        let path_env = std::env::join_paths([&on_path]).unwrap();

        assert_eq!(server_path(&exe, Some(&path_env)), None);
        fake_bin(&on_path, SERVER_BIN, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            server_path(&exe, Some(&path_env)),
            Some(on_path.join(SERVER_BIN))
        );
        // Not executable next to it: still the one on PATH.
        std::fs::write(here.join(SERVER_BIN), "").unwrap();
        assert_eq!(
            server_path(&exe, Some(&path_env)),
            Some(on_path.join(SERVER_BIN))
        );
        std::fs::remove_file(here.join(SERVER_BIN)).unwrap();
        fake_bin(&here, SERVER_BIN, "#!/bin/sh\nexit 0\n");
        assert_eq!(
            server_path(&exe, Some(&path_env)),
            Some(here.join(SERVER_BIN))
        );
        let _ = std::fs::remove_dir_all(here);
        let _ = std::fs::remove_dir_all(on_path);
    }

    #[test]
    fn not_found_names_the_install_command_per_method() {
        let exe = temp().join("axl");
        let dir = exe.parent().unwrap().display();
        for (method, want) in [
            (
                InstallMethod::Homebrew,
                "brew upgrade reyemtech/tap/axle".to_string(),
            ),
            (
                InstallMethod::Installer,
                "axle-mcp-installer.sh | sh".to_string(),
            ),
            (
                InstallMethod::Cargo,
                format!("cargo install axle-mcp --locked --force && ln -sf axl '{dir}/axl-server'"),
            ),
            (
                InstallMethod::Unknown,
                format!(
                    "/download/v{}/axle-mcp-{t}.tar.xz | tar -xJOf - axle-mcp-{t}/axl > '{dir}/axl-server'",
                    crate::version::VERSION,
                    t = env!("AXL_TARGET")
                ),
            ),
        ] {
            let e = target("serve", &exe, None, false, || method.clone()).unwrap_err();
            assert!(e.contains("`axl serve` runs in axl-server"), "{e}");
            assert!(e.contains(&want), "{method:?}: {e}");
        }
    }

    #[test]
    fn a_forwarded_process_refuses_to_forward_again() {
        let here = temp();
        fake_bin(&here, SERVER_BIN, "#!/bin/sh\nexit 0\n");
        let e = target("serve", &here.join("axl"), None, true, || {
            unreachable!("no install method needed")
        })
        .unwrap_err();
        assert!(e.contains("not a server build"), "{e}");
        let _ = std::fs::remove_dir_all(here);
    }
}
