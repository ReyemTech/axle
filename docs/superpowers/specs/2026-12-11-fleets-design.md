# Fleets: machines that run a project's tasks on demand

Status: design, for the owner's approval · Task: axl-96f3ffa2 · 2026-12-11

Plan: not written yet. Each rollout phase below gets its own plan in
`docs/superpowers/plans/` before it is built.

Markers used in this document:

- **Owner's decision**: decided by the owner; not open for the builder to change.
- **Proposal**: the author's call on a question the owner raised. The owner can change it.
- **Author's call**: a smaller choice the author settled so the plan can be written. The
  builder may change it with a note in the plan.

## Intent and why

Today a project's work happens only if someone already has a harness session open for that
project. A task sits `open` until a human starts Claude Code, Codex or OpenCode in the right
repository on some machine. Autonomy (`docs/concepts.md`, "Autonomy") can nudge and route
work to **idle sessions that already exist**; it cannot start one. A machine that is on, has
the harness installed and logged in, but has no open session for that project, does nothing.

**Fleets** let registered machines (**nodes**) start a harness on demand to run one task of
a project, then exit. The human (or autonomy) asks for a **run**; a node with capacity and
the right harness claims it, clones the repository, starts the harness headless, and the
harness does the work through the normal Axle flow: `task_claim`, a worktree, a PR,
`task_complete`. The run reports how it ended.

The same machinery is the product upsell for the hosted service: **hosted runners** are the
same node daemon run by the provider in Kubernetes, one container per run.

### Owner's decisions (recorded as given)

1. **Problem.** Work only happens when a session is already open. Fleets let registered
   machines spawn a harness on demand to run a project's task.
2. **Tenancy.** It must be extensible for the SaaS and hosted tenants. Monetization: upsell
   hosted runners; tenants can also connect their own nodes within per-tier limits.
   Self-hosted owners connect their own nodes too.
3. **Approach A** (over B, push to node, and C, GitHub Actions or Kubernetes Jobs dispatch):
   a pull-based node daemon. Nodes hold an outbound connection to Axle (SSE or long-poll;
   works behind NAT), claim runs (task × node × harness) from a run queue, clone the repo
   with the tenant's GitHub App installation token, spawn the user-chosen harness, the
   harness works through the normal `axl` bridge and MCP flow, and the run reports back.
   Hosted runners are the same daemon in Kubernetes, one container per run.
4. **Packaging.** Split the client from the server: a thin `axl` (bridge, hook, CLI, node
   daemon; no database, UI or engine) and `axl-server`. Existing deployments must not break:
   `axl serve` keeps working by delegating to `axl-server` when present; the Docker image,
   the Helm chart and Homebrew ship both.
5. **Credentials** are chosen per tenant (optionally per node or harness): a subscription
   login or an API key. Self-hosted nodes may use subscriptions. Hosted runners use a BYOK
   API key, or tokens sold by the provider with a margin (metered). Re-auth when a
   subscription's tokens expire must be designed.
6. **Run mode: fire and forget** (claim → work → PR → exit). Live attach is out of scope;
   live sessions already attach through MCP and the plugin.
7. **"Bring that context."** An open agent can make an MCP call to pull a fleet run's
   context into its own session.

Answers to the design's open questions (owner, 2026-12-11):

8. **Follow-up runs follow autonomy.** When the project's autonomy (`work.autonomy`, set per
   project or as the owner's default for the scope) is on, follow-up runs are dispatched
   automatically, as autonomy dispatches work. When it is off, Axle asks with a **Run
   follow-up** card. No separate fleet knob unless an override turns out to be needed.
9. **Unattended permissions:** `sandboxed` by default, `full` as an opt-in per node.
10. **Subscription terms:** the owner or legal checks the Anthropic and OpenAI terms before
    phase 6. Until the terms say otherwise, a subscription credential runs only tasks
    requested by its owner.
11. **Provider-sold tokens: BYOK first.** Hosted runners launch with BYOK only; the metered
    gateway comes later. The design must cover Anthropic, OpenAI and Google, plus
    OpenRouter, AWS Bedrock, Azure OpenAI / Foundry and GCP Vertex AI, both as BYOK
    credential kinds and as targets of the later gateway, and say per harness how each is
    configured.
12. **Automatic dispatch uses exactly autonomy's rules.** It is not a separate policy: the
    same mode, budgets, 80% subscription limit, quiet hours and caps; no fleet-specific
    gates.

## Goals

- **G1.** A task can be run without anyone opening a session: from the task page, from the
  board, or by autonomy when a project's setting allows it.
- **G2.** Nodes connect outbound only. A node behind NAT, a laptop, a CI box and a hosted
  pod use the same protocol.
- **G3.** One run uses the normal Axle flow end to end. The server does not learn a second
  way of doing work: the run's harness claims the task, declares paths, opens the PR and
  completes, as an interactive session would. Delivery stages, review rounds and the board
  work unchanged.
- **G4.** Tenant isolation holds for nodes as it does for agents: a node acts in the scopes
  its token is granted, and nothing else.
- **G5.** Secrets live in one place (the server's vault) and reach a node only for the run
  that needs them, for as long as it needs them.
- **G6.** The SaaS adds tiers, hosted capacity and billing through the existing embedding
  seams (`ServerBuilder`, `LifecyclePolicy`, jobs), not by forking.
- **G7.** `axl serve` deployments, launchd and systemd units, the Docker image and the Helm
  chart keep working across the client/server split with no change by the operator.

## Non-goals

- **Live attach** to a running fleet run (owner's decision 6). `run_context` gives the
  context after the fact, and while it runs as a snapshot.
- **Interactive prompts during a run.** A run never waits on a terminal. Anything that needs
  the human becomes a blocked task (`waiting_on: human`) and the run exits.
- **Windows nodes** in the first phases (author's call). The daemon spawns processes, writes
  0600/0700 temp files and relies on POSIX process groups to kill a run's whole tree; macOS
  and Linux only. Windows comes when a user asks, with a job-object executor.
- **Push to nodes** (approach B) and **GitHub Actions / Kubernetes Job dispatch from the
  server** (approach C) as the main path. C reappears only as the hosted runner's executor,
  behind the same pull protocol.
- **A general job runner.** Runs execute one harness on one task. No arbitrary commands,
  no build farm, no cron.
- **Auto-scaling self-hosted nodes.** The owner's nodes are as many as the owner starts.
  Only hosted capacity scales, and only inside the SaaS.
- **Billing itself** (invoices, payment). Axle records metered units and exposes them; the
  SaaS bills.
- **A second forge.** GitHub only, as today; the clone credential comes through the
  existing `GithubCredentials` seam, so another forge fits later.

## Anti-goals (must never happen)

- A node that can read another tenant's code, tasks, runs or secrets.
- Tenant secrets (provider keys, subscription tokens, GitHub tokens) at rest on a node
  beyond the life of the run that fetched them. The node's own enrollment token is the
  one credential a node keeps (as `~/.axl/token` today); it grants nothing outside its scope
  and is revocable.
- A consumer subscription (Claude Pro/Max, ChatGPT Plus/Pro) running on provider-operated
  hosted runners. See "Risk: subscription terms".
- The provider's own API key reaching a tenant's container (provider-sold tokens go through
  a metering gateway; see "Billing and metering").
- Breaking an existing `axl serve` deployment, unit file, Docker entrypoint or Helm release.
- A fleet run that takes a task from a live interactive session, or two runs for one task.
- A hook or bridge that blocks a harness because the fleet is down (hooks stay fail-open).

## Constraints

From `AGENTS.md` and `docs/architecture.md`:

- **Two stores, one behaviour.** Every new store method has a SQLite and a Postgres body,
  a `metered.rs` delegate, a `pausing_store.rs` delegate and a `store_matrix!` test. Guarded
  changes (run claim, run lease renewal, credential lease, task reservation for a run) are
  one statement or transaction whose `WHERE` is the rule. Time comes from `src/clock.rs`.
- **Migrations** named `YYYYMMDDHHMM_name.sql`, the same file in `migrations/sqlite/` and
  `migrations/postgres/`. Every new table is scoped: `scope_id NOT NULL`, the two SQLite
  triggers, forced row-level security with the `axl_scope` policy on Postgres, an index
  leading with `scope_id`, composite foreign keys, and a place in `store::PURGE_ORDER`.
- **Store area.** Fleets are a new area, `fleet`: `src/store/fleet.rs` (shared types),
  `src/store/{sqlite,postgres}/fleet.rs` (bodies), tests in `tests/store_fleet.rs`, UI tests
  in `tests/ui/fleet.rs`.
- **History is append-only.** Runs are never deleted while their scope lives; a retry is a
  new run row. Run logs age out under a retention setting, like the engine's logs.
- **Identity is never a tool argument.** A run's harness reaches Axle through the normal
  bridge with identity headers. `run_context` takes a run or task id, never "who I am".
- **Hooks and bridge are fail-open.** The node daemon is not a hook; it may fail closed
  (refuse a run) but must never affect interactive sessions on the same machine.
- **UI rules.** Server-rendered askama plus htmx, strict CSP, CSRF on every POST, `DESIGN.md`
  components and `PRODUCT.md` rules (no glyph or colour carries meaning alone; light and dark).
- **Single replica today.** The event bus, UI sessions and rate-limit buckets are in
  process. Horizontal scaling (HS 2–9: `LeaderLease`, `AXL_ROLE`, the cross-replica event
  relay, PR #273) is planned. Everything here must work on one replica and must not get
  worse with several: SSE to nodes is only a hint, the run queue is durable and claimed with
  guarded SQL, and the scheduler's timed work (lease expiry, retries) is guarded and safe to
  repeat, so it can run as a plain loop now and a once-per-cluster job later.
- **Embedding seams are not on `main` yet.** `ServerBuilder`, `LifecyclePolicy` and
  `WakeChannel::Extension` are designed in
  `docs/superpowers/specs/2026-12-10-server-builder-embedding-design.md` (task axl-5cf4f0e1)
  and not built. Phases 1–4 below do not need them; phases 5–6 do.
- **Docs in the same change.** `docs/cli.md`, `docs/configuration.md`, `docs/mcp-tools.md`,
  `docs/web-ui.md`, `docs/http-api.md`, `docs/security.md`, `docs/architecture.md`, and a new
  `docs/fleets.md`.

## Approaches considered

| Approach | For | Against |
|---|---|---|
| **A. Pull-based node daemon** (owner's pick) | Outbound only: works behind NAT, home routers, corporate proxies. Same code for self-hosted and hosted. Claims are guarded SQL like task claims, so a race has one winner. The server never needs network reach or credentials into a node. Nodes can be added with the enrollment flow Axle already has. | A daemon to install and keep running per node. A held connection per node (cheap with SSE; already done per bridge). |
| **B. Push to node** (server calls an agent on the node) | The server decides placement directly. | Needs inbound reach into every node (NAT, firewalls, TLS on each node), a listener on user machines, and credentials for the server to call them. Two code paths for self-hosted vs hosted. |
| **C. Dispatch to GitHub Actions or Kubernetes Jobs** | No daemon; capacity from someone else. | Ties execution to a forge's CI or to a cluster the tenant must expose. Subscription logins cannot live in CI runners. Startup is slow (minutes), logs live elsewhere, and self-hosted owners without Kubernetes get nothing. |

**Owner's decision: A.** It is the only option that serves a laptop, a tenant's own box and
the provider's cluster with one protocol, and it keeps credentials flowing outward from the
server only to a caller that proved it holds the run. C survives inside A: the hosted runner
controller is a node whose executor creates a pod instead of a process.

## Design

### Vocabulary

- **Node**: a machine enrolled to run fleet work in **one** scope, or a hosted pool (one
  node row per scope it serves; see "Hosted runner controller").
  It has a name, an ownership (`tenant` or `hosted`), the harnesses it offers, and a
  capacity (how many runs at once).
- **Fleet**: the nodes of one scope.
- **Run**: one attempt to work one task on one node with one harness. A run has a lease.
  A retry is a new run.
- **Run queue**: the `fleet_runs` rows in `queued` state, claimed by nodes.
- **Hosted runner**: a run executed by the provider's controller in a fresh container.

### Components

```mermaid
flowchart LR
    subgraph server["axl-server"]
        RQ[("fleet_runs<br/>fleet_nodes<br/>fleet_credentials")]
        SCH["Scheduler job<br/>(lease expiry, retry, dispatch)"]
        NAPI["/v1/fleet/*<br/>node endpoints"]
        VAULT["Credential vault<br/>(sealed under AXL_SECRET_KEY)"]
        MCP["/mcp<br/>+ run_context"]
        UI["/ui fleet pages,<br/>Needs you"]
    end
    subgraph node["Tenant node (axl node)"]
        D["node daemon"]
        R["run executor<br/>clone, secrets, spawn"]
        HB["harness (headless)<br/>+ axl bridge + hooks"]
        D --> R --> HB
    end
    subgraph k8s["Hosted (SaaS cluster)"]
        CTL["controller<br/>(axl node --executor k8s)"]
        POD["run pod<br/>axl node exec-run"]
        CTL --> POD
    end
    D -- "SSE hint + claim, heartbeat" --> NAPI
    R -- "secrets, git token, report" --> NAPI
    HB -- "MCP, hooks (run token)" --> MCP
    CTL -- "SSE hint + claim" --> NAPI
    POD -- "secrets, report, MCP" --> NAPI
    NAPI --> RQ
    SCH --> RQ
    VAULT --> RQ
```

1. **Client/server split** (phase 1): `axl` and `axl-server`.
2. **Node daemon** (`axl node`): enrollment, heartbeat, the claim loop, the run executor.
3. **Run queue and store area** `fleet`: nodes, runs, run events, run logs, credentials,
   credential bindings.
4. **Scheduler**: who may claim which run, lease expiry, retries, automatic dispatch.
5. **Credential vault**: sealed per-scope credentials, bindings, per-run delivery,
   rotation write-back, expiry and re-auth.
6. **Hosted runner controller**: the same daemon with a Kubernetes executor, in the SaaS.
7. **`run_context` MCP tool**.
8. **UI**: Fleet page (nodes, runs), run on the task page, Needs you cards.

### 1. Client/server split

**Owner's decision**: a thin `axl` (bridge, hook, CLI, node daemon) and `axl-server`
(serve, migrate, the UI, the engine, the database).

**Author's call: two features, and a thin package for the thin binary.**

- `axle-mcp` gets two Cargo features: `client` (bridge, hook, CLI, node daemon, `src/client`,
  `src/usage` collection) and `server` (`src/http`, `src/ui`, `src/store`, `src/service`,
  `src/delivery`, migrations, askama, sqlx). Default features are both, so the library the
  SaaS embeds and `cargo install axle-mcp` behave as today. `axle-mcp` builds the
  `axl-server` binary (and, for compatibility, a full `axl`).
- A second package in a new Cargo workspace, `crates/axl` (package `axl`), builds the thin
  `axl` binary from `axle-mcp` with `default-features = false, features = ["client"]`, so it
  links no sqlx, askama or migrations. dist lists both packages. The builder verifies that
  dist builds each package separately (feature unification in one `cargo build
  --workspace` would pull `server` into the thin binary); CI asserts with `cargo tree -p axl
  -e normal` that the thin binary's tree has no `sqlx`.
- **The module boundary.** Code the client uses today from server modules moves into
  feature-free `shared` modules. The builder check found these couplings, and the phase 1
  plan starts with a full audit (`cargo build -p axl` must compile):
  `store::UsageCounts`, `LimitSource`, `Priced` (from `src/usage/*`);
  `store::stack_advice` (`src/hook/guard.rs`); the MCP catalog and header constants and
  `service::identity` label rules (`src/bridge/mod.rs`); `service::wake::IDLE_SETTLE`
  (`src/bridge/drivers/tmux.rs`); `delivery::links` (`src/domain.rs`); `events` (uses
  `Store`); and `src/cli/github/*` (uses `service::forge_*`, which stays server-side). The
  bridge's offline catalog (`AxleMcp::tool_definitions`) becomes generated data compiled
  into both. `StoreError` (wraps `sqlx::Error`) stays server-only.
- **Every command that needs the database or server modules belongs to `axl-server`**:
  `serve`, `migrate`, `token`, `usage` (maintenance), local-mode `db backup`, `github app
  create` and the server half of `move`. The thin `axl` keeps each of them as a subcommand
  that forwards (below), so every documented command line keeps working. `axl install` for a
  local server mints its token through `axl-server token create` the same way.
- The `k8s` executor (hosted runners) is a separate feature, **not** in the released thin
  `axl`; the SaaS builds its controller with it.

**`axl serve` keeps working.** The thin `axl` keeps a `serve` subcommand (and every other
server command above):

1. If this `axl` was built with `server` (the default build, `cargo install`), it runs the
   server in process, as today.
2. Else it looks for `axl-server` next to its own executable, then on `PATH`, and `exec`s
   it with the same arguments and environment (Unix `exec`, so the PID, signals, stdout and
   the launchd/systemd unit stay the same).
3. Else it exits 2 with "axl serve needs axl-server; install it with …" naming the install
   method `axl upgrade` detects.

Shipping: the Docker image contains the thin `axl` and `axl-server` and keeps `axl serve`
as its command (so `kubectl exec … axl token create` still works, through forwarding); the
Helm chart is unchanged; the Homebrew formula and the shell installer install both.
`axl upgrade` upgrades `axl-server` too when it sits next to `axl` and was installed the
same way; otherwise it prints the command that upgrades it. `axl` and `axl-server` share one version; the handshake
(`MIN_CLIENT`) is unchanged. `axl service install` keeps writing units that run `axl serve`.

### 2. Node daemon (`axl node`)

Commands (author's call on names):

| Command | What it does |
|---|---|
| `axl node enroll [--code C \| --device] [--name N] [--server URL]` | Enrolls this machine as a node (same flows as `axl login`: one-time code or device approval in the UI; the scope comes from the code). Writes `~/.axl/node.toml` and `~/.axl/node-token` (0600). One server per node for now. |
| `axl node run` | Foreground daemon (what the service unit runs). |
| `axl node status` | Connection, scopes, offered harnesses, capacity, active runs. |
| `axl node drain` / `undrain` | Stop claiming new runs; running ones finish. Also from the UI. |
| `axl node exec-run --run R` | Executes one run (used by the daemon as a child, and by hosted pods). |
| `axl node git-credential` | A git credential helper that fetches a fresh GitHub token for the current run. |
| `axl node credential put --credential C --file F` | Uploads a login result made by hand (when a harness cannot log in headless) using the one-time login token from the Needs you card. |
| `axl service install --node` | Writes a launchd agent (`com.reyemtech.axle.node`) or systemd user unit (`axle-node.service`) running `axl node run`, alongside or instead of the server unit. |

`~/.axl/node.toml` (author's call):

```toml
name = "macmini"                 # node name; defaults to the machine name
capacity = 2                     # runs at once; default 1
work_root = "~/.axl/runs"        # clones and worktrees; one dir per run
labels = ["arm64", "big-disk"]   # free-form, for routing
[harness.claude-code]            # offered harnesses; detected and version-checked at start
bin = "claude"
permission_profile = "sandboxed" # see "Unattended permissions"
[harness.codex]
bin = "codex"
```

At start the daemon probes each configured harness (`--version`, the same version gates the
wake adapters use) and offers only those that pass. It reports them with each heartbeat.

**Connection.** The daemon opens `GET /v1/fleet/stream` (SSE, keep-alive every 15 s, like
`/v1/events`) and also polls `POST /v1/fleet/claim` every 30 s, so a missed hint costs at
most one poll interval. SSE events are hints only (`run_queued`, `run_cancel`,
`node_drain`); durable state is always re-read. Behind a proxy that breaks SSE, polling
alone works. **Author's call: pure pull.** The node asks "give me the next run I may take";
the store picks and claims it in one guarded statement. The server never assigns a run to a
node that did not ask.

**Heartbeat.** `POST /v1/fleet/heartbeat` every 30 s with: offered harnesses and versions,
free capacity, labels, active run ids and their phase, daemon version, OS/arch. The
heartbeat renews the leases of the node's active runs. A node with no heartbeat for 90 s
reads as `offline` (the same 90 s staleness as sessions).

**Draining.** A drained node claims nothing; its runs finish. The owner drains from the UI
or `axl node drain`; the server sends `node_drain` on the stream. `axl uninstall` drains,
waits for running runs (or `--force`), then removes the node unit.

**Harness versions** (author's call). The wake adapters gate only Codex and Copilot today.
The phase 2 spike sets a minimum version per offered harness in one compiled table
(`fleet::harness::MIN_VERSIONS`) that the node checks at start and the server checks on
each heartbeat's report; a harness below it is not offered.

### 3. Lifecycle of a run

```mermaid
stateDiagram-v2
    [*] --> queued
    queued --> claimed: node claims (guarded)
    queued --> cancelled: human cancels / task closed
    claimed --> preparing: secrets + clone
    preparing --> running: harness spawned, session bound
    preparing --> failed: clone or secret error
    running --> finished: harness exited 0
    running --> failed: harness exited non-zero or auth error
    claimed --> lost: run lease expired
    preparing --> lost: run lease expired
    running --> lost: run lease expired
    claimed --> cancelled: human cancels / task closed
    preparing --> cancelled: human cancels / task closed
    running --> cancelled: human cancels / task closed (node kills tree)
    running --> timed_out: max_runtime reached
    finished --> [*]
    failed --> [*]
    lost --> [*]
    cancelled --> [*]
    timed_out --> [*]
```

`outcome` (set at settle for every ended run, from the task's state):
`completed` (task reached `review`, `delivering` or `done`), `plan_submitted`, `blocked`,
`released` (the run's session released it), `no_progress` (still `claimed` by the run's
session when it ended).

1. **Request.** The human presses **Run on fleet** on a task (choosing a harness, or the
   project's default), or autonomy dispatches (below). The service checks: the task is
   `open` (or a lapsed claim), **or**, for a follow-up run, still held by an *ended* fleet
   session of this task's previous run, in `claimed`, `review`, `delivering`, `blocked` (a human reply to a run that blocked on a question starts the follow-up, which unblocks the task when it claims it) or `planning` (the human asked for plan changes: the follow-up gets purpose `plan`, so the plan gate below admits it, and it resubmits the revised plan). The guarded
   claim statement checks that the holder's session belongs to a settled run of the same
   task, so a follow-up never takes a task from a live or human session. The follow-up
   run's session then becomes the owner when it starts, keeping the task's status. It is
   not `requires_plan` with an unapproved plan **unless** the
   run's purpose is to write the plan, the project has a repository the scope's GitHub
   credentials cover, no other run of this task is live, and the lifecycle policy admits it
   (phase 5). It inserts a `queued` run; **the live run is the task's reservation** (author's call; there
is no column on `tasks`, so no circular key). A partial unique index allows one live run per
task. The wake router's session reservation does not gate claims, so this is a new rule,
checked inside the guarded claim statement: while a task has a live run, `task_claim {id}`
by any session other than the run's is refused with "reserved for fleet run R (running on
macmini)"; `task_claim {next: true}`, autonomy pick-up and chain, the new-task wake fan-out
and the wake queue skip the task. The human's actions win: cancelling the task, **Mark
done**, **Force release** or **Cancel run** end the live run in the same transaction
(`cancelled`, with `run_cancel` sent to the node).
2. **Claim.** A node calls `POST /v1/fleet/claim {free, harnesses, labels}`. One guarded
   statement picks the oldest highest-priority `queued` run in the node's scope that the
   node is eligible for (scheduler rules below) and sets `status = claimed`, `node_id`,
   `lease_expires_at = now + RUN_LEASE` (2 min, renewed only by the node's heartbeat: the
   node being alive is what the lease measures), `lease_epoch + 1`, and the lowest free
   `slot` among the node's live runs (unique per node over live runs). On Postgres `FOR UPDATE SKIP LOCKED`; on SQLite the single writer.
   The reply carries the run id, a **run token** (below), the repository, the base branch
   (the task's, if it names one, else the repository's default branch; local projects
   have no remote and cannot be run), the harness, the slot and the task id. The run's
   `purpose` (`plan`, `work` or `followup`) is set by the server from the task's state. A hosted controller claims per scope it is granted
   (`X-Axl-Scope`).
3. **Prepare** (`axl node exec-run`, a child of the daemon in its own process group):
   creates `work_root/<run>/` (0700) and a private temp dir (tmpfs where available), fetches
   secrets once (`POST /v1/fleet/runs/{id}/secrets`), configures git with
   `axl node git-credential` as the credential helper, clones (or, author's call, fetches
   into a per-project bare mirror under `work_root/mirrors/` on tenant nodes to save
   bandwidth; hosted pods always clone shallow), and writes the harness's per-run config:
   the Axle MCP server (`axl bridge` with the run token), the hooks, the Axle rules (the
   text `axl install` puts in the global instructions, `src/install/instructions.md`) and
   the provider credential, into a per-run config directory, never into the user's global
   harness config. **Exception, `local` credentials** (author's call): the harness must see
   the machine's own login (macOS Keychain for Claude Code, `~/.codex/auth.json`), so a
   `local` run does not isolate the config dir. It runs with the user's global config and
   login, exactly as a second interactive session on that machine would (which already
   shares that login), and points it at the run instead: `AXL_TOKEN`, `AXL_HOST` and
   `AXL_PROJECT` in the harness env (all honoured by the bridge and hooks today), plus
   `--mcp-config <run file> --strict-mcp-config` for Claude Code (both flags verified) so
   the session does not get a second Axle server from the plugin.
4. **Run.** Spawns the harness headless in the clone with a fixed prompt (below). The
   session's first call with the run token binds it to the run (`fleet_runs.session_id`;
   the token names the run, so no extra header), and the run moves to `running`. If the
   task is held by an ended fleet session (a follow-up run, below), the bind transfers
   ownership to the new session in one guarded write, recorded as a takeover. The harness claims the task (allowed by the reservation), works in a worktree
   on a branch named with the task's short id, opens the PR, reports it with
   `task_update { pr }` and calls `task_complete`, or blocks the task and stops.
5. **Report.** When the harness exits the executor first flushes usage (it runs the same
   collection the `SessionEnd` hook does, with the run token, before anything is wiped),
   then sends any rotated credential (`PUT …/credential`), then
   `POST /v1/fleet/runs/{id}/finish`
   with the exit code, the final summary (the harness's last assistant message), the branch
   and head SHA it pushed (read from the clone), and the log tail. Then it **wipes** the
   temp dir and the per-run config, and on hosted pods the pod ends. On tenant nodes the
   clone is kept for `fleet.keep_workdir_hours` (default 24, author's call; delivered in
   the heartbeat reply) so a human on that machine can look, then removed; secrets are
   never kept.
6. **Settle.** The server ends the run, sets `outcome`, revokes the run token and the
   run's GitHub token (`DELETE /installation/token`), and ends the reservation. Only a task
   still `claimed` by the run's session (outcome `no_progress`) is **released**, with a
   history note "fleet run R ended without completing; released". A task the run left in
   `planning` with a submitted plan, `blocked`, `review` or `delivering` keeps its owner
   (the ended session), as it would for an interactive session that went away.

**Follow-up runs** (owner's decision 8). After the run exits, everything that wakes a task's
owner still happens: review activity, CI failing, a PR conflict, a restack, a human reply, a
dependency ready, an approved plan (`approve_plan` moves the task to `claimed` under its
plan writer). When that owner is an ended fleet session, the wake router cannot deliver it;
instead:

- if the project's effective `work.autonomy` is not `off` (any of `resume`, `pickup`,
  `chain`), it **queues a follow-up run** for the task (`purpose: followup`, carrying the
  trigger and its note into the prompt), held by exactly the gates that would hold an
  autonomous wake (see "Automatic dispatch");
- else it raises a Needs you card "Review feedback on <task>: **Run follow-up**".

**Triggers that land while the run is still live** (after the harness's last read, before
`/finish`) are not lost:
- The wake router records every trigger aimed at a live fleet run's session as a
  `run_pending_triggers` row: run id, trigger kind, note and time. It doesn't drop them for
  lack of a wake channel.
- Each `run_pending_triggers` row names the message, event or review it stands for. Settle, in
  the same transaction that ends the run, takes the rows whose item the run never consumed: a
  message not marked read by the run's session, a plan approval or review event the session
  never fetched (tracked per id, not by a last-read time, since `fetch_inbox` filters and pages).
  If any exist, it applies the rule above as if each had arrived after the
  exit: a follow-up run under autonomy, else the Needs you card.
- Triggers whose item the harness did consume are dropped, so nothing fires twice.

The follow-up run's session takes the task over at bind. This is how G3 holds: review
rounds, CI fixes and plan approvals work as for interactive sessions, one run per round.
There is no `fleet.followups` setting; one is added only if an override proves necessary.

**The fixed prompt** (author's call; framed like a wake, peer text marked as information):

```
[axl fleet] Axle started this session on <node> to work task <id> in <project>. Nobody is
watching this terminal.
Next: call task_claim with id <id> and the paths you expect to touch, read the task and its
newest thread posts, and do the work under your Axle rules: a worktree on a branch named
<short id>, a PR reported with task_update, then task_complete with evidence. If the task
needs a plan, submit it with task_propose_plan and stop. If you need the human or anything
else, block the task with task_update (waiting_on and what would unblock it) and stop.
Do not wait for input. When you stop, this run ends.
```

**Headless invocation per harness.** Flags verified on this machine from `--help`
(Claude Code 2.1.337, codex-cli 0.175.0, current OpenCode and Gemini CLI); behaviour of the
flags under a fleet run is assumed until the phase 2 spike runs them:

| Harness | Command (verified flags) | Per-run config (status) |
|---|---|---|
| Claude Code | `claude -p --output-format stream-json --mcp-config <file> --permission-mode <mode>` | `--mcp-config` verified; a per-run config dir through `CLAUDE_CONFIG_DIR` **assumed**; hooks run under `-p` unless `--bare` **assumed** from the help text |
| Codex | `codex exec --json -C <clone> --sandbox workspace-write` | `CODEX_HOME` per run **assumed**; `codex login --with-api-key` / `--with-access-token` / `--device-auth` verified |
| OpenCode | `opencode run <message>` | `opencode auth login` verified; per-run config path **assumed** |
| Gemini CLI | `gemini -p <prompt> --approval-mode <mode>` | `--approval-mode` verified; key through env **assumed** |

A harness is offered only after the phase 2 spike confirms its row. Author's call: Claude
Code and Codex in phase 2; OpenCode, Gemini CLI and Copilot CLI (a supported harness in the
repo, `src/cli/copilot.rs`) after the spike confirms each.

**Plan-gated tasks.** A run on a `requires_plan` task without an approved plan writes the
plan, submits it and exits (`outcome: plan_submitted`). When the human approves, a new run
is queued automatically if the project's dispatch is `auto`, else **Run on fleet** shows on
the task again.

**Automatic dispatch** (owner's decision 12): autonomy itself, not a second policy. When
autonomy's pick-up or chain pass (modes `pickup`, `chain`) would route a task that has sat
and finds no idle live session of the project to route it to, it queues a fleet run instead,
if a node of the scope can take the project's harness. Everything else is autonomy's,
unchanged: the mode, the sit time, the daily per-task cap, quiet hours, the wake caps, the
per-machine `work.max_parallel_builds`, the daily API budgets and the 80% subscription
limit (`work.autonomy_limit_percent`). A queued run counts as the wake sent for the task.
The spend gate is applied to the run's credential the way autonomy applies it to a
session's billing: an API key uses the API budgets; a subscription (vault or `local`)
needs a usable rate-limit reading for that node's harness account under the limit, else
autonomy holds. There is no fleet-specific setting or gate. Autonomy still never approves
a plan, completes a task or merges. The **Run on fleet** button is always available to the
human when a node can take the task.

### 4. Scheduler: which node gets a run

Eligibility is part of the claim statement (so it is one guarded write):

1. **Scope.** The node's token is granted in the run's scope (row-level security already
   enforces it on Postgres; SQLite holds one scope).
2. **Ownership.** `fleet_runs.placement` is `tenant`, `hosted` or `any` (from the
   request, else the project's `fleet.placement` setting, default `tenant`). A run whose
   credential is a subscription is `tenant` only, always (see the risk section).
3. **Harness.** The node offers the run's harness at a version the server accepts.
4. **Labels.** The run's `require_labels` (from the project setting `fleet.labels`) are a
   subset of the node's.
5. **Credential.** The run's resolved credential is `active`; a subscription credential
   (`oauth_bundle`, `long_lived_token`, `local`) is used only for a run whose task was
   requested by the credential's owner (owner's decision 10, below); and, for a credential with a
   rotating refresh token, not leased by another run (see the vault).
6. **Capacity.** The node's free capacity is above zero, and (phase 5) the scope's running
   count is below the policy's concurrency limit, counted in the same transaction.
7. **Affinity** (author's call): a run prefers the node that last ran the project (warm
   mirror). For `FLEET_AFFINITY_GRACE` (20 s) after queueing, only that node may claim it if
   it is online with free capacity; after that any eligible node may.

Order among eligible runs: task priority, then queue time. The scheduler (every 15 s, per
scope; a plain loop in phase 2, a once-per-cluster job once #273 lands) does what no claim does: expires run leases (→ `lost`),
queues retries, times out runs past `fleet.max_runtime_minutes` (default 120, author's call;
it sends `run_cancel` and the node kills the process group), and raises Needs you for runs
nobody can take (`queued` past `fleet.unclaimed_alert_minutes`, default 10, with the reason:
no node online, no node with the harness, credential expired, tier limit).

### 5. Run token and the harness's identity

- Each claim mints a **run token**: a normal Axle token row (hash only), granted in the
  run's scope, with new nullable columns `kind` (`agent` default, `node`, `run`) and
  `expires_at` (the run's max runtime plus 15 min). The link is one-way,
  `fleet_runs.run_token_id`; the server-level `tokens` table gets no key into a scoped table.
  `check_token` (and `verify_scoped`) take `now` from Rust and refuse an expired token; settle
  revokes it. `NULL` keeps today's behaviour.
- **Token kinds are enforced per route** (author's call): a node token works only on node
  routes (`/v1/fleet/stream`, `heartbeat`, `claim`) and is refused at `/mcp` and agent
  routes; an agent token is refused on node routes; a run token acts as an agent plus its
  own run's `/v1/fleet/runs/{id}/*` routes. Enrollment gets a `purpose` column (`agent` or
  `node`), set when `/ui/connect` issues the code, so `/v1/enroll` mints the right kind.
- Run and node tokens are left out of the Machines page and `axl token list` (shown on the
  Fleet page), and revoked run tokens (with their `token_grants` and `scope_keys` rows) are
  deleted after 7 days by the scheduler's prune (tokens are not history).
- The node's own token is never given to the harness. The harness's bridge and hooks use the
  run token through the per-run config or env, not `~/.axl/token`.
- **Agent identity** (author's call): the run's session registers with host
  `<node>.f<slot>` (slot 1..capacity, e.g. `macmini.f1`) and the run's harness, so fleet
  agents are stable and few, never the same agent as the human's interactive Claude Code on
  that machine (which would share its inbox and claims). Hosted runners use
  `hosted.f<slot>` per scope. Host names allow `.` (`check_label`). The machine-name clash
  check (`host_uses`, 14 days per token) does not apply to run tokens: a fleet host name
  belongs to its node, and the node token is what is recorded for it.
- **Fleet sessions are never offered other work** (author's call): a session bound to a run
  registers wake channel `none` and is skipped by the wake router, autonomy resume, pick-up
  and chain. A node's runs count toward its machine's `work.max_parallel_builds` when the
  node shares its host name with interactive sessions; node `capacity` caps fleet runs on
  its own.

### 6. Credential vault

**Proposal.** An encrypted per-scope vault on the server; nodes never store tenant secrets.

**Store.** `fleet_credentials` (scoped): `id`, `provider` (see "Providers" below:
`anthropic`, `openai`, `google`, `openrouter`, `bedrock`, `azure`, `vertex`), `kind`
(`api_key` (for the cloud providers a sealed field set, below), `oauth_bundle` (a harness's auth file with refresh
token), `long_lived_token` (e.g. Claude's `setup-token`), `local` (use whatever the node's
harness is already logged in with; tenant nodes only, no secret), `metered` (provider-sold,
via the gateway)), `label`, `sealed` and `key_id` (XChaCha20-Poly1305 under `AXL_SECRET_KEY` through
`seal_credential`, `src/delivery/seal.rs`, with a fleet AAD built like `credential_aad`:
`axl/fleet-credential/v1|<provider>|<kind>|<label>`, no scope or row id, so `axl move`
into another scope still opens it; the key id is stored beside the ciphertext, as for
forge credentials), `version` (bumped on every rotation), `status`
(`active`, `expired`, `revoked`), `expires_at` (when known), `lease_run_id` and
`lease_expires_at` (for single-use refresh tokens), `config` (plain, non-secret: region,
endpoint, deployment or project id, default model), `owner_subject` (who owns it; for
subscription kinds this is the person whose subscription it is), `created_by`, `updated_at`. Secrets are
write-only through the UI and API, as forge credentials are. **Without `AXL_SECRET_KEY`**
(it is optional) the vault is off: only `local` credentials can be bound, and the Fleet page
says why (author's call).

`fleet_credential_bindings`: `(scope_id, harness, node_id NULL, credential_id)`. Resolution
for a run: the binding for (node, harness), else (any node, harness), else none: the run is
not claimable and Needs you says why. A `local` binding is the default for tenant nodes that
have no binding (author's call: zero-setup self-hosted, the machine's own login, which is
what the owner's nodes use today).

**Delivery to a run.** `POST /v1/fleet/runs/{id}/secrets`, run token only, while the run is
`claimed` or `preparing` and its lease is live, once per run (a second call is 409; a
retried prepare is a new run). Returns the env vars and files for the harness:

| Kind | What the node gets | How it is used |
|---|---|---|
| `api_key` | `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / … | env of the harness only |
| `long_lived_token` | e.g. `CLAUDE_CODE_OAUTH_TOKEN` (**assumed** variable name; verify) | env |
| `oauth_bundle` | the harness's auth file contents | written into the per-run config dir (0600) |
| `metered` | gateway base URL and a per-run virtual key | env (`ANTHROPIC_BASE_URL` etc., **assumed** honoured) |
| `local` | nothing | the harness uses its own login on that machine |

Everything is written under the run's private temp dir, passed as env to the harness
process only (never the daemon's env, never argv), and removed when the run ends, also on
crash: the daemon wipes stale run dirs at start. The executor masks the secret values in
the log it uploads.

**Providers and harnesses** (owner's decision 11). BYOK covers seven providers. Each is a
credential kind the vault seals (the secret fields) plus plain `config`; the executor turns
it into the harness's own settings. "Verified" means checked on this machine from the
CLI's `--help` (Claude Code 2.1.337, codex-cli 0.175.0) or in this repo; "assumed" means
from the vendors' public docs as the author remembers them, not re-checked; the phase 2/3
spike checks every assumed cell before that combination is offered.

| Provider | Secret fields | Claude Code | Codex | OpenCode | Gemini CLI |
|---|---|---|---|---|---|
| Anthropic | API key | `ANTHROPIC_API_KEY` (verified: `--help` names it, and `src/usage/billing.rs` detects it) | no | provider `anthropic`, `ANTHROPIC_API_KEY` (assumed) | no |
| OpenAI | API key | no | `OPENAI_API_KEY`, or `codex login --with-api-key` into the run's `CODEX_HOME` (flag verified; env assumed) | provider `openai`, `OPENAI_API_KEY` (assumed) | no |
| Google (Gemini API) | API key | no | no | provider `google`, `GEMINI_API_KEY` / `GOOGLE_GENERATIVE_AI_API_KEY` (assumed) | `GEMINI_API_KEY` (assumed) |
| OpenRouter | API key | `ANTHROPIC_BASE_URL=https://openrouter.ai/api` + `ANTHROPIC_AUTH_TOKEN` (`ANTHROPIC_AUTH_TOKEN` detected in `billing.rs`, verified; the OpenRouter route assumed) | a `model_providers.openrouter` entry with `base_url = "https://openrouter.ai/api/v1"`, `env_key = "OPENROUTER_API_KEY"`, passed with `-c` (`-c` verified; keys assumed) | provider `openrouter`, `OPENROUTER_API_KEY` (assumed) | no |
| AWS Bedrock | access key id + secret (+ session token) or a Bedrock API key; `config`: region | `CLAUDE_CODE_USE_BEDROCK=1`, `AWS_REGION`, the AWS credential env vars or `AWS_BEARER_TOKEN_BEDROCK` (`CLAUDE_CODE_USE_BEDROCK` verified in `billing.rs`, and `--help` says Bedrock uses its own credentials; the rest assumed) | no native support (assumed); only through the later gateway's OpenAI-compatible endpoint | provider `amazon-bedrock`, AWS env vars (assumed) | no |
| Azure OpenAI / Foundry | API key; `config`: endpoint (resource), deployment, API version | `CLAUDE_CODE_USE_FOUNDRY=1` with the Foundry resource and key (`CLAUDE_CODE_USE_FOUNDRY` verified in `billing.rs` and `--help` names Foundry; variable names for resource and key assumed) | a `model_providers.azure` entry: `base_url = "https://<resource>.openai.azure.com/openai"`, `env_key = "AZURE_OPENAI_API_KEY"`, `query_params = { api-version = … }`, `wire_api = "responses"`, passed with `-c` or a per-run `config.toml` (assumed) | provider `azure`, `AZURE_RESOURCE_NAME` + `AZURE_API_KEY` (assumed) | no |
| GCP Vertex AI | service-account JSON (written as a 0600 file); `config`: project, region | `CLAUDE_CODE_USE_VERTEX=1`, `CLOUD_ML_REGION`, `ANTHROPIC_VERTEX_PROJECT_ID`, `GOOGLE_APPLICATION_CREDENTIALS=<file>` (`CLAUDE_CODE_USE_VERTEX` verified in `billing.rs` and `--help` names Vertex; the rest assumed) | no native support (assumed); only through the gateway | provider `google-vertex`, `GOOGLE_CLOUD_PROJECT`, `VERTEX_LOCATION`, `GOOGLE_APPLICATION_CREDENTIALS` (assumed) | `GOOGLE_GENAI_USE_VERTEXAI=true`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, `GOOGLE_APPLICATION_CREDENTIALS` (assumed) |

"no" means the harness cannot use that provider; the binding UI only offers working pairs,
and a binding is checked against the table when it is saved. A binding names the provider
and, where it matters, the model (`config.model`, passed as the harness's model flag or
setting). The usage pipeline's billing detection (`src/usage/billing.rs`) already reads
the Claude Code variables as API billing; the other harnesses' detection gets the same
treatment in phase 3, so autonomy's API budget gate sees fleet runs on every provider.

**The later metered gateway** (owner's decision 11) targets the same seven providers
upstream. Toward harnesses it exposes the two wire formats they speak: an
Anthropic-compatible endpoint (for Claude Code: `ANTHROPIC_BASE_URL` plus a per-run
`ANTHROPIC_AUTH_TOKEN`) and an OpenAI-compatible endpoint (for Codex through a
`model_providers` entry, OpenCode through an OpenAI-compatible provider, and Gemini CLI only
if it gains a base-URL setting; assumed not today). The gateway translates to Bedrock,
Vertex and Azure upstreams, which also gives Codex access to those clouds. A `metered`
credential is therefore just "gateway URL + per-run virtual key + upstream choice", and the
harness table above does not grow.

**Subscription re-auth** (proposal), in order of preference per harness:

1. **Long-lived headless token where the CLI has one.** Claude Code: `claude setup-token`
   exists ("Set up a long-lived authentication token (requires Claude subscription)",
   **verified** on 2.1.337); its lifetime and the env variable it is consumed through are
   **assumed** (about a year; `CLAUDE_CODE_OAUTH_TOKEN`). Codex: `codex login
   --with-access-token` **verified**; whether a ChatGPT-plan token used that way refreshes
   itself is **unverified**. OpenCode and Gemini: no headless subscription token
   **verified**; treat as API key or `local` only until checked.
2. **Node-side refresh with write-back.** A harness whose auth file holds a refresh token
   (Codex's `auth.json`, **assumed**) may rotate it during a run. After the run the executor
   compares the file with what it was given; if it changed it sends
   `PUT /v1/fleet/runs/{id}/credential` with the new file and the version it started from.
   The vault stores it only if the version still matches (compare-and-swap); else it keeps
   the newer one and logs. Because rotating refresh tokens are usually single-use, an
   `oauth_bundle` credential is **leased to one run at a time** (`lease_run_id`); a second
   run that needs it waits in the queue (author's call). This serialises runs per
   subscription, which also matches a person's subscription limits.
3. **Expired.** When a run fails with the harness's auth error (detected per harness from
   its exit output), or `expires_at` passes, the credential becomes `expired`. Runs that
   resolve to it stop being claimable; queued ones stay queued with that reason. **One**
   Needs you card per credential: "Claude subscription for <label> expired: Sign in
   again". The button starts a login on a tenant node of the owner's choice (default: the
   node that last used it): the server sends `login_request` on that node's stream; the node
   runs, with a **login token** the server issues for it (single use, 15 min, can write
   only that credential), the harness's device or browser login (`codex login --device-auth`, **verified**
   flag; `claude setup-token`, interactive, **unverified** whether it can be driven without
   a TTY) in a scratch config dir, relays the URL and user code to the card, the human
   completes it in the browser, and the node uploads the resulting token or auth file to the
   vault with the login token, and wipes the scratch dir. The node token itself can never
   read or write the vault. Where a harness cannot do this headless, the card says
   so and shows the exact command to run on a machine, with `axl node credential put` to
   upload the result.

`local` credentials expire on the machine; the run's auth failure marks the **node's**
harness `needs_login` (shown on the Fleet page and as one Needs you card per node and
harness), and the node stops offering that harness until its status command reports a login
(`claude auth status` and `codex login status` both exist, verified; the daemon runs them
every 5 min while a harness is `needs_login`, and they spend no tokens).

### 7. GitHub access for runs

- The clone and the harness's pushes use a **GitHub App installation token minted per run**
  through the existing resolver (`src/delivery/github/resolver.rs`, `app.rs`). Today `mint`
  posts no body; for runs it posts `repositories: [<repo>]` and `permissions: {contents:
  write, pull_requests: write, metadata: read}` (GitHub narrows an installation token this
  way), plus `workflows: write` only when the installation was granted it (opt-in,
  `src/delivery/github/permissions.rs`). Without it a run cannot push workflow changes; the
  push fails and the harness blocks the task, which the run's prompt tells it to. Run tokens
  are **never shared between runs**. The cache for them keys on (run id, installation, repo,
  permission set), not only on (installation, repo, permission set). So two runs on the same
  repository with the same permissions get distinct tokens. Revoking one run's token at settle
  (lifecycle step 6) or on failure can then never break another run's clone or push. These
  tokens bypass today's installation-keyed `TokenCache::get_or_mint`.
  - **They survive a server restart.** Each issued token is sealed into the run's row:
    `run_github_tokens`, scoped, holding (run id, token sealed with the vault key, expires_at).
    So after a restart or failover, settle and lost-run handling can still call
    `DELETE /installation/token` with the exact token.
  - A token past `expires_at` needs no revoke and is pruned.
  - Without `AXL_SECRET_KEY` (no vault) fleets are off, so there's no unsealed fallback.
- Runs get GitHub access **only** as a per-run App installation token. A run is never handed
  a shared stored PAT: the resolver's `pat_tier` returns the decrypted PAT itself, and that
  can't be revoked per run.
  - When the repo's write credential is a PAT (`delivery.write_credential = pat`) or there is
    no App installation, a **tenant node** falls back to its own machine git credentials. The
    run says so in its events.
  - A **hosted runner** refuses the run with "connect the GitHub App for this repository".
  - The task page's Merge PR keeps using the resolver as today; this rule covers fleet runs
    only.
- The token is never written to `.git/config` or the clone's remote URL. `axl node
  git-credential` (a git credential helper) asks `POST /v1/fleet/runs/{id}/git-token`, which
  returns a cached token until 5 min before its 1-hour expiry, then a fresh one. Runs longer
  than an hour therefore keep pushing.
- `gh` inside the harness (opening the PR) gets the same token as `GH_TOKEN` in the
  harness env. Author's call: the executor puts a small `gh` wrapper first on the harness's
  `PATH` that sets `GH_TOKEN` from `axl node git-credential` on every call, so a run longer
  than an hour never uses an expired token. The builder confirms in the phase 2 spike that
  this works for each harness (some may call `gh` by absolute path).
- Hosted runners require an App installation or a stored write credential.

### 8. Isolation

**Proposal: isolation follows ownership.**

- **Tenant-owned nodes** run each run in its own directory under `work_root`, with the
  harness working in a git worktree as today, as the OS user the daemon runs as. The node's
  owner already trusts the code they run there; the boundary that matters is between
  scopes, which the node token enforces (a node enrolled in one scope never sees another's
  runs). Author's call: a tenant node serves exactly one scope (Axle has no tenant concept above
  scopes, so it could not tell "one owner, two workspaces" from "two tenants"); an owner
  with two workspaces enrolls the machine twice, with two capacities. Only hosted pools
  hold grants in several scopes.
- **Hosted runners** use a fresh container per run: no volume reused between runs, no
  service-account token mounted, egress limited by network policy to the Axle server, the
  forge, the provider (or gateway) endpoints and an allow-list of package registries (the
  tier's; builds need them), an image the SaaS supplies (harness CLIs, git, `gh`, common
  toolchains, `axl`; the Axle image is not it), a sandboxed runtime class (gVisor or Kata;
  the SaaS's choice), CPU/memory/disk limits from the tier, and the pod deleted at the end.
  Nothing persists between tenants or between runs of one tenant.

**Unattended permissions** (owner's decision 9). A fleet run has nobody to answer a permission
prompt, so it must run with prompts off. Per node and harness, `permission_profile`:
`sandboxed` (default) uses the harness's own sandbox where it has one (Codex
`--sandbox workspace-write`) and, for Claude Code, `--permission-mode acceptEdits` with an
allow-list for git, the project's test commands and `axl`; `full` bypasses prompts
(`--dangerously-skip-permissions`, `--dangerously-bypass-approvals-and-sandbox`, both
verified in `--help`), is opt-in per node, and is meant for dedicated machines and hosted
pods. The Fleet page shows each node's profile in words.

### 9. Hosted runner controller

- It is `axl node run --executor k8s`, deployed by the SaaS in its cluster. It enrolls once
  as a **hosted pool**: one token granted in every scope that has hosted runners, with one
  `fleet_nodes` row (`ownership = hosted`) per scope, each with that scope's capacity from
  the policy; it holds one stream and one claim loop per scope (`X-Axl-Scope`) (the SaaS adds and removes grants when a tenant subscribes
  or leaves; `token_grants` already supports several scopes per token).
- Its claim loop is the daemon's, per scope; its executor, instead of spawning a child,
  creates a pod (from a SaaS-supplied template) whose command is `axl node exec-run --run R`
  with the run token in a per-run Kubernetes Secret, deleted with the pod. The controller
  holds no tenant secret at rest and never calls `/secrets`; each pod fetches its own with
  its run token. The controller does see run tokens in flight, so it is trusted
  infrastructure, like the server that holds the vault key. Because a run's secret fetch is
  single use, a fetch by anyone else makes the pod's own fetch fail with 409, which the run
  reports as a security failure (Needs you, and the credential flagged for rotation).
- Capacity is the policy's per-scope concurrency (phase 5) and the cluster's own quota; the
  controller reports `capacity` as what the cluster can start now.
- The controller is part of the SaaS (a `ServerBuilder` extension job or a separate
  deployment, the SaaS's choice). Axle ships the executor trait and the k8s executor in the
  `axl` binary behind a `k8s` feature so self-hosters can run hosted-style pools on their own
  clusters too (author's call).
- Hosted runs do **not** need `WakeChannel::Extension` (embedding decision D3): a
  fire-and-forget run is never woken; follow-ups are new runs. This replaces D3's
  rationale "hosted runners are real session wakes"; D3 still stands for other server-side
  channels (Slack, push), and the embedding spec gets a note when this design is approved. Mail to a finished run's agent waits in that agent's
  inbox like any agent's; `run_context` and the task thread are how humans and agents
  follow up.

### 10. `run_context` MCP tool (owner's idea 7)

`run_context { run?: <id or short id>, task?: <id>, include?: ["summary","transcript","log",
"events"], max_chars?: 20000 }` (tool 23). A run's short id is `run-` plus the first 8 hex
of its id, as tasks use `axl-`. `include` defaults to all four; `max_chars` is capped at
100 000. With `task`, the newest run of that task.
Returns, peer-framed (information, not instructions):

- run id, status, outcome, node, harness, placement, started/ended, the task (id, title,
  status) and the run's agent label;
- branch, head SHA, PR URL and its delivery stage; the run's workspace path on its node
  (useful only on that machine);
- the **summary** (the harness's final message and the `task_complete` evidence);
- **transcript excerpts**: the last N assistant messages and tool calls, trimmed to the
  budget, parsed from the harness's JSON stream by the executor;
- the **log tail** (stderr, exit code, the executor's own steps);
- the run's events (claimed, prepared, session bound, finished, lost, retried);
- a **Next** line: `git fetch origin <branch> && git worktree add ../<short id> <branch>`,
  then `task_claim { id }` if the task was released, so the open agent can continue.

Any agent in the scope may call it (runs are scope data, like tasks). It is a core tool, so
self-hosted owners get it; it goes into the bridge's offline catalog and
`docs/mcp-tools.md`. The UI's run page shows the same data.

### 11. UI

- **Fleet page** (`/ui/fleet`): nodes (name, ownership, online/offline/draining in words,
  harnesses and their login state, capacity used/free, permission profile, last heartbeat,
  version) with **Drain**, **Undrain**, **Remove**; runs (queued, running, recent), each
  linking to its run page. Credentials (label, provider, kind, status, expiry, bound to)
  with **Add**, **Replace**, **Revoke**; no secret is ever shown back.
- **Connect a node**: on `/ui/connect`, a "Node" choice that issues the one-time code for
  `axl node enroll --code`.
- **Task page**: **Run on fleet** (harness picker; disabled with the reason in words when
  no node can take it), the task's runs with status and outcome, **Cancel run**.
- **Run page** (`/ui/runs/{id}`): what `run_context` returns, plus the log.
- **Needs you** (computed on read from run, node and credential state, like stalls; a
  hide is keyed by card kind and the run, node or credential id): run failed (with the reason and **Retry**), run lost after the last retry,
  run unclaimed too long (why), credential expired (**Sign in again**), node harness needs
  login, node offline while runs wait. One card per cause, deduplicated as today.
- **Board**: a task with a live run shows "Running on macmini (claude-code)" in its card
  text, not only an icon.

### Data model sketch

All tables scoped (`scope_id`, triggers, RLS, `scope_id`-leading index, composite foreign
keys, `PURGE_ORDER`). Names are the author's call.

```
fleet_nodes
  id uuid, scope_id, name, ownership ('tenant'|'hosted'), token_id (server-level tokens),
  status ('active'|'draining'|'removed'), capacity int, labels json, harnesses json
  (name, version, login_state), os, arch, version, last_heartbeat_at, created_at, removed_at
  unique (scope_id, name)

fleet_runs
  id uuid, scope_id, task_id → tasks, project_id → projects, node_id → fleet_nodes NULL,
  slot int NULL,
  session_id → sessions NULL, harness, placement ('tenant'|'hosted'|'any'),
  require_labels json, credential_id → fleet_credentials NULL,
  purpose ('work'|'plan'|'followup'), trigger NULL (the wake trigger of a follow-up),
  status ('queued'|'claimed'|'preparing'|'running'|'finished'|'failed'|'lost'
          |'cancelled'|'timed_out'),
  outcome NULL ('completed'|'plan_submitted'|'blocked'|'released'|'no_progress'),
  attempt int, retry_of → fleet_runs NULL, requested_by (actor), reason (manual|autonomy),
  lease_expires_at, lease_epoch, queued_at, claimed_at, started_at, ended_at,
  exit_code, branch, head_sha, pr_url, summary text, error text,
  run_token_id NULL
  partial unique (scope_id, task_id) where status in live states   -- one live run per task

fleet_run_events      append-only: (scope_id, id, run_id, at, kind, detail json)
fleet_run_logs        (scope_id, run_id, seq, at, stream, text) capped per run; pruned by age
fleet_credentials     as in "Credential vault"
fleet_credential_bindings (scope_id, harness, node_id NULL, credential_id)
fleet_run_usage       (scope_id, run_id, wall_seconds, tokens json, metered_units, cost)
tokens                + kind ('agent'|'node'|'run'), + expires_at NULL  (server-level)
enrollments           + purpose ('agent'|'node')
```

Project folds (`Event::ProjectMerged`) move `fleet_runs.project_id` like tasks. `axl move`
archives carry runs and run events (history), not nodes, credentials, bindings or logs:
nodes re-enroll and secrets are re-entered on the target (author's call).

Settings (per project unless noted; `src/settings.rs`; `fleet.labels` needs a new
`Kind::StringList`): `fleet.default_harness`, `fleet.placement`, `fleet.labels`, `fleet.max_runtime_minutes`,
`fleet.max_retries` (default 1), `fleet.keep_workdir_hours` (owner-wide),
`fleet.unclaimed_alert_minutes`, `fleet.log_retention_days` (owner-wide, default 14).
Automatic dispatch and follow-ups have no settings of their own: they follow `work.autonomy`
and its gates.

### Protocols (node ↔ server)

All under `/v1/fleet`, bearer token, version headers, rate-limited per token. Node routes
take the node token; run routes take the run token (or the node token of the node holding
the run).

| Method and path | Caller | Purpose |
|---|---|---|
| `POST /v1/enroll` (existing) with `kind: node` | `axl node enroll` | Exchange a one-time code or device approval for a node token and a `fleet_nodes` row. |
| `GET /v1/fleet/stream` | node | SSE hints: `run_queued`, `run_cancel {run}`, `node_drain`, `login_request {credential, ...}`. |
| `POST /v1/fleet/heartbeat` | node | Capacity, harnesses, labels, active runs; renews their leases; returns drain state and runs to cancel. |
| `POST /v1/fleet/claim` | node | Claim the next eligible run; returns run, run token, repo, harness, task. 204 when none. |
| `POST /v1/fleet/runs/{id}/phase` | run | `preparing` / `running` with detail. |
| `POST /v1/fleet/runs/{id}/secrets` | run | Once: the env and files for the harness. |
| `POST /v1/fleet/runs/{id}/git-token` | run | A repo-narrowed installation token, cached until near expiry. |
| `PUT /v1/fleet/runs/{id}/credential` | run | Rotated auth file write-back (compare-and-swap on version). |
| `POST /v1/fleet/runs/{id}/log` | run | Append log and transcript chunks (batched, capped). |
| `POST /v1/fleet/runs/{id}/finish` | run | Exit code, summary, branch, head SHA, final log tail. |
| `POST /v1/fleet/login/{credential}` | login token | Relay a login's URL/code to the UI card, then upload the result. |

Every write checks the run's `lease_epoch` the node was given, so a node that lost a run
(lease expired, run retried elsewhere) gets 409 `run_lost` and must stop: kill the process
group, wipe, report nothing further. A rotated credential may be written back only before
`finish`; after it the run token is revoked.

### Failure handling

| Failure | What happens |
|---|---|
| Node loses its connection briefly | SSE reconnects with backoff; heartbeats resume; leases survive up to `RUN_LEASE`. The harness keeps working meanwhile (its own MCP traffic also renews the run). |
| Node dies or stays away past the lease | Scheduler marks the run `lost`, releases the task from the run's session (history note), revokes the run token, and queues a retry (new run, `attempt + 1`, which inherits the reservation in the same
transaction) if under `fleet.max_retries`; else Needs you. The lost run's GitHub token is
revoked, so a partitioned node cannot keep pushing. Unpushed work on that node is lost; pushed branches are kept and named in the retry's prompt ("a previous run pushed `<branch>`; continue from it"). |
| Node comes back while its run was retried | Its next call is 409 `run_lost`; it kills the run's process group and wipes. |
| Harness exits non-zero / crashes | `failed` with `exit_code`, the task released if still `claimed` by it (outcome `no_progress`), Needs you "run failed" with **Retry**. No automatic retry for a harness failure (author's call: retrying a deterministic failure burns tokens). |
| Auth failure | Credential (or node harness for `local`) marked expired; run `failed`; one Needs you card; queued runs wait. |
| Clone or secret fetch fails | `failed` with the reason; Needs you. A forge credential problem also shows on the existing GitHub status. |
| Run exceeds max runtime | `timed_out`; node kills the tree; task released; Needs you. |
| Human cancels | `run_cancel` hint and heartbeat reply; node kills the tree; task released. |
| Server restarts | Durable queue; nodes reconnect; leases computed from stored times; nothing in memory matters. |
| Several replicas (HS) | Claims are guarded SQL. Phase 2 runs the scheduler as a plain spawned loop, like the engine today (its writes are guarded and safe to repeat); it becomes a once-per-cluster job when `ServerBuilder` and `LeaderLease` (#273) land. Until the cross-replica relay exists, a node's hint may miss, and the 30 s poll covers it. |
| Interactive session wants the task | `task_claim` refused with "reserved for fleet run R (running on macmini)"; the human can cancel the run. |

### Security model

- **Principals.** Node token (per node, granted in its scope; can heartbeat, claim, stream;
  never the vault); run token (per run, expires, revoked at the end; can call MCP as the
  run's agent and its own run's endpoints); login token (one credential write, 15 min); the
  human (UI, CSRF); the owner (admin).
- **Scope isolation.** Every fleet table is scoped with RLS; node claims run inside the
  token's admitted scope like every other request; a run token is bound to one scope and
  one run. A tenant node can never be granted another tenant's scope (enrollment refuses);
  only hosted pools hold several grants, and they hold no secrets.
- **Secrets.** Sealed at rest on the server; delivered once per run to the run token holder
  during a live lease; written only to a 0700 per-run dir and the harness's env; masked in
  uploaded logs; wiped at run end and at daemon start. The vault never returns a secret to
  the UI or the owner API (write-only).
- **What a run can still do.** The harness (and so the model and any prompt injection in
  the repo or task) has the credential it runs with and push access to one repository for
  the run's life. That is inherent in running an agent. Mitigations: repo-narrowed GitHub
  tokens, per-run tokens with expiry, BYOK keys that are the tenant's own, provider-sold
  usage only through per-run gateway keys, network policy on hosted pods, peer-text framing
  of task content.
- **Audit.** Every run event, credential change (who, when, version; never the value),
  node enrollment, drain and removal is recorded append-only.
- `docs/security.md` gets a Fleets section with this model.

### Risk: subscription terms (check before building hosted runners)

Consumer subscriptions (Claude Pro/Max, ChatGPT Plus/Pro) are licensed to individuals.
Running a tenant's subscription on **provider-operated** hosted runners (several tenants'
logins on the provider's machines, driven by the provider's service) may violate the model
providers' terms. Check the current Anthropic and OpenAI consumer terms (and any guidance on
`claude setup-token` and Codex sign-in for automation) before phase 6.

The owner's decision already keeps subscriptions to self-hosted and tenant nodes; hosted
runners take BYOK API keys (and, later, provider-sold metered tokens) only. That matches:
the design enforces it in the scheduler (a run whose credential is a subscription kind is
`tenant` placement only) and in the vault (a subscription credential cannot be bound to a
hosted node).

**Owner's decision 10.** The owner or legal checks the Anthropic and OpenAI terms before
phase 6. Until the terms say otherwise, **a subscription credential runs only tasks
requested by its owner**: the task's creator, or for a task an agent created, the creator
of its origin task (`origin_task_id`, else its parent chain), must be the credential's
`owner_subject`. With today's single human (`Actor::Human`, the owner), every task
qualifies, so a self-hosted owner's nodes are unaffected. Once the SaaS has per-user
principals (embedding spec seam 4 records the `subject`), the check compares subjects; a
task that fails it is not claimable with that credential, and the run page and Needs you
say so in words.

### Billing and metering hooks

- **Per run, always recorded** (self-hosted too): wall seconds, node ownership, harness,
  token usage. Token usage already flows from the hooks (`Stop`/`SessionEnd` →
  `POST /v1/usage`, `src/service/usage.rs`); a run's session is linked to its run, so usage
  rolls up per run into `fleet_run_usage` at settle.
- **Hosted minutes**: wall seconds of `hosted` runs, recorded by the server from claim to
  settle (not reported by the pod), so a tenant cannot under-report.
- **Provider-sold tokens** (owner's decision 11: after BYOK, not in the first hosted
  release): a metering gateway in the SaaS, upstream to the seven providers above. Each hosted run with
  a `metered` credential gets a per-run virtual key, valid for the run, revoked at settle;
  the harness talks to the gateway (`*_BASE_URL`); the gateway forwards with the provider's
  real key and records exact usage per run. Billing uses the gateway's numbers, never the
  harness logs (tenant-controlled). The margin is a SaaS price-table concern.
- **Seams.** Axle publishes `Event::RunFinished { run, usage }` after settle (events are
  hints; the SaaS job re-reads `fleet_run_usage`), and the SaaS reads usage through the
  `ScopeContext`. Axle itself charges nothing.

### Tier limits (SaaS seams)

**Proposal: through the lifecycle policy seam** (embedding spec seam 6). Seam 6 is
defined for task lifecycle decisions, so (author's call) the fleet methods are a sibling
trait, `FleetPolicy`, registered the same way (`ServerBuilder::with_fleet_policy`, a
`BuiltinFleetPolicy` default) and taking the same `PolicyCtx`; seam 6's parity tests are
untouched. The embedding spec gets this addition when this design is approved:

```rust
/// Whether a scope may enroll another node of this ownership.
fn node_enrollment(&self, ctx: &PolicyCtx, view: &NodeEnrollView) -> Admit;
/// Limits applied to run admission and claims in this scope.
fn fleet_limits(&self, ctx: &PolicyCtx) -> FleetLimits;
pub struct FleetLimits {
    pub max_tenant_nodes: Option<u32>,
    pub max_concurrent_runs: Option<u32>,     // all placements
    pub max_concurrent_hosted: Option<u32>,
    pub hosted_seconds_per_period: Option<u64>,
    pub max_runtime: Option<Duration>,        // narrows fleet.max_runtime_minutes
    pub allowed_placements: Vec<Placement>,
}
```

`BuiltinFleetPolicy` returns no limits (self-hosted is unlimited). The policy returns numbers;
the store enforces them inside the guarded claim and enrollment statements (count in the
same transaction), so limits hold under races. A refused admission is a run that stays
`queued` with the reason in words ("hosted concurrency limit 2 reached"), never a silent
drop.

### Observability

- Metrics: `axl_fleet_runs_total{status,outcome,placement}`,
  `axl_fleet_run_seconds{placement}`, `axl_fleet_queue_depth`, `axl_fleet_nodes{state}`,
  `axl_fleet_claim_seconds`.
- Run events and logs on the run page; `run_context` for agents.
- Needs you for every failure a human must act on (above).
- The node daemon logs to stderr (the unit's journal / launchd log), never a secret.

## Rollout phases (separate PRs and milestones, in order)

Each phase is one milestone with its own plan; most are several PRs. Each leaves `main`
releasable.

1. **Client/server split.** Features `client`/`server`, the shared catalog, `axl-server`
   binary, `axl serve` delegation, release, Docker, Helm and Homebrew shipping both, docs.
   No fleet code. Proves G7 with the existing smoke and Helm tests plus a test that a
   client-only `axl serve` execs `axl-server` (fake binary through `fake_bin`).
2. **Run queue and self-hosted node daemon.** The `fleet` store area and migrations, node
   enrollment (`kind: node`), `/v1/fleet/*` claim, heartbeat, stream, phase, finish, log;
   the scheduler job; task reservation; run tokens with expiry; `axl node` and its service
   unit; GitHub App per-run tokens and the credential helper; `local` credentials only;
   **Run on fleet**, the Fleet page, run page, Needs you cards. Starts with a spike that
   confirms the headless table per harness; Claude Code and Codex first.
3. **Credential vault and subscription re-auth.** `fleet_credentials`, bindings, the
   provider table (the seven BYOK providers, each harness pair confirmed by the spike), the
   subscription owner rule, the secrets endpoint, masking, write-back with compare-and-swap, credential leases, expiry detection,
   the login relay and **Sign in again**. API keys first, then long-lived tokens, then
   OAuth bundles.
4. **`run_context`** and transcript capture (could ship right after phase 2 with summary and
   log only; transcript excerpts need the JSON stream parsers).
5. **Automatic dispatch, tier limits and SaaS seams.** Autonomy's pick-up and chain queue
   runs, and automatic follow-up runs, under autonomy's own gates; `LifecyclePolicy::fleet_limits` and `node_enrollment` (needs the
   `ServerBuilder` and lifecycle policy work, axl-5cf4f0e1, merged); `RunFinished` event;
   `fleet_run_usage`.
6. **Hosted runner controller, BYOK first.** The executor trait and k8s executor, hosted
   pools with multi-scope grants, pod template contract, hosted minutes, BYOK credentials
   only. Gated on the subscription-terms check (owner's decision 10).
7. **Metered gateway** (later, owner's decision 11). The gateway contract (Anthropic- and
   OpenAI-compatible endpoints, the seven upstreams), per-run virtual keys, `metered`
   credentials, gateway-reported usage for billing.

## Open questions

### For the builder (settle in the plan)

- The exact module list behind each feature; which `src/client` and `src/domain` items move
  to `shared`; how `dist` builds two binaries with different features (two build steps or
  two packages).
- Per-harness auth-error detection (exit codes and messages) for expiry.
- Whether `claude -p` loads hooks and `--mcp-config` together with a per-run config dir,
  and whether `CLAUDE_CONFIG_DIR` and `CODEX_HOME` isolate fully from the user's global
  config on a tenant node.
- Log chunk size, per-run cap and the transcript parser per harness.
- Commit author identity on runs (App bot vs a fleet name), and whether any delivery or
  review logic reads the PR author.
- Which existing scope purge and archive code paths need the new tables (`PURGE_ORDER`,
  `src/archive/`).

### For the owner

None open. The owner answered the five questions the first draft asked (follow-ups,
unattended permissions, subscription terms, provider-sold tokens, automatic dispatch); the
answers are owner's decisions 8–12 above. Transcript and log retention was settled as an
author's call (14 days, owner-wide `fleet.log_retention_days`; the SaaS can shorten it per
tier).

## Builder check

A fresh reader, briefed as the engineer who will build this, read the doc and the code it
cites and raised 47 questions and 24 contradictions. Those the owner's decisions or the
repo answer are folded into the sections above; the smaller ones are settled there as
author's calls (the client/server module boundary and command forwarding, token kinds and
expiry, the reservation rule, settle and follow-ups, `local` credentials without config
isolation, the fleet AAD, the login token, hosted pools as one node row per scope, single
scope tenant nodes, the scheduler as a plain loop until #273, `FleetPolicy` as a sibling of
seam 6, the GitHub write credential and workflow permission, slots and host clashes); the
rest went to the owner and are now owner's decisions 8–12.
