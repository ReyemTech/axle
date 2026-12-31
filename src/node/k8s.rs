//! The Kubernetes executor (spike `2026-12-27-k8s-executor-spike.md`): each run in a
//! locked-down pod, `kubectl run --rm -i`, named `axl-run-<run>` and labelled with the run
//! and the node. The claim goes in on stdin; kubectl's exit code is the pod's. Provider API
//! keys only: nothing is mounted from the node, and no secret is in the pod spec or its env.

use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use super::config::{K8sConfig, NodeConfig, default_bin};
use crate::shared::fleet::{self as wire, HarnessOffer};

/// The pod's writable home and run directory (emptyDirs; the root filesystem is read-only).
const HOME_IN: &str = "/home/axl";
pub const WORK_IN: &str = "/work";
/// The pod's uid and gid (the axle-runner image's `axl` user).
const UID: u64 = 10001;
/// A pod run is stopped after this long unless `active_deadline_secs` says otherwise.
pub const MAX_RUN: Duration = Duration::from_secs(8 * 3600);
/// A probe starts a pod per harness (~2 s each): far less often than Docker's 5 minutes.
pub const REPROBE: Duration = Duration::from_secs(30 * 60);
/// A probe pod's time to start (an image pull) and answer; its `activeDeadlineSeconds`.
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);
/// A `kubectl delete` gets this long (an unreachable API server must not hang the daemon).
const DELETE_TIMEOUT: Duration = Duration::from_secs(60);

pub fn pod_name(run: Uuid) -> String {
    format!("axl-run-{run}")
}

/// The node's run limit, also the pod's `activeDeadlineSeconds`.
pub fn run_limit(k: &K8sConfig) -> Duration {
    k.active_deadline_secs.map_or(MAX_RUN, Duration::from_secs)
}

/// `kubectl [--context <ctx>] -n <namespace>`.
fn base_args(k: &K8sConfig) -> Vec<String> {
    let mut a = Vec::new();
    if let Some(ctx) = &k.context {
        a.extend(["--context".into(), ctx.clone()]);
    }
    a.extend(["-n".into(), k.namespace.clone()]);
    a
}

/// The `--overrides` pod for `name`, running `command` directly (Kubernetes would rewrite
/// `$(VAR)` and `$$` in a shell script). `stdin`: the container takes one attach's stdin.
/// Non-root, no capabilities, no privilege escalation, `RuntimeDefault` seccomp, no service
/// account token; nothing from the node and no secret.
pub fn pod_overrides(
    k: &K8sConfig,
    name: &str,
    labels: Value,
    command: &[String],
    stdin: bool,
    deadline: Duration,
) -> Value {
    let limits = json!({
        "cpu": k.cpu,
        "memory": k.memory,
        "ephemeral-storage": k.ephemeral_storage,
    });
    let mut spec = json!({
        "restartPolicy": "Never",
        "activeDeadlineSeconds": deadline.as_secs(),
        "terminationGracePeriodSeconds": 10,
        "automountServiceAccountToken": false,
        "enableServiceLinks": false,
        // The pause container is PID 1, so SIGTERM reaches the harness (Docker's `--init`).
        "shareProcessNamespace": true,
        "securityContext": {
            "runAsNonRoot": true,
            "runAsUser": UID,
            "runAsGroup": UID,
            "fsGroup": UID,
            "seccompProfile": { "type": "RuntimeDefault" },
        },
        "volumes": [
            { "name": "work", "emptyDir": { "sizeLimit": k.workdir_size } },
            { "name": "home", "emptyDir": {} },
            { "name": "tmp", "emptyDir": {} },
        ],
        "containers": [{
            // kubectl attaches to the container named as the pod.
            "name": name,
            "image": k.image,
            "imagePullPolicy": "IfNotPresent",
            "command": command,
            // The merge override replaces kubectl's container, so `-i`'s stdin is set here.
            "stdin": stdin,
            "stdinOnce": stdin,
            "tty": false,
            "env": [{ "name": "HOME", "value": HOME_IN }],
            "workingDir": WORK_IN,
            "securityContext": {
                "allowPrivilegeEscalation": false,
                "privileged": false,
                "readOnlyRootFilesystem": true,
                "capabilities": { "drop": ["ALL"] },
            },
            "resources": { "limits": limits },
            "volumeMounts": [
                { "name": "work", "mountPath": WORK_IN },
                { "name": "home", "mountPath": HOME_IN },
                { "name": "tmp", "mountPath": "/tmp" },
            ],
        }],
    });
    if let Some(rc) = &k.runtime_class {
        spec["runtimeClassName"] = json!(rc);
    }
    json!({ "apiVersion": "v1", "metadata": { "labels": labels }, "spec": spec })
}

fn labels(cfg: &NodeConfig, run: &str) -> Value {
    json!({ "axl.run": run, "axl.node": cfg.name })
}

/// The `kubectl` arguments for a run's pod.
pub fn run_args(cfg: &NodeConfig, k: &K8sConfig, run: Uuid) -> Vec<String> {
    let name = pod_name(run);
    let command = ["axl", "node", "exec-run", "--run", &run.to_string()].map(String::from);
    let overrides = pod_overrides(
        k,
        &name,
        labels(cfg, &run.to_string()),
        &command,
        true,
        run_limit(k),
    );
    let mut a = base_args(k);
    a.extend([
        "run".into(),
        name,
        format!("--image={}", k.image),
        "--restart=Never".into(),
        "--rm".into(),
        "-i".into(),
        "--quiet".into(),
        // An image pull can take longer than kubectl's default minute.
        "--pod-running-timeout=10m".into(),
        format!("--labels=axl.run={run},axl.node={}", cfg.name),
        format!("--overrides={overrides}"),
    ]);
    a
}

/// The node settings `exec-run` gets inside the pod (on stdin, beside the claim): the pod is
/// the sandbox, so the profile is `full`; the run directory is in the `/work` emptyDir.
pub fn inner_config(cfg: &NodeConfig, k: &K8sConfig) -> NodeConfig {
    let mut inner = NodeConfig::new(
        k.server_url.as_deref().unwrap_or(&cfg.server_url),
        &cfg.name,
    );
    inner.capacity = cfg.capacity;
    inner.work_root = Some(WORK_IN.into());
    inner.permission_profile = super::config::FULL.into();
    inner
}

/// What the image offers: each harness whose `--version` it answers, always `needs_login`
/// (a pod has no sign-in; it runs on a vault API key). Nothing when its `axl` is not this one.
pub async fn probe(cfg: &NodeConfig, k: &K8sConfig) -> Vec<HarnessOffer> {
    let offers = offers(cfg, k).await;
    // A probe kubectl killed at its time limit never ran its `--rm`.
    let mut a = base_args(k);
    a.extend(
        [
            "delete",
            "pod",
            "-l",
            &format!("axl.run=probe,axl.node={}", cfg.name),
            "--wait=false",
            "--ignore-not-found",
        ]
        .map(String::from),
    );
    kubectl(a).await;
    offers
}

async fn offers(cfg: &NodeConfig, k: &K8sConfig) -> Vec<HarnessOffer> {
    let run = |bin: String| {
        let name = format!("axl-probe-{}", Uuid::now_v7());
        let overrides = pod_overrides(
            k,
            &name,
            labels(cfg, "probe"),
            &[bin, "--version".into()],
            false,
            PROBE_TIMEOUT,
        );
        let mut args = base_args(k);
        args.extend([
            "run".into(),
            name,
            format!("--image={}", k.image),
            "--restart=Never".into(),
            "--rm".into(),
            "--attach".into(),
            "--quiet".into(),
            "--pod-running-timeout=100s".into(),
            format!("--labels=axl.run=probe,axl.node={}", cfg.name),
            format!("--overrides={overrides}"),
        ]);
        async move {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            super::harness::probe_cmd_within(PROBE_TIMEOUT, "kubectl", &refs, &[]).await
        }
    };
    let axl = run("axl".into()).await;
    if !axl.as_ref().is_some_and(|(ok, out)| {
        *ok && out.split_whitespace().any(|w| w == crate::version::VERSION)
    }) {
        eprintln!(
            "axl node: image {} has no axl {} (found: {}); offering nothing",
            k.image,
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
        offers.push(HarnessOffer {
            name: h.to_string(),
            version,
            login: "needs_login".into(),
            account_ref: None,
        });
    }
    offers
}

/// A `kubectl delete`, bounded: `--request-timeout`, and killed past [`DELETE_TIMEOUT`].
async fn kubectl(mut args: Vec<String>) {
    args.push("--request-timeout=30s".into());
    let status = tokio::process::Command::new("kubectl")
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .status();
    let _ = tokio::time::timeout(DELETE_TIMEOUT, status).await;
}

/// `kubectl delete pod` of a run's pod, without waiting: on a stop, at the run limit and
/// after every run (signals to kubectl leave the pod running; a no-op once `--rm` deleted it).
pub async fn remove(k: K8sConfig, run: Uuid) {
    let mut a = base_args(&k);
    a.extend(
        [
            "delete",
            "pod",
            &pod_name(run),
            "--wait=false",
            "--ignore-not-found",
        ]
        .map(String::from),
    );
    kubectl(a).await;
}

/// At start-up: deletes this node's pods a crashed daemon left (runs and probes).
pub async fn sweep(cfg: &NodeConfig, k: &K8sConfig) {
    let mut a = base_args(k);
    a.extend(
        [
            "delete",
            "pod",
            "-l",
            &format!("axl.node={}", cfg.name),
            "--wait=false",
            "--ignore-not-found",
        ]
        .map(String::from),
    );
    kubectl(a).await;
}

/// Why a run's pod ended badly, from kubectl's exit code.
pub fn exit_error(code: i32) -> String {
    match code {
        137 => "kubectl exited with 137: the pod was killed (out of memory, past its deadline or \
                evicted for disk use)"
            .into(),
        c => format!("kubectl exited with {c} before the run reported its end"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (NodeConfig, K8sConfig) {
        let mut cfg = NodeConfig::new("https://axle.example", "mini");
        cfg.executor = Some("k8s".into());
        let mut k = K8sConfig::new("axl-runs", "ghcr.io/reyemtech/axle-runner:1");
        k.context = Some("prod".into());
        k.runtime_class = Some("gvisor".into());
        cfg.k8s = Some(k.clone());
        (cfg, k)
    }

    fn overrides(a: &[String]) -> Value {
        let o = a
            .iter()
            .find_map(|x| x.strip_prefix("--overrides="))
            .unwrap();
        serde_json::from_str(o).unwrap()
    }

    #[test]
    fn the_run_pod_is_locked_down_takes_stdin_and_carries_no_secret() {
        let (cfg, k) = setup();
        let run = Uuid::nil();
        let a = run_args(&cfg, &k, run);
        let name = "axl-run-00000000-0000-0000-0000-000000000000";
        assert_eq!(
            a[..7],
            [
                "--context",
                "prod",
                "-n",
                "axl-runs",
                "run",
                name,
                "--image=ghcr.io/reyemtech/axle-runner:1"
            ]
        );
        for want in [
            "--restart=Never",
            "--rm",
            "-i",
            "--quiet",
            "--labels=axl.run=00000000-0000-0000-0000-000000000000,axl.node=mini",
        ] {
            assert!(a.iter().any(|x| x == want), "{want}: {a:?}");
        }
        let pod = overrides(&a);
        assert_eq!(pod["metadata"]["labels"]["axl.run"], run.to_string());
        assert_eq!(pod["metadata"]["labels"]["axl.node"], "mini");
        let spec = &pod["spec"];
        assert_eq!(spec["automountServiceAccountToken"], false);
        assert_eq!(spec["shareProcessNamespace"], true);
        assert_eq!(spec["activeDeadlineSeconds"], 8 * 3600);
        assert_eq!(spec["runtimeClassName"], "gvisor");
        assert_eq!(spec["securityContext"]["runAsNonRoot"], true);
        assert_eq!(spec["securityContext"]["runAsUser"], 10001);
        assert_eq!(
            spec["securityContext"]["seccompProfile"]["type"],
            "RuntimeDefault"
        );
        assert_eq!(spec["volumes"][0]["emptyDir"]["sizeLimit"], "10Gi");
        let c = &spec["containers"][0];
        assert_eq!(c["name"], name);
        assert_eq!(c["stdin"], true);
        assert_eq!(c["stdinOnce"], true);
        assert_eq!(c["tty"], false);
        assert_eq!(
            c["command"],
            json!(["axl", "node", "exec-run", "--run", run.to_string()])
        );
        assert_eq!(c["workingDir"], "/work");
        assert_eq!(c["securityContext"]["allowPrivilegeEscalation"], false);
        assert_eq!(c["securityContext"]["privileged"], false);
        assert_eq!(c["securityContext"]["capabilities"]["drop"], json!(["ALL"]));
        assert_eq!(
            c["resources"]["limits"],
            json!({"cpu": "2", "memory": "4Gi", "ephemeral-storage": "20Gi"})
        );
        // The only env is HOME; no Secret volume, no envFrom, no `$` for Kubernetes to expand.
        assert_eq!(c["env"], json!([{ "name": "HOME", "value": "/home/axl" }]));
        let text = pod.to_string();
        for banned in ["secret", "Secret", "envFrom", "token", "$", "hostPath"] {
            assert!(!text.contains(banned), "{banned}: {text}");
        }

        let inner = inner_config(&cfg, &k);
        assert!(inner.full());
        assert_eq!(inner.executor(), "local");
        assert_eq!(
            inner.work_root(std::path::Path::new("/home/axl")),
            std::path::Path::new("/work")
        );
    }

    #[test]
    fn the_deadline_follows_the_config_and_exit_codes_say_why() {
        let (_, mut k) = setup();
        assert_eq!(run_limit(&k), MAX_RUN);
        k.active_deadline_secs = Some(600);
        assert_eq!(run_limit(&k), Duration::from_secs(600));
        assert!(exit_error(137).contains("out of memory"));
        assert!(exit_error(42).contains("42"));
    }
}
