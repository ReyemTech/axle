//! Whether a bridge or hook run should enrol an Axle session at all.
//!
//! Two runs should not, or not up front:
//!
//! - **`AXL_SESSION=off`** (`off`, `0`, `false` or `no`): the caller says this run is not an
//!   agent session, for example a local `codex review` an agent starts before a push. The
//!   bridge registers nothing and answers every tool call with an error; the hooks print
//!   nothing and send nothing.
//! - **A one-shot Codex run** (`codex exec`, `codex review`): Codex starts every configured
//!   MCP server and hook for these too, and each used to register a session that died a few
//!   minutes later. Codex hands an MCP server only a short list of environment variables, so
//!   `AXL_SESSION` may never reach the bridge; the bridge and hooks instead read the Codex
//!   process's own arguments (the nearest `codex` ancestor). The bridge then registers only
//!   when the run actually calls an Axle tool, and the hooks stay silent.
//!
//! A **fleet run** (`axl node`, plan `2026-12-21-fleets-2-run-queue-and-node.md` §9.4) is an
//! agent session even under `codex exec`: [`fleet_run`] tells it by `AXL_FLEET_RUN`, or by the
//! `axl-fleet` profile on the Codex command line.
//!
//! A run with an explicit server or token in its environment (`AXL_SERVER_URL`, `AXL_TOKEN`
//! or `AXL_FLEET_RUN`) is pinned to that server ([`Pinned`]): its hooks accept only a session
//! file on the same server, so an ancestor agent's session on another server is never used.

use std::path::Path;

use crate::bridge::session_file::SessionInfo;

/// The opt-out variable.
pub const SESSION_ENV: &str = "AXL_SESSION";

/// The tool error while `AXL_SESSION=off`.
pub const SESSION_OFF: &str = "axle session off: AXL_SESSION=off is set for this run, so it has \
     no Axle session; unset it to use the axle tools";

/// How many ancestors are searched for the Codex process: the bridge is Codex's child, a
/// hook its child or grandchild (through `sh -c`). Kept short, so a Codex further up (an
/// agent's shell running a test suite) is never mistaken for this run's.
const ANCESTOR_DEPTH: usize = 3;

/// Whether `value` (of `AXL_SESSION`) turns sessions off.
pub fn off_by_env(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false" | "no"
        )
    })
}

/// What a run with explicit Axle environment accepts as its session: `AXL_SERVER_URL`, else
/// the selected server, as the bridge resolves it; in a fleet run, only its own run's file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    /// `None` in a fleet run without `AXL_SERVER_URL`: then no session file is accepted.
    pub server_url: Option<String>,
    /// `AXL_FLEET_RUN`: the run's id.
    pub fleet_run: Option<String>,
}

impl Pinned {
    /// `None` unless `AXL_SERVER_URL`, `AXL_TOKEN` or `AXL_FLEET_RUN` is set (not blank).
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> Option<Self> {
        let set = |k: &str| {
            env(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let url = set("AXL_SERVER_URL");
        let fleet_run = set(crate::shared::fleet::RUN_ENV);
        if url.is_none() && fleet_run.is_none() && set("AXL_TOKEN").is_none() {
            return None;
        }
        let server_url = if fleet_run.is_some() {
            url.map(|u| u.trim_end_matches('/').to_string())
        } else {
            let dir = crate::client::AxlDir::new(home);
            Some(crate::client::resolve_server_url_with_warning(url.as_deref(), &dir).0)
        };
        Some(Self {
            server_url,
            fleet_run,
        })
    }

    /// `info` when its session is on this server, else `None`. A fleet run takes only its own
    /// run's file, and its server from `AXL_SERVER_URL` whatever the file says.
    pub fn accept(&self, mut info: SessionInfo) -> Option<SessionInfo> {
        let server = self.server_url.as_deref()?;
        if let Some(run) = &self.fleet_run {
            if info.fleet_run.as_deref() != Some(run.as_str()) {
                return None;
            }
            info.server_url = server.to_string();
            return Some(info);
        }
        let trim = |u: &str| u.trim().trim_end_matches('/').to_string();
        (trim(&info.server_url) == trim(server)).then_some(info)
    }
}

/// `info`, unless `pinned` names another server.
pub fn accept(pinned: Option<&Pinned>, info: SessionInfo) -> Option<SessionInfo> {
    match pinned {
        Some(p) => p.accept(info),
        None => Some(info),
    }
}

/// Codex options that take a value as the next argument, before the subcommand.
const CODEX_VALUE_FLAGS: [&str; 18] = [
    "-c",
    "--config",
    "-m",
    "--model",
    "-p",
    "--profile",
    "-s",
    "--sandbox",
    "-a",
    "--ask-for-approval",
    "-C",
    "--cd",
    "-i",
    "--image",
    "--add-dir",
    "--enable",
    "--disable",
    "--local-provider",
];

/// Whether `arg` names the Codex binary (`codex`, `codex.js`, or a vendored
/// `codex-<target>`), by its file name.
fn is_codex_program(arg: &str) -> bool {
    let name = Path::new(arg)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let name = name.strip_suffix(".js").unwrap_or(name);
    name == "codex" || name.starts_with("codex-")
}

/// The arguments after the Codex program in `argv`: `argv[0]` itself, or `argv[1]` when an
/// interpreter runs it (`node codex.js`, `/bin/sh codex`). `None` when this is not Codex.
fn codex_args(argv: &[String]) -> Option<&[String]> {
    match argv {
        [program, rest @ ..] if is_codex_program(program) => Some(rest),
        [_, script, rest @ ..] if is_codex_program(script) => Some(rest),
        _ => None,
    }
}

/// The one-shot subcommand (`exec`, `e` or `review`) of this Codex command line; `None` for
/// an interactive or long-running Codex (`codex`, `codex resume`, `codex app-server`, …) or
/// for anything that is not Codex. A positional before any subcommand (a prompt) is not a
/// subcommand, so `codex "review this"` is interactive.
pub fn codex_one_shot(argv: &[String]) -> Option<&str> {
    let args = codex_args(argv)?;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            return None;
        }
        if arg.starts_with('-') {
            if CODEX_VALUE_FLAGS.contains(&arg.as_str()) {
                it.next();
            }
            continue;
        }
        return matches!(arg.as_str(), "exec" | "e" | "review").then_some(arg.as_str());
    }
    None
}

/// Whether this Codex command line runs with the fleet profile (`-p axl-fleet`,
/// `--profile axl-fleet` or `--profile=axl-fleet`), anywhere in its arguments.
pub fn codex_fleet_profile(argv: &[String]) -> bool {
    let Some(args) = codex_args(argv) else {
        return false;
    };
    let profile = crate::shared::fleet::CODEX_PROFILE;
    args.windows(2)
        .any(|w| matches!(w[0].as_str(), "-p" | "--profile") && w[1] == profile)
        || args
            .iter()
            .any(|a| a.strip_prefix("--profile=") == Some(profile))
}

/// Whether this is a fleet run: `AXL_FLEET_RUN` (`fleet_env`) is set, or the Codex command
/// line (`codex_argv`, when there is a Codex ancestor) names the fleet profile.
pub fn fleet_run(fleet_env: Option<&str>, codex_argv: Option<&[String]>) -> bool {
    fleet_env.is_some_and(|v| !v.trim().is_empty()) || codex_argv.is_some_and(codex_fleet_profile)
}

/// The nearest Codex process among this process's ancestors (starting at `start`, at most
/// `ANCESTOR_DEPTH` deep): its arguments. `None` when there is none or they cannot be read.
pub fn codex_ancestor_args(start: u32) -> Option<Vec<String>> {
    let mut pid = start;
    for _ in 0..ANCESTOR_DEPTH {
        if pid <= 1 {
            return None;
        }
        let argv = process_args(pid)?;
        if codex_args(&argv).is_some() {
            return Some(argv);
        }
        pid = parent_of(pid)?;
    }
    None
}

/// The one-shot subcommand of the nearest Codex ancestor (as [`one_shot_codex_ancestor`]),
/// unless this is a fleet run ([`fleet_run`]): a fleet run is a session, not a one-shot run.
pub fn one_shot_unless_fleet(start: u32, fleet_env: Option<&str>) -> Option<String> {
    if fleet_env.is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    let argv = codex_ancestor_args(start)?;
    if fleet_run(None, Some(&argv)) {
        return None;
    }
    codex_one_shot(&argv).map(str::to_string)
}

/// The nearest Codex process among this process's ancestors (starting at `start`, at most
/// `ANCESTOR_DEPTH` deep): the one-shot subcommand it runs, if it is one. `None` when there
/// is no Codex ancestor, it is interactive, or its arguments cannot be read.
pub fn one_shot_codex_ancestor(start: u32) -> Option<String> {
    let mut pid = start;
    for _ in 0..ANCESTOR_DEPTH {
        if pid <= 1 {
            return None;
        }
        let argv = process_args(pid)?;
        if codex_args(&argv).is_some() {
            return codex_one_shot(&argv).map(str::to_string);
        }
        pid = parent_of(pid)?;
    }
    None
}

/// `pid`'s parent, from `ps`.
fn parent_of(pid: u32) -> Option<u32> {
    let out = std::process::Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// `pid`'s exact argument vector (`/proc/<pid>/cmdline`).
#[cfg(target_os = "linux")]
pub fn process_args(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args: Vec<String> = bytes
        .split(|&b| b == 0)
        .filter(|a| !a.is_empty())
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    (!args.is_empty()).then_some(args)
}

/// `pid`'s exact argument vector (`sysctl KERN_PROCARGS2`: argc, the executable path, then
/// the arguments, each NUL-terminated).
#[cfg(target_os = "macos")]
pub fn process_args(pid: u32) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    // SAFETY: a size query (null buffer) on a valid three-element mib.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` is valid for `size` bytes, and the kernel writes at most that.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < 4 {
        return None;
    }
    parse_procargs2(&buf[..size])
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn process_args(_pid: u32) -> Option<Vec<String>> {
    None
}

/// The arguments in a `KERN_PROCARGS2` buffer.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_procargs2(buf: &[u8]) -> Option<Vec<String>> {
    let argc = i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?);
    let argc = usize::try_from(argc).ok()?;
    let rest = &buf[4..];
    // The executable path, then NUL padding, then the arguments.
    let path_end = rest.iter().position(|&b| b == 0)?;
    let mut at = path_end;
    while rest.get(at) == Some(&0) {
        at += 1;
    }
    let mut args = Vec::with_capacity(argc);
    for raw in rest[at..].split(|&b| b == 0).take(argc) {
        args.push(String::from_utf8_lossy(raw).into_owned());
    }
    (args.len() == argc && argc > 0).then_some(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(s: &[&str]) -> Vec<String> {
        s.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn pinned_accepts_only_its_server() {
        let home = std::env::temp_dir().join(format!("axl-pinned-{}", uuid::Uuid::now_v7()));
        let info = |url: &str| -> SessionInfo {
            serde_json::from_value(serde_json::json!({
                "session_id": crate::domain::SessionId::new(),
                "project_key": "github.com/acme/x",
                "server_url": url,
                "harness": "claude-code",
            }))
            .unwrap()
        };
        let none = |_: &str| None;
        assert_eq!(Pinned::from_env(&none, &home), None);
        assert!(accept(None, info("http://a:1")).is_some());
        let env = |k: &str| (k == "AXL_SERVER_URL").then(|| "http://b:2/".to_string());
        let p = Pinned::from_env(&env, &home).unwrap();
        assert_eq!(p.server_url.as_deref(), Some("http://b:2"));
        assert!(p.accept(info("http://b:2/")).is_some());
        assert!(p.accept(info("http://a:1")).is_none());
        // A token alone pins to the configured (here the default) server.
        let default = crate::client::resolve_server_url_with_warning(
            None,
            &crate::client::AxlDir::new(&home),
        )
        .0;
        let env = |q: &str| (q == "AXL_TOKEN").then(|| "x".to_string());
        assert_eq!(
            Pinned::from_env(&env, &home).unwrap().server_url,
            Some(default)
        );
        // A fleet run takes only its own run's file, on `AXL_SERVER_URL`.
        let fleet = |q: &str| match q {
            crate::shared::fleet::RUN_ENV => Some("run-1".to_string()),
            "AXL_SERVER_URL" => Some("http://b:2".to_string()),
            _ => None,
        };
        let p = Pinned::from_env(&fleet, &home).unwrap();
        assert!(p.accept(info("http://b:2")).is_none(), "not the run's file");
        let mut own = info("http://elsewhere:1");
        own.fleet_run = Some("run-1".into());
        assert_eq!(p.accept(own).unwrap().server_url, "http://b:2");
        let no_url = |q: &str| (q == crate::shared::fleet::RUN_ENV).then(|| "run-1".to_string());
        let mut own = info("http://b:2");
        own.fleet_run = Some("run-1".into());
        assert!(
            Pinned::from_env(&no_url, &home)
                .unwrap()
                .accept(own)
                .is_none()
        );
        let blank = |_: &str| Some(" ".to_string());
        assert_eq!(Pinned::from_env(&blank, &home), None);
    }

    #[test]
    fn env_opt_out_values() {
        for v in ["off", "OFF", " off ", "0", "false", "no"] {
            assert!(off_by_env(Some(v)), "{v}");
        }
        for v in ["", "on", "1", "yes", "offline"] {
            assert!(!off_by_env(Some(v)), "{v}");
        }
        assert!(!off_by_env(None));
    }

    #[test]
    fn one_shot_codex_subcommands() {
        let cases: &[(&[&str], Option<&str>)] = &[
            (&["codex", "exec", "say hi"], Some("exec")),
            (&["codex", "e", "say hi"], Some("e")),
            (
                &["/opt/homebrew/bin/codex", "review", "--base", "main"],
                Some("review"),
            ),
            (&["codex", "-c", "model=\"o3\"", "review"], Some("review")),
            (&["codex", "--config=x=1", "exec"], Some("exec")),
            (&["codex", "-m", "exec", "resume"], None),
            (
                &[
                    "node",
                    "/usr/lib/node_modules/@openai/codex/bin/codex.js",
                    "exec",
                ],
                Some("exec"),
            ),
            (&["/bin/sh", "/tmp/t/codex", "review"], Some("review")),
            (&["codex-aarch64-apple-darwin", "exec", "x"], Some("exec")),
            // Interactive and long-running Codex.
            (&["codex"], None),
            (&["codex", "--yolo"], None),
            (&["codex", "resume", "--last"], None),
            (&["codex", "app-server"], None),
            (&["codex", "review this diff"], None),
            (&["codex", "fix", "review"], None),
            (&["codex", "--", "exec"], None),
            // Not Codex.
            (&["claude", "-p", "review"], None),
            (&["/bin/zsh", "-c", "codex exec"], None),
        ];
        for (args, want) in cases {
            assert_eq!(codex_one_shot(&argv(args)), *want, "{args:?}");
        }
    }

    #[test]
    fn fleet_runs_by_env_or_codex_profile() {
        assert!(fleet_run(Some("0193-run"), None));
        assert!(!fleet_run(Some("  "), None));
        assert!(!fleet_run(None, None));
        for (args, want) in [
            (
                &["codex", "exec", "--json", "-p", "axl-fleet", "go"][..],
                true,
            ),
            (&["codex", "--profile", "axl-fleet", "exec", "go"][..], true),
            (&["codex", "exec", "--profile=axl-fleet", "go"][..], true),
            (&["codex", "exec", "-p", "other", "go"][..], false),
            (&["codex", "exec", "axl-fleet"][..], false),
            (&["claude", "-p", "axl-fleet"][..], false),
        ] {
            assert_eq!(fleet_run(None, Some(&argv(args))), want, "{args:?}");
        }
        // A fleet run is never one-shot, whatever its ancestors.
        assert_eq!(one_shot_unless_fleet(std::process::id(), Some("run")), None);
    }

    #[test]
    fn procargs2_buffer() {
        let mut buf = 3i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/opt/homebrew/bin/codex\0\0\0\0codex\0review\0--base\0PATH=/bin\0");
        assert_eq!(
            parse_procargs2(&buf),
            Some(argv(&["codex", "review", "--base"]))
        );
        assert_eq!(parse_procargs2(&buf[..2]), None);
    }

    #[test]
    fn this_process_args_are_readable() {
        let args = process_args(std::process::id()).expect("own argv");
        assert!(!args.is_empty());
        assert_eq!(one_shot_codex_ancestor(std::process::id()), None);
    }
}
