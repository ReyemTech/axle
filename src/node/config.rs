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
    /// Claude Code and Codex on a local or recipe node: the account (`axl account`) every run
    /// uses, `default` for the normal login. Unset: the machine's default account, with
    /// auto-switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k8s: Option<K8sConfig>,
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

/// `[k8s]`: each run in a locked-down pod of `image`, made with `kubectl run`. Provider API
/// keys only: nothing is mounted from the node, and the pod fetches its key after the claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct K8sConfig {
    /// The kubeconfig context; default kubectl's current one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    pub namespace: String,
    /// The axle-runner image: the harness CLIs, `git`, `ca-certificates` and the node's `axl`;
    /// default `ghcr.io/reyemtech/axle-runner:<this axl's version>`.
    #[serde(default = "default_k8s_image")]
    pub image: String,
    /// The server as a pod reaches it (https, or loopback); default the node's `server_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default = "default_k8s_cpu")]
    pub cpu: String,
    #[serde(default = "default_k8s_memory")]
    pub memory: String,
    #[serde(default = "default_k8s_ephemeral_storage")]
    pub ephemeral_storage: String,
    /// The `sizeLimit` of the run's `/work` emptyDir.
    #[serde(default = "default_k8s_workdir_size")]
    pub workdir_size: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_class: Option<String>,
    /// The pod's `activeDeadlineSeconds` and the node's run limit; default 8 hours.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_deadline_secs: Option<u64>,
}

fn default_k8s_image() -> String {
    format!(
        "ghcr.io/reyemtech/axle-runner:{}",
        env!("CARGO_PKG_VERSION")
    )
}
fn default_k8s_cpu() -> String {
    "2".into()
}
fn default_k8s_memory() -> String {
    "4Gi".into()
}
fn default_k8s_ephemeral_storage() -> String {
    "20Gi".into()
}
fn default_k8s_workdir_size() -> String {
    "10Gi".into()
}

impl K8sConfig {
    /// For tests and examples: `image` in `namespace`, the other fields at their defaults.
    pub fn new(namespace: &str, image: &str) -> Self {
        Self {
            context: None,
            namespace: namespace.into(),
            image: image.into(),
            server_url: None,
            cpu: default_k8s_cpu(),
            memory: default_k8s_memory(),
            ephemeral_storage: default_k8s_ephemeral_storage(),
            workdir_size: default_k8s_workdir_size(),
            runtime_class: None,
            active_deadline_secs: None,
        }
    }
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
    /// Harnesses installed in the recipe's remote environment. When omitted, the node probes
    /// its own host as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harnesses: Option<Vec<RecipeHarness>>,
    /// Provider capabilities. These are reported only; axl does not invoke lifecycle hooks.
    #[serde(default, skip_serializing_if = "is_false")]
    pub idle_stop: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub persist_on_stop: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub memory_pause: bool,
    /// Paired provider hooks advertised as capabilities; they are not executed by axl.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<String>,
}

/// A remote harness installed by the recipe provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeHarness {
    pub name: String,
    pub version: String,
    pub login: String,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn default_script_timeout() -> u64 {
    600
}

pub const LOCAL: &str = "local";
pub const DOCKER: &str = "docker";
pub const K8S: &str = "k8s";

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
            k8s: None,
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
        cfg.check_accounts()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(cfg)
    }

    /// Refuses a `[harness.<h>] account` that is not an account name.
    fn check_accounts(&self) -> Result<(), String> {
        for (h, c) in &self.harness {
            if let Some(name) = c.account.as_deref()
                && name != crate::accounts::DEFAULT
                && !crate::accounts::valid_name(name)
            {
                return Err(format!(
                    "[harness.{h}] account `{name}` is not an account name: use 1 to 32 of a-z, 0-9, - and _"
                ));
            }
        }
        Ok(())
    }

    /// Refuses an executor that names nothing, an empty `start`, a zero timeout, and a Docker
    /// value that `docker run` would read as an option.
    fn check_executor(&self) -> Result<(), String> {
        for (name, recipe) in &self.recipe {
            if recipe.start.trim().is_empty() {
                return Err(format!("[recipe.{name}] start is empty"));
            }
            if recipe.create_timeout_secs == 0 || recipe.destroy_timeout_secs == 0 {
                return Err(format!("[recipe.{name}] timeouts must be above 0"));
            }
            recipe.check_declarations(name)?;
        }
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
            K8S => self.check_k8s()?,
            name => {
                self.recipe.get(name).ok_or_else(|| {
                    format!("executor `{name}` is not local, docker, k8s or a [recipe.{name}]")
                })?;
            }
        }
        Ok(())
    }

    /// `[k8s]`: the fields `kubectl` needs, none it would read as an option, a node name that
    /// is a label value, and a pod server URL the credential fetch accepts.
    fn check_k8s(&self) -> Result<(), String> {
        let k = self
            .k8s
            .as_ref()
            .ok_or("executor = \"k8s\" needs a [k8s] table with a namespace")?;
        for (field, v) in [("namespace", &k.namespace), ("image", &k.image)] {
            if v.trim().is_empty() {
                return Err(format!("[k8s] {field} is empty"));
            }
        }
        for v in [
            k.context.as_ref(),
            Some(&k.namespace),
            Some(&k.image),
            Some(&k.cpu),
            Some(&k.memory),
            Some(&k.ephemeral_storage),
            Some(&k.workdir_size),
            k.runtime_class.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if v.starts_with('-') {
                return Err(format!("[k8s] value `{v}` may not start with -"));
            }
        }
        if k.active_deadline_secs == Some(0) {
            return Err("[k8s] active_deadline_secs must be above 0".into());
        }
        let label_ok = self.name.len() <= 63
            && self.name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && self.name.ends_with(|c: char| c.is_ascii_alphanumeric())
            && self
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !label_ok {
            return Err(format!(
                "the node name `{}` is not a Kubernetes label value (63 letters, digits, - _ . at most)",
                self.name
            ));
        }
        if k.server_url.is_none()
            && !self.server_url.starts_with("https://")
            && super::api::credential_transport_is_secure(&self.server_url)
        {
            return Err(format!(
                "{} is this machine's loopback, which a pod cannot reach: set [k8s] server_url to \
                 the server's https URL as a pod reaches it",
                self.server_url
            ));
        }
        let url = k.server_url.as_deref().unwrap_or(&self.server_url);
        if !super::api::credential_transport_is_secure(url) {
            return Err(format!(
                "k8s runs fetch their API key from the server; use the server's https URL \
                 (AXL_PUBLIC_URL), not {url}"
            ));
        }
        Ok(())
    }

    /// `local`, `docker`, `k8s` or a recipe's name.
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

impl RecipeConfig {
    fn check_declarations(&self, name: &str) -> Result<(), String> {
        let mut harnesses = std::collections::HashSet::new();
        for h in self.harnesses.iter().flatten() {
            if !crate::shared::fleet::HARNESSES.contains(&h.name.as_str()) {
                return Err(format!("[recipe.{name}] unsupported harness `{}`", h.name));
            }
            if !harnesses.insert(h.name.as_str()) {
                return Err(format!("[recipe.{name}] duplicate harness `{}`", h.name));
            }
            if !crate::shared::fleet::version_accepted(&h.name, &h.version) {
                return Err(format!(
                    "[recipe.{name}] unsupported version `{}` for `{}`",
                    h.version, h.name
                ));
            }
            if !matches!(h.login.as_str(), "ok" | "needs_login") {
                return Err(format!(
                    "[recipe.{name}] login must be `ok` or `needs_login`, not `{}`",
                    h.login
                ));
            }
        }
        match (&self.suspend, &self.resume) {
            (None, None) => {}
            (Some(suspend), Some(resume))
                if !suspend.trim().is_empty() && !resume.trim().is_empty() => {}
            (Some(suspend), Some(resume))
                if suspend.trim().is_empty() || resume.trim().is_empty() =>
            {
                return Err(format!(
                    "[recipe.{name}] suspend and resume scripts must not be empty"
                ));
            }
            _ => {
                return Err(format!(
                    "[recipe.{name}] suspend and resume must be configured together"
                ));
            }
        }
        Ok(())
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
    fn k8s_image_defaults_to_this_versions_runner() {
        let k: K8sConfig = toml::from_str("namespace = \"axl\"\n").unwrap();
        assert_eq!(
            k.image,
            format!(
                "ghcr.io/reyemtech/axle-runner:{}",
                env!("CARGO_PKG_VERSION")
            )
        );
    }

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
                "[harness.claude-code]\naccount = \"Work Account\"\n",
                "is not an account name",
            ),
            ("executor = \"k8s\"\n", "needs a [k8s] table"),
            (
                "executor = \"k8s\"\n[k8s]\nnamespace = \"axl\"\nimage = \" \"\n",
                "[k8s] image is empty",
            ),
            (
                "executor = \"k8s\"\n[k8s]\nnamespace = \"axl\"\nimage = \"i\"\ncontext = \"--kubeconfig=/x\"\n",
                "may not start with -",
            ),
            (
                "executor = \"k8s\"\n[k8s]\nnamespace = \"axl\"\nimage = \"i\"\nactive_deadline_secs = 0\n",
                "above 0",
            ),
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
        // A k8s pod fetches its API key: plain http is refused off loopback, by the URL the
        // pod uses.
        let k8s = |server: &str, pod: &str, name: &str| {
            std::fs::write(
                NodeConfig::path(&home),
                format!(
                    "server_url = \"{server}\"\nname = \"{name}\"\nexecutor = \"k8s\"\n[k8s]\nnamespace = \"axl\"\nimage = \"runner:1\"\n{pod}"
                ),
            )
            .unwrap();
            NodeConfig::load(&home)
        };
        let err = k8s("http://axl.axl.svc:7420", "", "n").unwrap_err();
        assert!(
            err.contains("k8s runs fetch their API key from the server; use the server's https URL (AXL_PUBLIC_URL)"),
            "{err}"
        );
        let err = k8s(
            "https://axle.example",
            "server_url = \"http://axl.axl.svc:7420\"\n",
            "n",
        )
        .unwrap_err();
        assert!(err.contains("https URL"), "{err}");
        assert!(
            k8s("https://axle.example", "", "bad name")
                .unwrap_err()
                .contains("label value")
        );
        assert!(
            k8s("http://127.0.0.1:7420", "", "n")
                .unwrap_err()
                .contains("set [k8s] server_url")
        );
        assert!(
            k8s(
                "http://127.0.0.1:7420",
                "server_url = \"https://axl.internal\"\n",
                "n"
            )
            .is_ok()
        );
        let cfg = k8s(
            "https://axle.example",
            "server_url = \"https://axl.internal\"\n",
            "mini.1",
        )
        .unwrap();
        let k = cfg.k8s.as_ref().unwrap();
        assert_eq!((k.cpu.as_str(), k.memory.as_str()), ("2", "4Gi"));
        assert_eq!(k.workdir_size, "10Gi");
        assert_eq!(cfg.reported_labels(), ["executor:k8s"]);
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

    #[test]
    fn recipe_harness_declarations_and_capabilities_validate_and_round_trip() {
        let home = tempfile_home();
        std::fs::create_dir_all(NodeConfig::path(&home).parent().unwrap()).unwrap();
        let base = |recipe: &str| {
            format!(
                "server_url = \"x\"\nname = \"n\"\nexecutor = \"vm\"\n[recipe.vm]\nstart = \"x\"\n{recipe}"
            )
        };
        let valid = base(
            "idle_stop = true\npersist_on_stop = true\nmemory_pause = false\nsuspend = \"vm pause $AXL_RECIPE_TARGET\"\nresume = \"vm resume $AXL_RECIPE_TARGET\"\n[[recipe.vm.harnesses]]\nname = \"codex\"\nversion = \"codex-cli 0.179.0\"\nlogin = \"needs_login\"\n",
        );
        std::fs::write(NodeConfig::path(&home), &valid).unwrap();
        let cfg = NodeConfig::load(&home).unwrap();
        let recipe = cfg.recipe().unwrap().1;
        assert_eq!(recipe.harnesses.as_ref().unwrap()[0].name, "codex");
        assert!(recipe.idle_stop && recipe.persist_on_stop && !recipe.memory_pause);
        assert_eq!(
            recipe.suspend.as_deref(),
            Some("vm pause $AXL_RECIPE_TARGET")
        );
        assert_eq!(
            recipe.resume.as_deref(),
            Some("vm resume $AXL_RECIPE_TARGET")
        );
        cfg.save(&home).unwrap();
        assert_eq!(NodeConfig::load(&home).unwrap(), cfg);

        for (recipe, expected) in [
            (
                "[[recipe.vm.harnesses]]\nname = \"opencode\"\nversion = \"1.0.0\"\nlogin = \"ok\"\n",
                "unsupported harness",
            ),
            (
                "[[recipe.vm.harnesses]]\nname = \"codex\"\nversion = \"codex-cli 0.1.0\"\nlogin = \"ok\"\n",
                "unsupported version",
            ),
            (
                "[[recipe.vm.harnesses]]\nname = \"codex\"\nversion = \"codex-cli 0.179.0\"\nlogin = \"unknown\"\n",
                "login must be",
            ),
            (
                "[[recipe.vm.harnesses]]\nname = \"codex\"\nversion = \"codex-cli 0.179.0\"\nlogin = \"ok\"\n[[recipe.vm.harnesses]]\nname = \"codex\"\nversion = \"codex-cli 0.179.0\"\nlogin = \"ok\"\n",
                "duplicate harness",
            ),
            ("suspend = \"vm pause\"\n", "must be configured together"),
            (
                "suspend = \"  \"\nresume = \"vm resume\"\n",
                "must not be empty",
            ),
        ] {
            std::fs::write(NodeConfig::path(&home), base(recipe)).unwrap();
            let err = NodeConfig::load(&home).unwrap_err();
            assert!(err.contains(expected), "{recipe}: {err}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    fn tempfile_home() -> PathBuf {
        let p = std::env::temp_dir().join(format!("axl-node-cfg-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}
