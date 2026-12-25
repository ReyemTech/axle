//! The node's files under `~/.axl`: `node.toml` (settings), `node-token` (the node token,
//! 0600) and `node-state.json` (what the daemon last told the server, for `axl node status`
//! and `drain`).

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::client::AxlDir;
use crate::shared::fleet::Heartbeat;

/// `sandboxed` (the default) or `full` (no prompts, no sandbox; opt-in per node).
pub const SANDBOXED: &str = "sandboxed";
pub const FULL: &str = "full";

/// One harness's settings in `node.toml` (`[harness.claude-code]`, `[harness.codex]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessConfig {
    /// The program to run; default the harness's own name on `PATH`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    /// `false`: never offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Claude Code under `sandboxed`: `auto` (the default) or `acceptEdits` with the `allow`
    /// list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeConfig {
    /// The one server this node takes runs from.
    pub server_url: String,
    /// The node's name on the server (`<name>.f<slot>` is each run's agent host).
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    /// Runs at once.
    #[serde(default = "default_capacity")]
    pub capacity: u32,
    /// One directory per run; default `~/.axl/runs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_root: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default = "default_profile")]
    pub permission_profile: String,
    /// Claude Code's extra allowed tools under `permission_mode = "acceptEdits"`
    /// (`mcp__axle__*` is always allowed).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub harness: BTreeMap<String, HarnessConfig>,
    /// `local` (the default: a child process), `docker`, or the name of a `[recipe.<name>]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<DockerConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recipe: BTreeMap<String, RecipeConfig>,
}

/// `[docker]`: each run in a disposable container of `image`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerConfig {
    /// Has the harness CLIs, `git`, `ca-certificates` and the same `axl` as the node.
    pub image: String,
    /// The server as the container reaches it; default the node's `server_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    /// A Docker network to run in (`--network`); default Docker's bridge (open egress).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<String>,
    #[serde(default)]
    pub login: DockerLogin,
}

/// `[docker.login]`: credential files mounted read-only into each container. axl passes the
/// paths to `docker run` and never opens the files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerLogin {
    /// A 0600 file holding the token `claude setup-token` printed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_token: Option<String>,
    /// Codex's `auth.json` (copied into the container's tmpfs `CODEX_HOME`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_auth: Option<String>,
}

/// `[recipe.<name>]`: the owner's own scripts, run with `sh -c` as the node's user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeConfig {
    /// Provisions the environment; the first line it prints is the target (`AXL_RECIPE_TARGET`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create: Option<String>,
    /// Runs `axl node exec-run --run "$AXL_FLEET_RUN"` in the environment, its standard input
    /// passed through (the claim, with the run token).
    pub start: String,
    /// Removes the environment; runs on every path once `create` started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destroy: Option<String>,
    #[serde(default = "default_script_timeout")]
    pub create_timeout_secs: u64,
    #[serde(default = "default_script_timeout")]
    pub destroy_timeout_secs: u64,
    /// The node stops a run this long after it started; none by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_session_minutes: Option<u64>,
}

fn default_script_timeout() -> u64 {
    600
}

pub const LOCAL: &str = "local";
pub const DOCKER: &str = "docker";

fn default_capacity() -> u32 {
    1
}

fn default_profile() -> String {
    SANDBOXED.to_string()
}

impl NodeConfig {
    pub fn new(server_url: &str, name: &str) -> Self {
        Self {
            server_url: server_url.trim_end_matches('/').to_string(),
            name: name.to_string(),
            node_id: None,
            capacity: default_capacity(),
            work_root: None,
            labels: Vec::new(),
            permission_profile: default_profile(),
            allow: Vec::new(),
            harness: BTreeMap::new(),
            executor: None,
            docker: None,
            recipe: BTreeMap::new(),
        }
    }

    pub fn path(home: &Path) -> PathBuf {
        AxlDir::new(home).root.join("node.toml")
    }

    pub fn load(home: &Path) -> Result<Self, String> {
        let path = Self::path(home);
        let text = std::fs::read_to_string(&path).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                "this machine is not enrolled as a node; run `axl node enroll` first".to_string()
            } else {
                format!("cannot read {}: {e}", path.display())
            }
        })?;
        let cfg: Self =
            toml::from_str(&text).map_err(|e| format!("{} is not valid: {e}", path.display()))?;
        if cfg.permission_profile != SANDBOXED && cfg.permission_profile != FULL {
            return Err(format!(
                "{}: permission_profile is `sandboxed` or `full`, not `{}`",
                path.display(),
                cfg.permission_profile
            ));
        }
        cfg.check_executor()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(cfg)
    }

    /// Refuses an executor that names nothing, an empty `start`, a zero timeout, and a Docker
    /// value that `docker run` would read as an option.
    fn check_executor(&self) -> Result<(), String> {
        match self.executor() {
            LOCAL => {}
            DOCKER => {
                let d = self
                    .docker
                    .as_ref()
                    .ok_or("executor = \"docker\" needs a [docker] table with an image")?;
                if d.image.trim().is_empty() {
                    return Err("[docker] image is empty".into());
                }
                for v in [
                    Some(&d.image),
                    d.network.as_ref(),
                    d.memory.as_ref(),
                    d.cpus.as_ref(),
                ]
                .into_iter()
                .flatten()
                {
                    if v.starts_with('-') {
                        return Err(format!("[docker] value `{v}` may not start with -"));
                    }
                }
            }
            name => {
                let r = self.recipe.get(name).ok_or_else(|| {
                    format!("executor `{name}` is not local, docker or a [recipe.{name}]")
                })?;
                if r.start.trim().is_empty() {
                    return Err(format!("[recipe.{name}] start is empty"));
                }
                if r.create_timeout_secs == 0 || r.destroy_timeout_secs == 0 {
                    return Err(format!("[recipe.{name}] timeouts must be above 0"));
                }
            }
        }
        Ok(())
    }

    /// `local`, `docker` or a recipe's name.
    pub fn executor(&self) -> &str {
        self.executor
            .as_deref()
            .filter(|e| !e.trim().is_empty())
            .unwrap_or(LOCAL)
    }

    /// The recipe this node runs with, if its executor is one.
    pub fn recipe(&self) -> Option<(&str, &RecipeConfig)> {
        let name = self.executor();
        self.recipe.get(name).map(|r| (name, r))
    }

    /// The labels the node reports: its own, plus `executor:<name>` for any executor but local.
    pub fn reported_labels(&self) -> Vec<String> {
        let mut labels = self.labels.clone();
        let tag = format!("executor:{}", self.executor());
        if self.executor() != LOCAL && !labels.contains(&tag) {
            labels.push(tag);
        }
        labels
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        let dir = AxlDir::new(home);
        dir.ensure().map_err(|e| e.to_string())?;
        let text = toml::to_string(self).map_err(|e| e.to_string())?;
        crate::client::config::write_private(&Self::path(home), text.as_bytes())
            .map_err(|e| e.to_string())
    }

    pub fn full(&self) -> bool {
        self.permission_profile == FULL
    }

    /// Where run directories go, `~` expanded.
    pub fn work_root(&self, home: &Path) -> PathBuf {
        match self.work_root.as_deref() {
            None => AxlDir::new(home).root.join("runs"),
            Some(r) => expand(home, r),
        }
    }

    pub fn harness(&self, name: &str) -> HarnessConfig {
        self.harness.get(name).cloned().unwrap_or_default()
    }

    /// The program for `harness` (`bin`, else its own name).
    pub fn bin(&self, harness: &str) -> String {
        self.harness(harness)
            .bin
            .unwrap_or_else(|| default_bin(harness))
    }
}

/// A harness's program on `PATH`.
pub fn default_bin(harness: &str) -> String {
    match harness {
        "claude-code" => "claude".to_string(),
        other => other.to_string(),
    }
}

/// `p` with a leading `~/` made `home`.
pub fn expand(home: &Path, p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(p),
    }
}

pub fn token_path(home: &Path) -> PathBuf {
    AxlDir::new(home).root.join("node-token")
}

pub fn read_token(home: &Path) -> Result<String, String> {
    let t = std::fs::read_to_string(token_path(home))
        .map_err(|_| "no node token; run `axl node enroll` on this machine first".to_string())?;
    let t = t.trim().to_string();
    if t.is_empty() {
        return Err("the node token file is empty; run `axl node enroll` again".into());
    }
    Ok(t)
}

pub fn write_token(home: &Path, token: &str) -> Result<(), String> {
    AxlDir::new(home).ensure().map_err(|e| e.to_string())?;
    crate::client::config::write_private(&token_path(home), token.as_bytes())
        .map_err(|e| e.to_string())
}

/// What the daemon last sent and heard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeState {
    /// The daemon's pid.
    pub pid: u32,
    /// RFC 3339.
    pub updated_at: String,
    /// The last heartbeat body (without `drain`).
    pub heartbeat: Heartbeat,
    /// The server's last word on draining.
    pub drain: bool,
}

impl NodeState {
    pub fn path(home: &Path) -> PathBuf {
        AxlDir::new(home).root.join("node-state.json")
    }

    pub fn load(home: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(Self::path(home)).ok()?).ok()
    }

    pub fn save(&self, home: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        crate::client::config::write_private(&Self::path(home), &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_round_trip() {
        let home = tempfile_home();
        let mut cfg = NodeConfig::new("https://axle.example/", "macmini");
        assert_eq!(cfg.server_url, "https://axle.example");
        assert_eq!(cfg.capacity, 1);
        assert!(!cfg.full());
        assert_eq!(cfg.bin("claude-code"), "claude");
        assert_eq!(cfg.bin("codex"), "codex");
        assert_eq!(cfg.work_root(&home), home.join(".axl/runs"));
        cfg.work_root = Some("~/fleet".into());
        assert_eq!(cfg.work_root(&home), home.join("fleet"));
        cfg.save(&home).unwrap();
        assert_eq!(NodeConfig::load(&home).unwrap(), cfg);
        std::fs::write(
            NodeConfig::path(&home),
            "server_url = \"x\"\nname = \"n\"\npermission_profile = \"yolo\"\n",
        )
        .unwrap();
        assert!(NodeConfig::load(&home).unwrap_err().contains("yolo"));
        for (extra, want) in [
            ("executor = \"docker\"\n", "needs a [docker] table"),
            (
                "executor = \"docker\"\n[docker]\nimage = \"--privileged\"\n",
                "may not start with -",
            ),
            ("executor = \"vm\"\n", "is not local, docker"),
            (
                "executor = \"vm\"\n[recipe.vm]\nstart = \" \"\n",
                "start is empty",
            ),
            (
                "executor = \"vm\"\n[recipe.vm]\nstart = \"x\"\ncreate_timeout_secs = 0\n",
                "above 0",
            ),
        ] {
            std::fs::write(
                NodeConfig::path(&home),
                format!("server_url = \"x\"\nname = \"n\"\n{extra}"),
            )
            .unwrap();
            let err = NodeConfig::load(&home).unwrap_err();
            assert!(err.contains(want), "{extra}: {err}");
        }
        std::fs::write(
            NodeConfig::path(&home),
            "server_url = \"x\"\nname = \"n\"\nlabels = [\"arm64\"]\nexecutor = \"vm\"\n[recipe.vm]\nstart = \"x\"\n",
        )
        .unwrap();
        let cfg = NodeConfig::load(&home).unwrap();
        assert_eq!(cfg.recipe().unwrap().1.create_timeout_secs, 600);
        assert_eq!(cfg.reported_labels(), ["arm64", "executor:vm"]);
        let _ = std::fs::remove_dir_all(&home);
    }

    fn tempfile_home() -> PathBuf {
        let p = std::env::temp_dir().join(format!("axl-node-cfg-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
