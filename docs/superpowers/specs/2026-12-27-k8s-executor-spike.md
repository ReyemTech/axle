# k8s executor spike (Fleets 6/7, axl-600f4301)

Run on 2026-12-27 on a local kind cluster (`kind-axl-spike`, Kubernetes **v1.37.0**, kubectl
**v1.37.3**, linux/arm64 node in Docker Desktop), before any executor code. Image
`busybox:1.37`; the real axle-runner image comes later. The cluster was deleted afterwards.

Owner decisions this spike works within: provider API keys only (no subscription login
mount), a single-scope node, a `kubectl` shell-out, a published axle-runner image.

## Decision

**`kubectl run -i --rm` with the claim on stdin works; no fallback is needed.** The node
runs one `kubectl run` per run, mirroring `docker run --rm -i` in `src/node/docker.rs`. The
claim JSON (with the run token) goes in on stdin; inside the pod `axl node exec-run` reads
it, fetches the provider key with `POST /v1/fleet/runs/{id}/credential` and runs the
harness. No secret is in the pod spec, its env, its args, a Kubernetes Secret or the pod's
logs.

## Measurements

| # | Question | Result |
|---|---|---|
| 1a | stdin of ~100 KB delivered intact? | **Yes, 20/20** (sha256 of 100,001 bytes matched each time); a 2 MB stdin also matched. |
| 1b | EOF at end of stdin? | **Yes.** `cat`/`wc -c`/`sha256sum` in the pod finish when kubectl's stdin ends (`stdinOnce: true` closes the container's stdin after the one attach). |
| 1c | Attach race on a fast container? | **No loss when the process reads stdin first** (it blocks until kubectl attaches; 20/20). A process that exits **before** reading stdin finishes before the attach: kubectl warns `couldn't attach ... falling back to streaming logs`, prints its output **twice**, and still returns its exit code. `exec-run` reads the claim first, so this never applies to runs. |
| 1d | `--attach`/`--stdin` variants | `-i` = `--attach --stdin`: works. `--attach` alone with a container that has `stdin: true`: **hangs** (the process waits for stdin no one sends; killed at our 60 s timeout). `-i` with an override that **omits** `stdin: true`: the container gets **0 bytes** (the merge override replaces kubectl's container, see gotchas). |
| 1e | `kubectl create` + `kubectl attach -i` | stdin delivered, but **`kubectl attach` exits 0 when the container exits 5**: the exit code needs a separate `get pod`. `kubectl run -i` is simpler and returns it. |
| 2 | Container exit code = kubectl's exit code? | **Yes:** 0 → 0, 1 → 1, 42 → 42, OOMKilled → **137**, deadline SIGKILL → 137, emptyDir eviction → 137. Non-zero exits also print `pod <ns>/<name> terminated (Error)` (or `(OOMKilled)`) on stderr. |
| 3a | SIGTERM / SIGKILL / SIGINT to local kubectl | **The pod keeps running** in all three cases (checked 5 s and 25 s later), and `--rm` does not fire. Same as Docker: killing the client does not stop the run. |
| 3b | `kubectl delete pod <name>` | Pod gone in **~1 s** when the process handles SIGTERM; **11 s** (10 s grace, then SIGKILL) when PID 1 does not. |
| 3c | Label sweep `delete pod -l axl.node=<name>` | Works, ~1 s, also as the restricted ServiceAccount. |
| 3d | `activeDeadlineSeconds` on a stuck pod | **Works:** deadline 15 s, kubectl returned **137 after 25 s** (15 s + 10 s grace, PID 1 ignored SIGTERM) and `--rm` deleted the pod. The `DeadlineExceeded` reason is lost with the pod. |
| 3e | PID 1 and SIGTERM | A shell as PID 1 ignores SIGTERM (and `kill -9` from inside). **`shareProcessNamespace: true`** makes the pause container PID 1, so SIGTERM reaches the process normally: delete took **1 s instead of 11 s**. This is the Kubernetes stand-in for Docker's `--init` (Codex ignores SIGTERM as PID 1, Docker spike). |
| 4 | Minimal RBAC | pods create/get/list/watch/delete plus pods/attach **create** is **not enough** on kubectl 1.37: it first tries the WebSocket attach (`GET pods/attach`, 403, then falls back to SPDY), and fetches pre-attach logs (`GET pods/log`, 403, warning). Adding **pods/attach get** and **pods/log get** gives a clean run: `POST pods`, `GET pods` (list+watch), `GET pods/<n>`, `GET pods/<n>/log`, `GET pods/<n>/attach` (101), `DELETE pods/<n>`. No events, no secrets, no pods/exec needed. |
| 5 | Locked-down pod | **All work together:** uid/gid 10001, `CapEff: 0`, `NoNewPrivs: 1`, `Seccomp: 2` (filter), root filesystem read-only, no `/var/run/secrets` (token not mounted), memory limit → OOMKilled 137, emptyDir `sizeLimit: 256Mi` exceeded → evicted after ~50 s, 137. |
| 6 | Real `axl` in a pod against a local `axl serve` | **Skipped.** A linux/arm64 cross build plus a reachable server, an enrolled node, a vault key and a claimed run was too much setup for this spike; step 2's tests cover the claim → credential fetch path. See the HTTPS gotcha below, found by reading `src/node/api.rs`. |

Timing: a run of a cached image is **~2 s** from `kubectl run` to exit.

stdin does **not** reach the container's logs: a claim-like string sent on stdin to a
process that does not echo it was absent from `kubectl logs` and from `/var/log/pods` on the
node. kubectl's banner "All commands and output from this session will be recorded in
container logs" (printed without `-q`) is about what the process writes, or a TTY echo; we
use no TTY.

## The invocation

```sh
kubectl --context <ctx> -n <namespace> run axl-run-<run> \
  --image=<image> --restart=Never --rm -i --quiet \
  --labels=axl.run=<run>,axl.node=<node> \
  --overrides='<json below>'
```

`--image` is required by `kubectl run` even though the override sets the image (the
override wins). Stopping a run: SIGTERM to kubectl does nothing to the pod, so the node runs
`kubectl delete pod axl-run-<run> --wait=false` (the `docker::remove` equivalent), and the
pod's grace period does the rest. At start-up: `kubectl delete pod -l axl.node=<node>`
(the `docker::sweep` equivalent).

Override JSON shape (`--override-type` default, `merge`):

```json
{
  "apiVersion": "v1",
  "metadata": { "labels": { "axl.run": "<run>", "axl.node": "<node>" } },
  "spec": {
    "restartPolicy": "Never",
    "activeDeadlineSeconds": 28800,
    "terminationGracePeriodSeconds": 10,
    "automountServiceAccountToken": false,
    "enableServiceLinks": false,
    "shareProcessNamespace": true,
    "securityContext": {
      "runAsNonRoot": true, "runAsUser": 10001, "runAsGroup": 10001, "fsGroup": 10001,
      "seccompProfile": { "type": "RuntimeDefault" }
    },
    "volumes": [
      { "name": "work", "emptyDir": { "sizeLimit": "<work size>" } },
      { "name": "home", "emptyDir": { "sizeLimit": "<home size>" } }
    ],
    "containers": [{
      "name": "axl-run-<run>",
      "image": "<image>",
      "imagePullPolicy": "IfNotPresent",
      "command": ["axl", "node", "exec-run", "--run", "<run>"],
      "stdin": true, "stdinOnce": true, "tty": false,
      "env": [{ "name": "HOME", "value": "/home/axl" }],
      "workingDir": "/work",
      "securityContext": {
        "allowPrivilegeEscalation": false, "privileged": false,
        "readOnlyRootFilesystem": true, "capabilities": { "drop": ["ALL"] }
      },
      "resources": {
        "requests": { "cpu": "<>", "memory": "<>", "ephemeral-storage": "<>" },
        "limits":   { "cpu": "<>", "memory": "<>", "ephemeral-storage": "<>" }
      },
      "volumeMounts": [
        { "name": "work", "mountPath": "/work" },
        { "name": "home", "mountPath": "/home/axl" }
      ]
    }]
  }
}
```

No `env` entry carries a secret, no Secret volume, no `envFrom`.

## RBAC (namespace-scoped Role for the node's ServiceAccount)

```yaml
rules:
- apiGroups: [""]
  resources: [pods]
  verbs: [create, get, list, watch, delete]
- apiGroups: [""]
  resources: [pods/attach]
  verbs: [create, get]   # get: kubectl >= 1.30 attaches over WebSocket first
- apiGroups: [""]
  resources: [pods/log]
  verbs: [get]           # kubectl run -i reads pre-attach logs, and the fast-exit fallback
```

Verified by running every step above with `--as=system:serviceaccount:axl-runs:axl-node`.
The run pods themselves get no token (`automountServiceAccountToken: false`).

## Gotchas

1. **The override replaces the container.** With the default merge override, `containers`
   is a list and is replaced whole, dropping the `stdin: true` that `-i` sets. The override
   must carry `stdin: true` and `stdinOnce: true` itself, and the container's name should be
   the pod's name (kubectl attaches to it).
2. **`$(VAR)` and `$$` in `command`/`args` are expanded by Kubernetes.** `$(HOME)` became
   `/home/axl`, `$$` became `$`. Docker's `ENTRY` shell script would be mangled; run
   `axl node exec-run` directly (the image needs no login shim, since there are no login
   files) or escape every `$` as `$$`.
3. **PID 1 ignores SIGTERM** without a handler: use `shareProcessNamespace: true`, or tini
   in the image.
4. **Killing kubectl leaves the pod running.** The node must `kubectl delete pod` on stop,
   on the 8-hour limit and after every run; `--rm` only fires when kubectl exits normally.
5. **The failure reason is lost with `--rm`.** kubectl's exit code is 137 for OOM, eviction
   and deadline alike; only the stderr line (`(OOMKilled)` vs `(Error)`) differs. The node
   should keep its own timers and may surface kubectl's last stderr line in the finish report.
6. **`kubectl attach` does not return the exit code**; stay with `kubectl run -i`.
7. **Never `--attach` without `--stdin`** for a stdin-reading container: it hangs.
8. **Provider credential delivery requires HTTPS except on loopback**
   (`credential_transport_is_secure` in `src/node/api.rs`). A pod reaching `axl serve` at
   `http://axl.<ns>.svc:7420` will be refused the key. The pod's server URL must be HTTPS
   (ingress or a TLS service), or step 2 must decide whether to trust in-cluster HTTP.
9. kind needed a pull from the registry: `kind load docker-image` of a multi-arch
   `busybox` failed (`content digest ... not found`). Test setups should pull, or load a
   single-platform image.

## Fallback not taken: per-run Secret

A Secret per run holding the claim, owned by the pod (`ownerReferences`) and mounted as a
file, would avoid the attach entirely. Not needed: stdin was 20/20 reliable. Its costs are
why it stays a fallback: the run token sits in etcd (encrypted only if the cluster enables
it), the node's Role needs secrets create/delete (and the Secret must be created after the
pod to get its uid for `ownerReferences`, or garbage-collected by hand), and it is readable
by anyone with secrets get in the namespace for the run's lifetime.

## What step 2 must handle

- A `k8s` executor in `src/node/` beside `docker.rs`: `run_args` building the invocation
  and override above, `remove` (`kubectl delete pod --wait=false`), `sweep` (label delete at
  start-up), and the 8-hour `MAX_RUN` as both the node's timer and `activeDeadlineSeconds`.
- `[k8s]` config: context, namespace, image, server URL as the pod reaches it (HTTPS, see
  gotcha 8), cpu/memory/ephemeral-storage requests and limits, emptyDir sizes, optional
  `kubeconfig` path. Run every `kubectl` with an explicit `--context` and `-n`.
- No login files and no `needs_login` from mounts: harnesses offer `ok` only when the vault
  can bind an API key; `exec-run` fetches it after claim.
- The run directory lives in the pod's emptyDir (`/work`), not on the node: the clone,
  `mcp.json` and the credential helper are made inside the pod by `exec-run`; nothing is
  mounted from the node.
- `inner_config`: profile `full` (the pod is the sandbox), work root `/work`, the pod's
  server URL.
- Probe: `kubectl run --rm` of `axl --version` and each harness's `--version` is ~2 s per
  call; probe less often than Docker's 5 minutes, or trust the image tag.
- Tests: assert the override JSON (stdin flags present, no secret, no `$` unescaped, the
  security fields), the RBAC docs, and the stop path deleting the pod.
- Docs: `docs/fleets.md` gets a Kubernetes section with the Role above.
