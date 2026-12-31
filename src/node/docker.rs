//! The Docker executor (spike `2026-12-24-docker-executor-spike.md`): each run in a
//! disposable container, `docker run --rm -i --init`, named and labelled `axl-run-<run>`. The
//! claim goes in on stdin; the logins are single files mounted read-only, never opened here.

use std::path::Path;
use std::time::Duration;

use uuid::Uuid;

use super::config::{DockerConfig, NodeConfig, default_bin, expand};
use crate::shared::fleet::{self as wire, HarnessOffer};

/// The container's writable home (a tmpfs).
const HOME_IN: &str = "/home/axl";
const CLAUDE_TOKEN_IN: &str = "/mnt/login/claude-oauth-token";
const CODEX_AUTH_IN: &str = "/mnt/login/codex/auth.json";
/// A container run is stopped after this long (owner decision A: no run outlives the
/// mounted logins' access tokens, so none refreshes them).
pub const MAX_RUN: Duration = Duration::from_secs(8 * 3600);

/// The container's command (`sh -c ENTRY axl-run <run>`): the Claude token from its file into
/// the env (never `docker run -e`, which `docker inspect` shows), Codex's login copied into a
/// tmpfs `CODEX_HOME`, then the executor.
const ENTRY: &str = r#"set -e
t=/mnt/login/claude-oauth-token
if [ -r "$t" ]; then CLAUDE_CODE_OAUTH_TOKEN="$(cat "$t")"; export CLAUDE_CODE_OAUTH_TOKEN; fi
a=/mnt/login/codex/auth.json
if [ -r "$a" ]; then
  export CODEX_HOME="$HOME/.codex"
  mkdir -p "$CODEX_HOME"
  cp "$a" "$CODEX_HOME/auth.json"
  chmod 600 "$CODEX_HOME/auth.json"
fi
exec axl node exec-run --run "$1"
"#;

pub fn container_name(run: Uuid) -> String {
    format!("axl-run-{run}")
}

/// A login file to mount, when it exists: a missing bind source would make Docker create a
/// directory there as root.
fn login_file(home: &Path, p: Option<&String>) -> Option<String> {
    let path = expand(home, p?);
    path.is_file().then(|| path.display().to_string())
}

/// The `docker` arguments for `run`: locked down (no capabilities, no new privileges, the
/// node user's uid, a pid limit), the run directory at the same path, the logins read-only.
/// Never `--privileged`, never the Docker socket.
pub fn run_args(
    cfg: &NodeConfig,
    d: &DockerConfig,
    home: &Path,
    work_root: &Path,
    run: Uuid,
    (uid, gid): (u32, u32),
) -> Vec<String> {
    let root = work_root.join(run.to_string()).display().to_string();
    let mut a: Vec<String> = [
        "run",
        "--rm",
        "-i",
        "--init",
        "--name",
        &container_name(run),
        "--label",
        &format!("axl.run={run}"),
        "--label",
        &format!("axl.node={}", cfg.name),
        "--user",
        &format!("{uid}:{gid}"),
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        "4096",
        "--tmpfs",
        &format!("{HOME_IN}:uid={uid},gid={gid},mode=0700,exec"),
        "-e",
        &format!("HOME={HOME_IN}"),
        "-v",
        &format!("{root}:{root}"),
    ]
    .map(String::from)
    .into();
    if let Some(f) = login_file(home, d.login.claude_token.as_ref()) {
        a.extend(["-v".into(), format!("{f}:{CLAUDE_TOKEN_IN}:ro")]);
    }
    if let Some(f) = login_file(home, d.login.codex_auth.as_ref()) {
        a.extend(["-v".into(), format!("{f}:{CODEX_AUTH_IN}:ro")]);
    }
    for (flag, v) in [
        ("--network", &d.network),
        ("--memory", &d.memory),
        ("--cpus", &d.cpus),
    ] {
        if let Some(v) = v {
            a.extend([flag.into(), v.clone()]);
        }
    }
    a.extend(
        [
            "--entrypoint",
            "sh",
            &d.image,
            "-c",
            ENTRY,
            "axl-run",
            &run.to_string(),
        ]
        .map(String::from),
    );
    a
}

/// The node settings `exec-run` gets inside the container (on stdin, beside the claim): the
/// container is the sandbox, so the profile is `full`; the run directory is at its host path.
pub fn inner_config(cfg: &NodeConfig, d: &DockerConfig, work_root: &Path) -> NodeConfig {
    let mut inner = NodeConfig::new(
        d.server_url.as_deref().unwrap_or(&cfg.server_url),
        &cfg.name,
    );
    inner.capacity = cfg.capacity;
    inner.work_root = Some(work_root.display().to_string());
    inner.permission_profile = super::config::FULL.into();
    inner
}

/// What the image offers: each harness whose `--version` it answers, signed in when its login
/// file is configured. Nothing when the image's `axl` is not this one.
pub async fn probe(cfg: &NodeConfig, d: &DockerConfig, home: &Path) -> Vec<HarnessOffer> {
    let run = |bin: String| {
        let args = [
            "run",
            "--rm",
            "--init",
            "--entrypoint",
            &bin,
            &d.image,
            "--version",
        ]
        .map(String::from);
        async move {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            super::harness::probe_cmd("docker", &refs).await
        }
    };
    let axl = run("axl".into()).await;
    if !axl.as_ref().is_some_and(|(ok, out)| {
        *ok && out.split_whitespace().any(|w| w == crate::version::VERSION)
    }) {
        eprintln!(
            "axl node: image {} has no axl {} (found: {}); offering nothing",
            d.image,
            crate::version::VERSION,
            axl.map(|(_, o)| o.trim().to_string())
                .filter(|o| !o.is_empty())
                .unwrap_or_else(|| "none".into())
        );
        return Vec::new();
    }
    let mut offers = Vec::new();
    for h in wire::HARNESSES {
        if cfg.harness(h).enabled == Some(false) {
            continue;
        }
        let Some((true, out)) = run(default_bin(h)).await else {
            continue;
        };
        let version = out.lines().next().unwrap_or_default().trim().to_string();
        if !wire::version_accepted(h, &version) {
            continue;
        }
        let login = match h {
            "claude-code" => d.login.claude_token.as_ref(),
            _ => d.login.codex_auth.as_ref(),
        };
        offers.push(HarnessOffer {
            name: h.to_string(),
            version,
            login: if login_file(home, login).is_some() {
                "ok"
            } else {
                "needs_login"
            }
            .into(),
            account_ref: None,
        });
    }
    offers
}

/// `docker rm -f` of a run's container: after a stop's grace, and after every run (a no-op
/// when `--rm` already removed it).
pub async fn remove(run: Uuid) {
    let _ = tokio::process::Command::new("docker")
        .args(["rm", "-f", &container_name(run)])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

/// At start-up: removes this node's run containers a crashed daemon left.
pub async fn sweep(cfg: &NodeConfig) {
    let out = tokio::process::Command::new("docker")
        .args([
            "ps",
            "-a",
            "--filter",
            "label=axl.run",
            "--filter",
            &format!("label=axl.node={}", cfg.name),
            "--format",
            "{{.Names}}",
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .await;
    let names = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        _ => {
            eprintln!("axl node: could not list leftover run containers (is docker running?)");
            return;
        }
    };
    for name in names
        .split_whitespace()
        .filter(|n| n.starts_with("axl-run-"))
    {
        eprintln!("axl node: removing leftover container {name}");
        let _ = tokio::process::Command::new("docker")
            .args(["rm", "-f", name])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_is_locked_down_and_mounts_logins_read_only() {
        let home = std::env::temp_dir().join(format!("axl-docker-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("claude-token"), "sk-ant-oat-secret").unwrap();
        let mut cfg = NodeConfig::new("https://axle.example", "mini");
        cfg.executor = Some("docker".into());
        let d = DockerConfig {
            image: "axl-fleet:1".into(),
            network: Some("axl-egress".into()),
            login: super::super::config::DockerLogin {
                claude_token: Some("~/claude-token".into()),
                codex_auth: Some("~/missing/auth.json".into()),
            },
            ..DockerConfig::default()
        };
        let run = Uuid::nil();
        let a = run_args(&cfg, &d, &home, Path::new("/w"), run, (501, 20));
        let joined = a.join(" ");
        for want in [
            "run --rm -i --init --name axl-run-00000000-0000-0000-0000-000000000000",
            "--label axl.run=00000000-0000-0000-0000-000000000000 --label axl.node=mini",
            "--user 501:20 --cap-drop ALL --security-opt no-new-privileges --pids-limit 4096",
            "--tmpfs /home/axl:uid=501,gid=20,mode=0700,exec -e HOME=/home/axl",
            "-v /w/00000000-0000-0000-0000-000000000000:/w/00000000-0000-0000-0000-000000000000",
            "--network axl-egress",
            "--entrypoint sh axl-fleet:1 -c",
        ] {
            assert!(joined.contains(want), "{want}: {joined}");
        }
        let token_mount = format!(
            "{}:{CLAUDE_TOKEN_IN}:ro",
            home.join("claude-token").display()
        );
        assert!(a.contains(&token_mount), "{joined}");
        // A missing login file is not mounted (Docker would create a root-owned directory).
        assert!(!joined.contains(&format!("{CODEX_AUTH_IN}:ro")), "{joined}");
        assert!(!joined.contains("sk-ant-oat-secret"), "no secret in argv");
        assert!(!joined.contains("--privileged") && !joined.contains("docker.sock"));
        // The token reaches the env inside, from the file; no `-e NAME=value` carries it.
        assert!(
            !a.iter().any(|x| x.starts_with("CLAUDE_CODE_OAUTH_TOKEN")),
            "{joined}"
        );
        assert_eq!(&a[a.len() - 2..], ["axl-run", &run.to_string()]);
        assert!(ENTRY.contains("export CLAUDE_CODE_OAUTH_TOKEN"));

        let inner = inner_config(&cfg, &d, Path::new("/w"));
        assert!(inner.full());
        assert_eq!(inner.executor(), "local");
        assert_eq!(inner.work_root(&home), Path::new("/w"));
        let _ = std::fs::remove_dir_all(&home);
    }
}
