# Fleets

A fleet is a set of machines that run Axle tasks without an agent session open at a
terminal. Each machine is a **node**: it runs `axl node run`, advertises the harnesses it
has installed and signed in, and takes queued runs that match. For each run the node clones
the task's GitHub repository, starts Claude Code or Codex headless on the task with the
machine's own harness login, and reports the run's output and how it ended to Axle. The
harness works the task through the normal Axle flow: it claims the task, works in a
worktree, opens a pull request and calls `task_complete`. Local projects cannot run on a
fleet because a node clones the repository from GitHub.

If `AXL_SECRET_KEY` is configured, Axle gives each run a short-lived GitHub App token for
that one repository; otherwise a run uses the node machine's own `git` and `gh` credentials,
and the Fleet page says so. See [Security](security.md#fleets) and the
[fleet settings](configuration.md#fleets).

## Connect a node

A node needs `axl` installed, and Claude Code (2.1.351 or newer) or Codex (0.179.0 or newer)
installed and signed in on that machine (`claude auth login`, `codex login`).

1. On the **Fleet** page, under **Connect a node**, name the node and press **Create node
   code**. The code works once and expires in 15 minutes.
2. On the node, run the two commands the page shows:

   ```sh
   axl node enroll --code <code> --name macmini --server https://axle.example.com
   axl service install --node
   ```

`axl node enroll` writes `~/.axl/node.toml` (the node's settings) and `~/.axl/node-token`
(its token, mode 0600). `axl service install --node` installs a launchd agent
(`com.reyemtech.axle.node`) on macOS or a systemd user unit (`axle-node.service`) on Linux
that runs `axl node run`, beside the server's unit if the machine has one. The unit keeps the
`PATH` of the shell that installed it, so the daemon finds `claude`, `codex`, `git` and `gh`;
run the install again after moving them. Its log is `~/.axl/logs/node.log`
(`axl service logs --node`). To try a node in the foreground instead, run `axl node run`.

`axl node status` shows the node's settings and what the daemon last reported: its
harnesses, how many runs it is working, and whether it is draining. `axl node drain` stops
it taking new runs (running ones finish); `axl node undrain` starts it again. The Fleet
page's **Drain** and **Undrain** do the same.

## `node.toml`

```toml
server_url = "https://axle.example.com"
name = "macmini"                 # each run's agent is <name>.f<slot>, e.g. macmini.f1
capacity = 1                     # runs at once
work_root = "~/.axl/runs"        # one directory per run
labels = ["arm64"]
executor = "local"               # or "docker", "k8s", or a [recipe.<name>] (see Executors)
permission_profile = "sandboxed" # or "full"
allow = ["Bash(cargo:*)"]        # Claude Code's extra tools under acceptEdits

[harness.claude-code]
bin = "claude"                   # default: claude on PATH
permission_mode = "auto"         # or "acceptEdits" (with `allow`)
account = "work"                 # optional: pin every run to this account (see Accounts)

[harness.codex]
bin = "codex"
enabled = true                   # false: never offered
```

The daemon reads it at start; restart the service after a change
(`axl service restart --node`).

## Permission profiles

Nobody watches a fleet run, so it never stops at a prompt. The node's `permission_profile`
decides what a run may do:

| Profile | Claude Code | Codex |
|---|---|---|
| `sandboxed` (default) | `--permission-mode auto --permission-prompts none` and a sandbox: writes only in the run's directory and the cargo directories, network only to GitHub, the Axle server and the package registries (crates.io, npm, PyPI). Anything else is denied, not asked. | Not offered. |
| `full` | `--dangerously-skip-permissions`: no prompts, no sandbox. | `--dangerously-bypass-approvals-and-sandbox`: no prompts, no sandbox. |

Codex runs only on a `full` node: under its sandbox a run cannot write the clone's `.git`,
and the approvals it then asks for run outside the sandbox. Claude Code under `sandboxed`
uses `auto`; if `auto` is not available on the account, set
`permission_mode = "acceptEdits"` for Claude Code and list the extra tools a run needs in
`allow` (the Axle tools are always allowed). The Fleet page shows each node's profile in
words.

## Accounts

On a `local` or recipe node, a Claude Code or Codex run starts on a named account
([`axl account`](cli.md#axl-account)) the way `axl claude` and `axl codex` do: on the machine's default
account, with auto-switch when it is on in `~/.axl/accounts.toml`. The run log says which
account it used and when auto-switch moved it. `account = "<name>"` under
`[harness.claude-code]` or `[harness.codex]` pins every run to that account (`default` is
the harness's normal login) and turns auto-switch off for it; a pin that names no account
fails the run. The node's sign-in check, and so `needs_login`, is the one of the account the
next run uses. A run on a vault API key keeps the key and uses no account. Docker and
Kubernetes runs have no accounts.

With named accounts, a `local` node's heartbeat and claims name the account the next run
would start on, as an opaque reference (a hash, never the account's name or login). The
subscription gate (below) then judges that account's own readings: a newer reading of
another account on the node neither holds nor releases it, and no fresh reading of it does
not hold. When the selection changes (a pin, a new default, auto-switch moving off a spent
account) the next heartbeat carries it. A node without named accounts, or one running an
older `axl`, or any recipe, Docker or Kubernetes node, names no account: its harness readings gate it while only one account has a
fresh reading, and with several it is not held. A run on a vault API key is never held by
subscription readings, and **Run on fleet** runs are never held.

A recipe whose target is another machine runs the harness there, so that machine needs its
own sign-in for the harness, or a vault API key bound for the run. Accounts and their
sign-ins live on the node's own machine and do not travel with the run: an `account` pin
names an account the target does not have, and the run fails. Leave the harness unpinned on
such a node. Its offer names no account, since the target picks one: the target's readings
gate the node while they come from one account.

## What a run does on the node

When the node claims a run it starts `axl node exec-run` as a child in its own session. The
claim, with the run's token, arrives on that child's standard input, never on its command
line. The executor then:

1. creates `<work_root>/<run>/` (mode 0700) with `clone/`, `tmp/` and `cfg/`;
2. asks Axle for the run's GitHub token, and clones the repository over HTTPS into `clone/`
   (`git clone --filter=blob:none`);
3. starts the harness in the clone with its standard input closed and this environment
   added: `AXL_SERVER_URL`, `AXL_TOKEN` (the run's token), `AXL_HOST` (`<node>.f<slot>`),
   `AXL_FLEET_RUN` and `AXL_FLEET_EPOCH`; with an App token also `GH_TOKEN`, a git
   credential helper (`axl node git-credential`, set through `GIT_CONFIG_*`, never in
   `.git/config`) and a `gh` wrapper first on `PATH` that refreshes the token;
4. sends the harness's output to Axle in batches, with the run's token and GitHub token
   masked, and keeps the last 16 KiB for the run page;
5. when the harness exits, reports the exit code, the summary (Claude Code's final result,
   Codex's last message), the branch and commit it left, and whether its login failed;
6. removes `tmp/`, `cfg/` and `axle/` (the run's [skills](#skills-and-plugins-on-a-run)).
   The clone is kept for the
   `fleet.keep_workdir_hours` setting, then removed.

Claude Code starts with `--mcp-config <cfg>/mcp.json --strict-mcp-config`: only the Axle
server, run by the node's own `axl`, and none of the user's other MCP servers. Both
harnesses otherwise use the machine's own configuration (its plugins, `CLAUDE.md`,
`AGENTS.md` and hooks), as a second interactive session on that machine would.

### Skills and plugins on a run

Before the harness starts, the executor asks Axle for the run's bundle
(`POST /v1/fleet/runs/{id}/bundle`, with the run's token): what a session in the run's
project is given.

- **Instructions.** The composed [agent context](concepts.md#agent-context) text (the
  owner's and the project's `agent.instructions`, then the skill list), as `GET /v1/context`
  composes it for a session, without plugin questions. Claude Code gets it with
  `--append-system-prompt-file <cfg>/instructions.md`; Codex ahead of the run's prompt.
- **Skills.** For Claude Code each served skill is written as files under
  `<work_root>/<run>/axle/.claude/skills/<name>/` (its `SKILL.md` and other files, each
  framed as its source's words, as `skill_get` serves them), and that folder is added with
  `--add-dir`. A skill whose name the MCP Skills extension refuses (it must be lowercase)
  is left out of the folder; `skill_get` still serves it. Codex loads skills with the axle `skill_get` tool. When a source's commit is
  not read yet (after a server restart), Axle waits up to 12 seconds for the read; past that
  the run starts without that source's skills, its log says which, and `skill_get` serves
  them once the read is done.
- **Plugins.** For each workspace source the owner set to **Install on fleet runs**
  (`auto_install`, [sources](sources.md#installing-expected-plugins)), a Claude Code run first
  runs `claude plugin install <plugin> --marketplace <owner/repo>#<commit> --scope user --json`
  with `CLAUDE_CODE_PLUGIN_CACHE_DIR=<run>/tmp/plugins` and a private `HOME` and
  `CLAUDE_CONFIG_DIR` under `tmp/`, so nothing in the machine's own Claude Code settings
  changes. It reads the installed `gitCommitSha`: if it is not the approved commit (or an
  approved external entry's), or the install fails, the run fails with the reason and the
  harness never starts. The installed plugin loads for this run only (`--plugin-dir`). Codex
  runs install no plugins. Each install may take up to 5 minutes; the daemon's heartbeat keeps
  the run's lease meanwhile, as it does for the whole run.

`axle/`, like `tmp/` and `cfg/`, is removed when the run ends. A server older than this
release has no bundle route: the run goes on without instructions, skills or plugins.

Commits use the machine's git identity. With an App token, the pull request's author is the
GitHub App.

**The Codex profile.** For Codex the daemon writes `~/.codex/axl-fleet.config.toml` (or
under `CODEX_HOME`), which every Codex run starts with (`codex exec -p axl-fleet`): it runs
the Axle MCP server with this node's `axl`, forwards the run's variables to it, and allows
network access. Interactive Codex sessions never load it. `axl uninstall` removes it.

**Stopping.** A cancelled run, one past its time limit, or one Axle no longer counts as this
node's (`run_lost`) is stopped with `SIGTERM` to its whole process group, then `SIGKILL`
after 10 seconds. When the daemon itself stops, its runs stop with it; Axle then retries
them once their lease lapses.

A lost run may be re-queued up to the project's `fleet.max_retries`, with a hard limit of
three total attempts in one retry chain. Agent-reported failed results do not start a retry
chain; only a lost lease is retried.

## Executors: local, Docker, Kubernetes or a recipe

`executor` in `node.toml` says where a node runs each run:

| `executor` | Where a run runs |
|---|---|
| `local` (default) | A child process on the node, as above. |
| `docker` | A disposable container per run, from the `[docker]` image. |
| `k8s` | A locked-down pod per run, from the `[k8s]` image, made with `kubectl`. |
| any other name | The owner's own scripts in `[recipe.<name>]` make and remove an environment per run. |

Only whoever can write `node.toml` defines an executor: a project, a run or a repository
file can only select a node (by [name or labels](#placement-which-node-takes-a-run)). A node
reports the label `executor:<name>` for any executor but `local`, and the Fleet page warns
that its scripts run with the rights of the user who runs `axl node`. Restart the node
service after changing it.

### Docker

```toml
executor = "docker"

[docker]
image = "axl-fleet:latest"
server_url = "http://host.docker.internal:7420"  # the server as a container reaches it; default server_url
network = "axl-egress"                           # optional; default Docker's bridge network
memory = "8g"                                    # optional
cpus = "4"                                       # optional

[docker.login]
claude_token = "~/.axl/logins/claude-oauth-token"
codex_auth = "~/.codex/auth.json"
```

**Before the first run**, sign in once for the containers:

1. Run `claude setup-token` on the node and save the token it prints in a file only you can
   read:

   ```sh
   mkdir -p ~/.axl/logins
   (umask 077; pbpaste > ~/.axl/logins/claude-oauth-token)   # or paste it with an editor
   ```

   The token is long-lived and inference-only. A container cannot read the macOS Keychain,
   where Claude Code keeps its usual login.
2. For Codex, sign in on the node with `codex login`; `codex_auth` names its `auth.json`.
3. Build the image with [`examples/fleet-image/Dockerfile`](../examples/fleet-image/Dockerfile).
   It needs the harness CLIs, `git`, `ca-certificates` (Codex cannot reach OpenAI without
   them) and the **same `axl` version as the node**: a node whose image has another `axl`
   offers nothing. Rebuild it after every `axl` upgrade.

Each run is `docker run --rm -i --init`, named `axl-run-<run>` and labelled
`axl.run=<run>` and `axl.node=<node>`:

- **Locked down:** your uid and gid (not root), `--cap-drop ALL`,
  `--security-opt no-new-privileges`, `--pids-limit 4096`, a tmpfs home. Never
  `--privileged`, never the Docker socket.
- **Mounts:** the run directory (read-write, at the same path) and the two login files,
  each **read-only**. A login file that does not exist is not mounted. axl passes the paths
  to Docker and never opens the files; whole login folders are never mounted.
- **Logins inside:** the container reads the Claude token from its file into
  `CLAUDE_CODE_OAUTH_TOKEN` (never `docker run -e`, which `docker inspect` would show), and
  copies `auth.json` into a tmpfs `CODEX_HOME`. A login refreshed inside a container is
  never written back to the node.
- **The container is the sandbox:** the run inside is `full` (no prompts), so a
  `sandboxed` Docker node offers Codex too. The claim, with the run's token, goes in on the
  container's standard input.
- **Stopping:** `SIGTERM` to the `docker run` client, which passes it to the container
  (`--init` makes Codex honour it), then `docker rm -f` after 10 seconds. After every run
  the node runs `docker rm -f` too.
- **8-hour limit:** the node stops a container run 8 hours after it started and fails it, so
  no run outlives the mounted logins' access tokens.
- **After a crash:** at start-up the node removes every container labelled with its name.
- **Egress:** without `network` a container reaches the internet and your LAN. Create a
  Docker network with the egress you want and name it in `network`.

A run in a container clones with its GitHub App token only: without one, it has no git
credentials and can clone public repositories only. The node probes the image (its
harnesses' `--version`) every 5 minutes; pull or build the image before you start the node.

### Kubernetes

```toml
executor = "k8s"

[k8s]
namespace = "axl-runs"
image = "ghcr.io/reyemtech/axle-runner:X.Y.Z"   # optional; default the node's own axl version
context = "prod"                 # optional; default kubectl's current context
server_url = "https://axle.example.com"          # the server as a pod reaches it; default server_url
cpu = "2"                        # limits; these are the defaults
memory = "4Gi"
ephemeral_storage = "20Gi"
workdir_size = "10Gi"            # sizeLimit of the run's /work emptyDir
runtime_class = "gvisor"         # optional runtimeClassName
active_deadline_secs = 28800     # optional; default 8 hours, also the node's run limit
```

**The image.** Every release publishes `ghcr.io/reyemtech/axle-runner:<version>` (and
`:latest`) for linux/amd64 and linux/arm64, with an SBOM, provenance and a GitHub
attestation like the server image. It holds the release's `axl`, Claude Code, Codex, `git`,
`ca-certificates` and `kubectl` (the node Deployment runs the same image), runs as uid and
gid 10001 and writes only to its home (`/home/axl`) and `/tmp`, which the pod mounts as
emptyDirs. Leave `image` unset and the node uses the tag of its own `axl` version, so the
image always matches the node. Never use `:latest` there: a node whose image has another `axl`
offers nothing.

For extra toolchains, build your own image `FROM` it at the node's version, install what you
need as root, then switch back to uid 10001 and set `image` to it:

```dockerfile
FROM ghcr.io/reyemtech/axle-runner:X.Y.Z
USER root
RUN apt-get update \
    && apt-get install -y --no-install-recommends python3 golang \
    && rm -rf /var/lib/apt/lists/*
USER 10001:10001
```

Install into the image, not the home: the home is an empty emptyDir in every pod. Rebuild
it after every `axl` upgrade.

A k8s node runs on **provider API keys only**: nothing is mounted from the node, and there
is no sign-in. It reports every harness its image answers as `needs_login`, so Axle gives
it a run only when a [vault API key](#provider-credentials-and-subscription-sign-in) is
bound to that harness; the run fetches the key from the server once it is claimed. That
fetch needs **https** off loopback: a node whose pod server URL is plain `http` on another
host fails at start with "k8s runs fetch their API key from the server; use the server's
https URL (AXL_PUBLIC_URL)". A loopback `server_url` (a pod's loopback is the pod itself)
needs `[k8s] server_url`.

Each run is one `kubectl` call, which the node's own kubeconfig authorizes:

```sh
kubectl --context <ctx> -n <namespace> run axl-run-<run> --image=<image> --restart=Never \
  --rm -i --quiet --labels=axl.run=<run>,axl.node=<node> --overrides=<pod>
```

- **The claim on stdin:** the container has `stdin` and `stdinOnce` set and runs
  `axl node exec-run` directly (no shell: Kubernetes rewrites `$(VAR)` and `$$`). kubectl's
  exit code is the pod's: 0 once the run reported its end, else the run fails with that
  code (137: killed for memory, the deadline or disk use).
- **Locked down:** uid and gid 10001 (`runAsNonRoot`), all capabilities dropped,
  `allowPrivilegeEscalation: false`, a read-only root filesystem, `RuntimeDefault` seccomp,
  no service account token (`automountServiceAccountToken: false`) and
  `shareProcessNamespace: true` (so `SIGTERM` reaches the harness). The run directory is an
  emptyDir at `/work` with `workdir_size` as its limit; the home and `/tmp` are emptyDirs
  too. No secret is in the pod spec, its env or a Kubernetes Secret.
- **The pod is the sandbox:** the run inside is `full` (no prompts).
- **Stopping:** a signal to `kubectl` leaves the pod running, so on a cancel, at the run
  limit and after every run the node runs `kubectl delete pod axl-run-<run> --wait=false`;
  the pod's 10-second grace does the rest. `activeDeadlineSeconds` stops a pod the node
  lost track of.
- **After a crash:** at start-up the node runs `kubectl delete pod -l axl.node=<node>`.
- **Probing** starts a pod per harness (about 2 s each, at most 2 minutes), so the node
  probes every 30 minutes, not every 5, and only while it has no runs. Push the image
  before you start the node.

The node's ServiceAccount (or user) needs this Role in the namespace, and nothing more:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: Role
metadata:
  name: axl-node
  namespace: axl-runs
rules:
- apiGroups: [""]
  resources: [pods]
  verbs: [create, get, list, watch, delete]
- apiGroups: [""]
  resources: [pods/attach]
  verbs: [create, get]   # get: kubectl 1.30+ attaches over WebSocket first
- apiGroups: [""]
  resources: [pods/log]
  verbs: [get]           # kubectl run -i reads the logs from before the attach
```

No `secrets`, no `pods/exec`, no `events`. The measurements behind these choices are in
[the k8s executor spike](superpowers/specs/2026-12-27-k8s-executor-spike.md).

### Run a fleet node in Kubernetes

The Helm chart (`deploy/helm/axle`) can run the node itself in the cluster, beside the server
or in another release. Enroll it from any machine with `axl`, edit the `node.toml` it wrote,
and hand both files to the chart as a Secret:

```sh
axl node enroll --code <code> --name k8s-1 --server https://axle.example.com
```

```toml
# ~/.axl/node.toml: keep what enroll wrote, and add
executor = "k8s"

[k8s]
namespace = "axl-runs"           # the chart's fleetNode.runsNamespace (default: its namespace)
# no context: the node pod uses its own ServiceAccount
```

```sh
kubectl -n axle create secret generic axle-node \
  --from-file=node.toml=$HOME/.axl/node.toml --from-file=node-token=$HOME/.axl/node-token
```

```yaml
fleetNode:
  enabled: true
  existingSecret: axle-node      # required: the render fails without it
  runsNamespace: axl-runs        # optional; create it first
```

The chart then renders:

- **A Deployment** `<fullname>-fleet-node`: one replica (`Recreate`, never two at once: a
  starting node deletes every pod labelled with its name) running `axl node run` from
  `ghcr.io/reyemtech/axle-runner:<chart appVersion>` (`fleetNode.image`). `node.toml` and
  `node-token` are mounted from the Secret into `/home/axl/.axl`; the rest of the home is an
  emptyDir. The pod runs as uid 10001, `runAsNonRoot`, with a read-only root filesystem, all
  capabilities dropped and `RuntimeDefault` seccomp; `fleetNode.resources` sizes it.
- **A ServiceAccount, Role and RoleBinding**: the Role [above](#kubernetes), in the runs
  namespace, bound to the node's ServiceAccount.
- **A NetworkPolicy** (`fleetNode.networkPolicy.enabled`, on by default) on every pod
  labelled `axl.run` in the runs namespace (runs and probes): no ingress; egress to kube-dns
  on UDP and TCP 53, to the Axle server pods on TCP 7420, and to TCP 443 anywhere except
  `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `169.254.0.0/16` and `100.64.0.0/10`.
  Add rules with `fleetNode.networkPolicy.extraEgress` (appended as they are). The policy
  needs a network plugin that enforces NetworkPolicy.

**When the server's URL is this cluster's own ingress**, the runs cannot reach it with the
default policy: kube-proxy sends traffic for the load balancer's address straight to the
ingress controller's pods, whose addresses are private, and a private ingress address is
excluded anyway. Allow the ingress controller's pods, for example with ingress-nginx:

```yaml
fleetNode:
  networkPolicy:
    extraEgress:
      - to:
          - namespaceSelector:
              matchLabels:
                kubernetes.io/metadata.name: ingress-nginx
            podSelector:
              matchLabels:
                app.kubernetes.io/name: ingress-nginx
        ports:
          - protocol: TCP
            port: 443
```

A change to `node.toml` takes a new Secret and a restart of the Deployment
(`kubectl rollout restart deploy/<fullname>-fleet-node`).

### Recipes

```toml
executor = "vm"

[recipe.vm]
create = "my-vm create --name axl-$AXL_FLEET_RUN"   # its first output line is the target
start = 'ssh "$AXL_RECIPE_TARGET" axl node exec-run --run "$AXL_FLEET_RUN"'
destroy = 'my-vm delete "$AXL_RECIPE_TARGET"'
create_timeout_secs = 600                            # default 600
destroy_timeout_secs = 600                           # default 600
max_session_minutes = 480                            # optional: the node stops a run after this
idle_stop = false                                    # provider capability, reported only
persist_on_stop = false                              # provider capability, reported only
memory_pause = false                                 # provider capability, reported only
suspend = 'my-vm pause "$AXL_RECIPE_TARGET"'         # optional; paired with resume
resume = 'my-vm resume "$AXL_RECIPE_TARGET"'

[[recipe.vm.harnesses]]
name = "claude-code"
version = "2.1.351"
login = "ok"                                         # or "needs_login"
```

Each script runs with `sh -c` as the node's user, with `AXL_FLEET_RUN`, `AXL_RUN_DIR`,
`AXL_RECIPE_TARGET` (empty before `create`) and `AXL` (this `axl`) in its environment;
axl never splices a value into the script text. Only `start` is required.

1. Before `create`, the node writes `<work_root>/.journal/<run>.json` (0600: the run, the
   recipe, the target and the process groups; no token, no script text).
2. `create` runs in its own process group, journaled before the script starts. The first
   line it prints is journaled as the target at once, so `destroy` gets it even when
   `create` then fails, times out or is stopped. Past `create_timeout_secs` the group is
   killed and the run fails with the reason.
3. `start` gets the claim, with the run's token, on its standard input: pass it through to
   `axl node exec-run` in the environment (`ssh` does), never into a file or argv. The
   environment needs `axl`, `git` and the harness. If `harnesses` is declared, Axle offers
   exactly those remote harnesses and uses their declared version and login state; keep them
   accurate so server-side minimum-version, sign-in and vault checks stay effective. Names are
   `claude-code` or `codex`, versions must meet Axle's minimum, and login is `ok` or
   `needs_login`. Without a declaration, the node probes harnesses installed on its own host.
   `start` must exit with `exec-run`'s status (`exec` and `ssh` do): `exec-run` exits 0
   only once it reported how the run ended, and 3 when it could not, in which case the
   node reports the run as crashed.
4. `destroy` runs on every path: after a finish, a failed or timed-out `create`, a cancel,
   the run limit, and the daemon stopping. If the node itself died, the next start stops
   the leftover process groups (a running `create` gets `SIGTERM`, then `SIGKILL` after
   10 seconds) and runs `destroy` with the journaled target. A failed
   `destroy` keeps the journal entry and retries in the background after 5, 10, 20 seconds and
   so on, capped at five minutes. Retry count and next due time survive restarts; `axl node
   status` shows them. Make `destroy` idempotent because a timeout or crash can leave its result
   unknown.

`idle_stop`, `persist_on_stop` and `memory_pause` describe what the provider supports. Paired
nonblank `suspend` and `resume` scripts advertise those hooks as available. Axle reports these
capabilities in `axl node status` but does not invoke the hooks or infer idleness.

## Run a task on the fleet

The task page's **Fleet** panel lets you choose a harness and queue the task with **Run on
fleet**. A matching node claims it, clones the repository, and starts the harness; the
action opens the run detail page. The project's `fleet.default_harness` setting selects the
initial harness.

The panel explains when a task cannot run, such as when it is already queued or running, an
agent currently holds it, no node offers the selected harness, or the project has no GitHub
repository. A task held by an ended fleet run can offer **Run follow-up** to queue another
run on that task. Fleet activity appears in the task's history and raises notices in
**Needs you**.

## Placement: which node takes a run

A run may carry a selector: a node name, a list of labels, or both. Only a node whose name
matches and whose labels include every listed label claims it; a run without a selector goes
to any node that offers its harness. The node reports its labels from `node.toml`
(`labels = [...]`) on every heartbeat.

- The **Run on fleet** form has optional **Node** and **Labels** fields (labels comma or
  space separated). Left blank, the project's [`fleet.node` and
  `fleet.labels`](configuration.md) apply; filled in, the form wins. In Settings,
  `fleet.labels` is a list editor, one label per line, checked line by line.
- An automatic follow-up goes to the fleet only when a node matches the project's
  selector; otherwise it takes the subtask path.
- A lost run's retry, and **Retry** on a run, keep its selector.
- A label `executor:<name>` names the node's executor (`local` without one). The Fleet page
  shows it, and for any executor but `local` warns that the node's scripts run with the
  rights of the user who runs `axl node`.
- A queued run that no node matches waits with the reason "No node matches its selector
  (labels gpu)" on the Fleet page and, after `fleet.unclaimed_alert_minutes`, in Needs you.

During a rolling upgrade a replica still on an older release ignores selectors, so a node
it serves may claim any run.

## Automatic dispatch

With `fleet.auto_dispatch` on for a project (off by default) and the project's
`work.autonomy` set to `pickup` or `chain`, autonomy queues fleet runs itself. When its pick
up pass offers a sitting task and no idle session of the project can take it, it queues a
run on the project's `fleet.default_harness` instead (requested by `axle`, reason
`autonomy`). Nothing else changes: the run is held by exactly autonomy's gates.

A task's eligibility holds too: a task pinned to a harness runs on that harness, and only
when a node offers it; a task pinned to a host runs only on the node of that name (the run
carries it as its node selector). Otherwise the task is not queued.

- Autonomy off or `resume`, wake-ups paused and quiet hours queue nothing.
- An API budget hold on the project (`work.autonomy_daily_budget`, the owner-wide budget,
  unpriced API usage) queues nothing.
- A node must be active, online, match the project's `fleet.node` and `fleet.labels` (the run
  carries that selector) and offer the harness signed in or on a bound vault API key. Its
  account readings (host = the node's name, or `<node>.f<slot>` as its runs report them) go
  through the same subscription gate as sessions, for the account the node names ([Accounts](#accounts)): a reading at or
  above `work.autonomy_limit_percent` holds it; no reading does not. A node is checked again when
  it claims: a node held for a harness takes no autonomous run on it (the owner-level
  `work.autonomy_limit_percent` applies there), while your own **Run on fleet** runs still go.
  A harness signed out on the node runs only on a vault API key, which the node's
  subscription does not govern, so neither check holds it. A signed-in harness stays under
  both checks, with or without a bound key.
- Autonomy queues no more runs than the kept nodes have capacity for, counting the scope's
  live runs, and at most `work.autonomy_max_nudges` runs of one task a day.
- The task's sit time and offer backoff are pick up's own.

A task never goes to a session and a run at once. A task routed to an idle session is not
queued; a task with a live run is not offered to sessions (and no other session may claim
it); a task a session is reserved for (a wake about to claim it) is not queued; and a task has
at most one live run.

A deployment that embeds Axle can cap concurrent runs per scope through a fleet policy
([Fleet policy](embedding.md#fleet-policy)); a self-hosted server has no limit.

## Provider credentials and subscription sign-in

Provider API keys can be stored in the server-side Fleet vault. Axle seals each key with
`AXL_SECRET_KEY`; the key value is write-only in the UI and is delivered to a matching
run only after the run has been claimed. The node receives it for that run and passes it
only to the selected harness. Provider, model and endpoint settings are configuration, not
secret values. A missing `AXL_SECRET_KEY` disables API-key vault storage and delivery.
A harness with an active API key bound to it (for that node or any node) takes runs on that
node even when it is not signed in there: the key is its sign-in for the run. Automatic
dispatch, follow-up runs and the waiting reason count it as ready too, and **Needs you**
shows no "Sign in" card for it. Without `AXL_SECRET_KEY` the server cannot open a bound key,
so no key counts: a signed-out harness needs sign-in, nothing is queued for it, and a
signed-in one runs on its sign-in without asking for the key. A key
bound only to another node leaves this node's harness at "Needs sign-in", and its node card
says "API key bound to another node". Masking covers
a credential file line by line and as the harness's JSON output escapes it, so a run that
prints the file does not log its secrets.

Subscription sign-in stays on the tenant's own node and inside the unmodified harness.
Axle does not read, copy, store, refresh, relay or proxy Claude.ai subscription tokens or
session credentials. It does not collect browser/device login output. To sign in again,
use the harness's native login command on that node, then check `axl node status`; Axle can
show the node and harness status and instructions without receiving credential contents.
The same local-login boundary applies to other consumer subscription credentials.

The API-key vault does not manage subscription sign-in. A harness may already be signed in
locally on a tenant node; that account state stays in the harness and is not copied into a
run or sent to the server. A login failure can mark the node and harness as needing sign-in;
Axle does not attempt an account refresh or transfer a sign-in between nodes.

## Run detail page

A run page (`/ui/runs/{id}`) shows the run state and outcome, task, node, harness, attempt,
requester, timing, branch and any pull request. While a run is live, the page refreshes
every five seconds. It also displays the event history, summary or error when available,
and node and harness log output.

You can cancel a live run or retry an ended run with the same harness. A retry is a new
attempt linked to the previous run. Runs can end successfully, fail, time out, be cancelled,
or be lost when a node stops reporting. Retry limits and runtime limits are set per project
in [Configuration](configuration.md#fleets).

Agents read the same record with the [`run_context`](mcp-tools.md#run_context) MCP tool, by
run id, `run-` short id or task, to continue a run's work in their own session.

## Removing a node

`axl uninstall` on a node drains it, waits for its runs to finish (`--force` stops waiting),
then removes the node service and the Codex fleet profile. `axl service uninstall --node`
removes only the service. **Remove** on the Fleet page revokes the node's token on the
server.

## Troubleshooting

- **Needs sign-in.** A run found the harness signed out (or its key refused): the node stops
  offering that harness and checks again every 5 minutes. Sign in on the node
  (`claude auth login`, `codex login`); Needs you says which node and harness.
- **A harness is missing on the Fleet page.** The node offers only harnesses it finds on the
  service's `PATH` at the supported versions, and Codex only on a `full` node. Check
  `axl node status`, then reinstall the unit from a shell whose `PATH` finds the harness
  (`axl service install --node`).
- **"using this machine's GitHub credentials"** in a run's log: Axle had no App token for
  the run (no `AXL_SECRET_KEY`, a PAT write credential, or no installation covering the
  repository), so `git` and `gh` used the node's own login.
- **`run_lost`.** The node stopped reporting (asleep, offline) long enough for the lease to
  lapse, or the run was cancelled. The node stops the run when it hears this; Axle retries
  it as the project's `fleet.max_retries` allows.
- **A Docker node offers nothing.** Its log says why: the image's `axl` differs from the
  node's (rebuild the image), or `docker` is not on the service's `PATH`. A harness shows
  "needs sign-in" when its `[docker.login]` file is missing.
- **"stopped at this node's run limit".** A container run reached 8 hours, or a recipe run
  its `max_session_minutes`.
- **The daemon's log.** `axl service logs --node`, or `~/.axl/logs/node.log`.
