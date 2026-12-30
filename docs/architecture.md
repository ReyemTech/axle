# Architecture

Axle is one Rust library (`axle-mcp`, imported as `axle`) that builds one binary, `axl`. The
same binary is the server, the per-session stdio bridge, the Claude Code hook and the admin
CLI.

## Client and server halves

The library has a client half and a server half. The server half (`store`, `service`, `http`,
`ui`, `mcp`, `delivery`, `events`, `embed`, `archive`, `metrics`, `health`, `settings`,
`supervise`, `config`, `schedule`) compiles only with the `server` feature, which is on by
default. The client half (`bridge`, `hook`, `cli`, `client`, `install`, `daemon`, `usage`,
`check`, `statusline`, `latest_release`, `version`, `domain`, `session_mode`, `clock`) and
`shared` compile in both builds.

- `src/shared/` holds what both halves use: header names and the peer-text frame
  (`protocol.rs`), label rules, text limits, the usage, limit and model types, the GitHub and
  backup views the CLI prints, the archive line format, stacking advice, and the offline MCP
  tool list (`catalog.json`, the router's `tool_definitions()` written out; `tests/mcp_catalog.rs`
  keeps it current). Each server module that used to define one of these re-exports it, so
  server code keeps its old paths (`mcp::SESSION_HEADER`, `store::UsageCounts`, …).
- **Boundary rule:** client code never imports a `cfg(feature = "server")` module. A new item
  the client needs moves into `src/shared/` and the server module re-exports it.
- The repository is a Cargo workspace: the root package `axle-mcp` (the full `axl`, what every
  installer ships) and `crates/axl`, the thin `axl`: the same `src/main.rs` built without the
  `server` feature, as the binary `axl-thin` (released as the `axl-<target>.tar.xz` archive and
  installed as `axl` in the Docker image, beside the full binary as `axl-server`). Cargo at the root
  builds `axle-mcp` only. The thin binary runs every client command itself and `exec`s
  `axl-server` for `serve`, `migrate`, `token`, `usage` and `stats` (`src/cli/forward.rs`;
  exit 2 with an install hint when there is none; `AXL_FORWARDED` stops a loop). `axl install`
  in local mode mints its token with `axl-server token create`.
- CI's `thin` job checks and lints both, runs `cargo test -p axl`, and fails if
  `sqlx-postgres`, `sqlx-macros`, `askama` or `prometheus-client` enters the thin dependency
  tree. The thin build keeps `sqlx` with SQLite only: `axl db backup` and the Hermes hook read
  SQLite files.

## Components

```mermaid
flowchart TB
    subgraph host["Each agent machine"]
        H["Harness<br/>(Claude Code, Codex, OpenCode)"]
        B["axl bridge<br/>stdio MCP, one per session"]
        K["axl hook<br/>Claude Code and Codex"]
        F[("~/.axl/token<br/>~/.axl/sessions/&lt;pid&gt;.json")]
        H -- "stdio MCP" --> B
        H -- "hook JSON" --> K
        B -. reads/writes .-> F
        K -. reads .-> F
    end
    subgraph server["axl serve"]
        MCP["/mcp<br/>Streamable HTTP MCP"]
        V1["/v1<br/>register, heartbeat, events, inbox"]
        UI["/ui<br/>askama + htmx, SSE"]
        SVC["Services<br/>identity, tasks, messages, auth, usage"]
        BUS["Event bus<br/>outbox + broadcast"]
        ST["Store trait"]
        MCP --> SVC
        V1 --> SVC
        UI --> SVC
        SVC --> ST
        SVC --> BUS
        BUS --> V1
        BUS --> UI
    end
    DB[("SQLite or Postgres")]
    B -- "HTTPS + bearer token" --> MCP
    B -- "heartbeat" --> V1
    K -- "inbox summary, activity" --> V1
    ST --> DB
    Human(["Human, browser"]) --> UI
```

| Component | Source | Role |
|---|---|---|
| CLI | `src/main.rs`, `src/cli/` | Subcommands `serve`, `bridge`, `hook`, `guard`, `migrate`, `project`, `token`, and the onboarding set `install`, `uninstall`, `login`, `logout`, `status`, `service`, `upgrade`. |
| HTTP server | `src/http/` | axum router: probes, `/v1`, `/mcp`, `/ui`; bearer-token middleware and rate limit; the version headers on every response and the 426 for a client below `MIN_CLIENT`. |
| Embedding | `src/embed/`, `src/service/lifecycle.rs` | `ServerBuilder` (validates registrations, wires the state), `Server` and `Running`, the supervisor that runs every job, event subscriber and server-owned task (restart backoff, `JOB_DRAIN`, `axl_job_restarts_total`), the built-in jobs and startup steps of `axl serve`, extension routes and their sign-in (`ExtRoutes`, `RouteAuth`, `Authenticator`: scope admission, rate limit, CSRF and role for principals), extension MCP tools (`ToolSet`, `ToolHandler`; `AxleMcp` lists them after the core tools and dispatches them by name after resolving the caller), and the task lifecycle policy (`LifecyclePolicy`, `BuiltinPolicy`). See [embedding.md](embedding.md). |
| Versions | `src/version.rs`, `src/cli/upgrade.rs` | The version handshake (semver comparison, `MIN_CLIENT`, the `X-Axl-*-Version` headers every client sends and the server returns) and `axl upgrade` (install-method detection). |
| MCP tools | `src/mcp/` | The 31 tools on rmcp, identity resolution per call, peer-data framing. |
| Services | `src/service/` | Business rules shared by MCP, `/v1` and the UI: identity, tasks and leases, receiver leases for `axl watch` (`receiver.rs`, on the session row), messages, tokens, token usage (ingest, totals, repricing), settings. |
| Settings registry | `src/settings.rs` | Every settings key with its type, validator and default, and how the owner's defaults and project overrides resolve. |
| Store | `src/store/` | A `Store` trait (`mod.rs`), the shared request and outcome types by area (`tasks.rs`, `delivery.rs`, …), and the `sqlite/` and `postgres/` implementations, each split into the same area modules plus `common.rs`; migrations in `migrations/`; `metered.rs` wraps any `Store` to time each call into `axl_store_query_seconds`, and serves the settings and per-host `account_limits` reads from `cache.rs` (30 s and 60 s TTLs, cleared by this process's writes and by `SettingsChanged`). |
| Delivery engine | `src/delivery/engine/` | The forge-neutral delivery engine, the one system that tracks delivery: neutral model and `Forge` trait, the GitHub adapter (`github/`), the work queue (`queue.rs`), the observer (`observe.rs`), the projector that writes Axle's PR rows from snapshots (`project.rs`, with stack upkeep in `restack.rs`), the decider (`decide/`), the executor (`execute.rs`) and performer (`perform.rs`), rule owners (`owners.rs`), the backfill from pre-0.2.0 poller state (`backfill.rs`), the comparator for rules in shadow (`compare.rs`), the rule pass (`rules.rs`), the review-service seam (`review.rs`), the handle (`handle.rs`) and the loop (`runner.rs`). On whenever a GitHub credential is configured. |
| Engine store area | `src/store/engine.rs`, `src/store/{sqlite,postgres}/engine.rs` | `engine_work` (queue), `pr_snapshots`, `engine_marks`, `engine_actions`, `engine_shadow_diffs` and the observe log `engine_observations` (one row per finished work item, keyed by its lease token); the log prune. |
| GitHub credentials | `src/delivery/github/{credentials,resolver,app}.rs`, `src/shared/github_permissions.rs`, `src/delivery/seal.rs`, `src/delivery/install_state.rs`, `src/service/forge_credentials.rs` | Per-repo resolution (App installation, stored token, env token; no fallback after a failure), App JWT and cached installation tokens, credential sealing under `AXL_SECRET_KEY`, the signed install `state`, and storing, revoking and syncing credentials. |
| GitHub onboarding | `src/cli/github/{mod,app,token,status}.rs`, `src/http/forge_admin.rs`, `src/service/forge_status.rs`, `src/delivery/github/verify.rs` | `axl github app create` (manifest flow on a loopback callback), `token` and `status`; the owner routes under `/v1/admin/github` they call; per-repo status (credential per purpose, missing permissions, rate limit); token checks by read probes and write probes on PR #0. |
| Forge store area | `src/store/forge.rs`, `src/store/{sqlite,postgres}/forge.rs` | `forge_accounts` (App installations bound to the scope) and `forge_credentials` (sealed, write-only). |
| Event bus | `src/events.rs` | Publishes changes after each commit. |
| Event sinks | `src/events_public.rs`, `src/service/event_sinks.rs`, `event_sinks` table | The public `axle.event/1` mapping (ids and states only; every `Event` variant classified) and the worker job that posts it to approved `event-sink` extensions, with one cursor per sink over the outbox, backoff and switch-off. |
| Metrics | `src/metrics.rs`, `http::metrics_router` | One `Metrics` registry (`prometheus-client`) in `AppState`, handed to the services that count; served as OpenMetrics text on the separate `AXL_METRICS_BIND` listener. |
| Health window | `src/health.rs`, `ui::admin_health` | The last hour of request timings by route, pool waits, background loop passes and slow UI requests, in one-minute slots with bounded routes; owned by `Metrics` and fed from the same calls, read by `/ui/admin/health` without Prometheus. |
| Web UI | `src/ui/`, `templates/`, `static/` | Server-rendered pages and fragments, embedded in the binary. |
| Bridge | `src/bridge/` | Stdio MCP proxy, project detection, presence loop, session file, per-request chat sessions for shared-process harnesses such as OpenCode (`natives.rs`), wake listener and per-harness wake adapters (`adapters/`). |
| Hook | `src/hook/` | Claude Code and Codex hooks; strictly fail-open. Each sends an activity report (`POST /v1/activity`): a heartbeat, plus what it saw of subagents. A `git push` sends a push report (`POST /v1/push`) with the branch's changed hunks (`src/shared/hunks.rs`, also fed by PR patches). `guard.rs` is the git pre-commit and pre-push guard (`axl guard pre-commit|pre-push`, `POST /v1/reservations/check`), also fail-open. |
| Delegations | `src/service/delegations.rs`, `src/store/delegations.rs` | The subagents a session dispatched, recorded from the hooks' activity reports. |
| Knowledge | `src/service/knowledge.rs`, `src/store/knowledge.rs`, `src/store/{sqlite,postgres}/knowledge.rs`, `src/mcp/knowledge.rs`, `src/ui/knowledge.rs`, `src/http/knowledge.rs`, `src/service/embeddings/` | A project's findings (short notes) and docs (long named Markdown documents, versioned by folding onto the open doc of the same name), in `project_findings` with their history in `project_finding_events`; the `knowledge_*` tools, the project page's Knowledge section and doc page, `/v1/knowledge`, and the embeddings job for search by meaning. |
| File reservations | `src/store/reservations.rs` (validation and the overlap rule), `src/service/tasks.rs` (`declare_paths`) | The paths a task declares it touches; overlaps with other live tasks are reported, never blocked. |
| Review jobs | `src/store/review_jobs.rs` | The local reviewer fallback: review jobs a reviewer worker claims under a lease (never the author's agent or its tokens), and the append-only receipts it posts, bound to the job's head and lease holder. |
| Token usage | `src/usage/`, `src/service/usage.rs` | `src/usage/` runs on agent machines (log parsers, cursor, billing detection, report) and holds the price table; `src/service/usage.rs` validates and stores what `POST /v1/usage` receives. |
| Install | `src/install/`, `src/service/` (service units) | Edits each harness's config with backups and a manifest; writes the launchd or systemd unit. `git_guard.rs` (with `src/cli/git_guard.rs`) writes and removes the git pre-commit and pre-push guards. |
| Enrollment | `src/http/enroll.rs`, `src/http/install_script.rs`, `src/ui/connect.rs` | Unauthenticated `/v1/enroll` and `/v1/login/*` (per-IP limited), `GET /install.sh`, and the Connect a machine and `/ui/connect` pages. |

### Vendored web UI scripts and font

Axle embeds the htmx scripts and its extensions from `static/`, and the Manrope heading font
(the Latin subset of `@fontsource-variable/manrope`, SIL OFL 1.1, with its licence as
`static/fonts/OFL.txt`) from `static/fonts/`. [`static/vendor.json`](../static/vendor.json)
records each pinned npm version, the tarball it came from and the SHA-256 of each vendored
file. `src/ui/assets.rs` serves the font as `font/woff2` under a hashed URL and rewrites the
stylesheet's `url("fonts/…")` to it, so the stylesheet's own hash follows the font. When Renovate bumps
a pin, run [`scripts/vendor-static.sh`](../scripts/vendor-static.sh) on the update branch and
commit the refreshed assets and manifest. The script needs Bash, curl, tar, jq and shasum
to download and extract the pinned npm tarballs. CI runs `scripts/vendor-static.sh --check`
offline to check that the pins match the versions used to generate the checksums and that
the checksums match the vendored files.

### Brand assets

`static/brand/` holds the Axle icon, favicon, app icons and the official Reyem Tech logo,
copied byte for byte from the HivePipe branding repo by
[`scripts/vendor-brand.sh`](../scripts/vendor-brand.sh) `<branding checkout>` (or
`BRAND_REPO`). [`static/brand/vendor.json`](../static/brand/vendor.json) records the source
commit and each file's SHA-256, and CI runs `scripts/vendor-brand.sh --check`. These marks are
used with permission and are not under Axle's licence: see
[`static/brand/NOTICE.md`](../static/brand/NOTICE.md). `src/ui/assets.rs` embeds them as bytes
and serves them under hashed `/ui/static/brand/…` URLs; the top bar's logo is inline SVG
(`ui::logo`) so it follows the theme.

The same script vendors the Axle horizontal lockups and icon PNG into `docs/assets/` for the
README, the docs and the Helm chart, pinned in
[`docs/assets/vendor.json`](assets/vendor.json) under the same licence terms
([`docs/assets/NOTICE.md`](assets/NOTICE.md)). The chart's Artifact Hub icon,
`axle-icon-opaque-512.png`, is the one generated file: the icon PNG flattened onto white.

### Token usage

The hook (`Stop` and `SessionEnd`) reads the harness's own session logs on the agent machine, turns new lines into usage records and sends them to `POST /v1/usage`. The server stores each record once, with its allocations: to the task its short-id hint names, else to the tasks the session held at the time (see [Usage per task](concepts.md#usage-per-task)). Costs are derived from the price table when a record is stored and are rewritten only by `axl usage reprice`.

### Autonomy status snapshot

The board, the top bar's counts and Needs you show autonomy's state (each project's chip, the
cards' "nudge 2 of 3", the No progress cards of stopped planning tasks) without evaluating
autonomy per request. `service::autonomy::snapshot` holds one `StatusSnapshot` per scope:

- **Publish (worker side).** The autonomy pass publishes after every run
  (`AutonomyService::tick`), computing the snapshot afresh with the batched `status_on`
  rather than from the pass's own per-project results: the pass evaluates only projects
  with work, one at a time and before its own nudges, while the UI needs every project with
  autonomy on as it is after them. `AutonomyService::run_publisher`, beside the pass on the
  leader, also republishes about 1.5 s after an autonomy-relevant event (task status and
  claims, wakes and turn ends, settings, projects merged or hidden), once per burst.
  Session presence publishes no event; the next pass covers it.
- **Store.** Each publish is kept in memory and written to `autonomy_snapshots` (one row per
  scope, JSON payload and `computed_at`; a publish computed earlier than the stored row never
  replaces it), so a process that never runs the pass can serve it. A publish that says
  something new emits `AutonomyStatusChanged`: open pages re-read the board, Home, the top
  bar and Needs you (the publisher itself ignores it).
- **Read (web side).** `AutonomyService::current_snapshot`: the in-memory snapshot while it
  is fresh (at most 60 s old, two pass intervals); else the stored row on the same terms
  (a process that does not publish re-reads the row every 5 s); else a computation of its
  own, single flight, which it publishes. A warm request makes no autonomy store call.
- **Owner actions.** Every signed-in UI `POST` is a possible autonomy change: while it runs,
  reads compute live, and before its response goes out the snapshot is published again, so
  the page after a click (pause wake-ups, a setting, the kill switch, releasing a task)
  never shows the state from before it.
- **Shown age.** The board's autonomy chip says "as of HH:MM:SS" (server time) when the
  snapshot it shows is older than 45 s.

The project page's Autonomy section still evaluates its one project live (`status`), as
it shows more than the snapshot holds (accounts, sessions, not offered tasks).

### Stats rollups

The usage page, the autonomy gate's API budget and the Metrics page's stage durations and
flake rate read **rollups** (`src/store/rollup.rs`, `<backend>/rollup.rs`,
`<backend>/task_flow.rs`, `<backend>/ci_episodes.rs`) instead of every raw row:

- **Cells:** `usage_rollup` holds one row per UTC hour (`bucket`, `YYYY-MM-DDTHH`), session,
  model, billing and task, with the record's agent, project and harness copied. Its
  measures are additive only: token and cost sums already divided by the allocation's
  `parts`, and request and unpriced counts, both per allocation and per record (counted on
  the record's lead allocation, the one with the lowest task id). The row's `cell_key` is
  built in Rust (`UsageCell::key`); the migration's backfill and the rebuild build the same
  text in SQL.
- **Writers:** `insert_usage` and `set_usage_costs` add the difference they make to the cells
  in their own transaction: merged per cell, sorted by `cell_key`, then `INSERT … ON CONFLICT
  DO UPDATE SET m = m + excluded.m`. A merge or a reprice reads the record first and adds the
  change.
- **Reads:** `usage_summary` splits its range into whole hours, read from the rollup, and the
  two partial hours at its edges, read from the raw rows. Merged agents and projects, and
  hosts, are resolved at read time by joining the small tables. The WHERE clause names only
  the filters that are set (no `($n IS NULL OR …)`, which would pin Postgres to a poor
  generic plan). A task-and-subtasks filter counts a record once across several tasks, which
  cells cannot answer, so it reads the raw rows (`usage_summary_raw`, also the reference the
  tests compare against).
- **Locks:** on Postgres a writer holds the domain's rollup lock shared, after `MERGE_LOCK`;
  a rebuild holds it exclusively, so a rebuild never interleaves with a writer. SQLite's
  single writer needs nothing more.
- **Rebuild and reconcile:** `rebuild_rollup` recomputes the hours that received rows since a
  time (or all of them) and stores the cursor in `rollup_state`. The leader reconciles every
  10 minutes from the cursor minus 15 minutes; a state of an older cell version is rebuilt
  in full. An archive import (`axl move`, merges included) rebuilds in its own transaction.
  The rollup tables are never exported, and a scope purge deletes them first.
  `axl stats rebuild` runs a rebuild by hand.
- **Task flow** (`store/process_metrics/flow.rs`): `task_flow` holds one row per task with
  the marks its stage durations run between (created, first claim, its own In PR, Merged
  and Released stages, done, first push and deployed) and its project. The first push is
  the earliest of its PRs' `task_prs.opened_at` (GitHub's `createdAt`, written by the
  projector, which refreshes the task's marks when it changes) and `linked_at`; deployed
  is its Deployed stage, or Released when reaching it finished the task (`done_at` is
  its time), so the mark never depends on the current stage settings. `task_flow_rollup` holds, per UTC hour,
  project and stage, the count and microsecond sum of the completed spans that end in that
  hour. `insert_event` and the stage inserts recompute the task's marks from the raw rows in
  their transaction and add the difference (old spans out, new ones in), so a reopen that
  clears `done_at` takes its span back out. A project merge moves the facts and recomputes
  both projects' cells. `process_metrics` reads the whole hours of its window from the
  rollup and the two partial hours from `task_flow`; in-progress samples are read live from
  the open tasks. `process_metrics_raw` keeps the raw query as the reference. On Postgres a
  task writer takes the task-flow rollup lock shared when it records the event, after its
  row locks: a rebuild only reads raw rows, so it never waits on them. The reconcile finds
  the tasks updated (or given a stage) since its cursor, the newest `tasks.updated_at`.
- **CI episodes** (`store/process_metrics/episodes.rs`): `ci_episodes` holds one fact row
  per CI failure episode of a PR head (its first failing observation and the head's next
  passing one), no hourly cells. `observe_ci` recomputes the head's episodes in the
  transaction that records a failing or passing observation (on Postgres under the domain's
  rollup lock, shared). The every-project flake rate reads three index range counts over
  it; a one-project report, and `process_metrics_raw`, read the window-function query. The reconcile recomputes the heads with
  a CI observation since its cursor, the newest CI `observed_at`.

### Delegations

Axle records the subagents a session dispatches through its harness (Claude Code's `Agent`
tool, formerly `Task`, and Codex's `spawn_agent`; see
[Codex delegations](harnesses/codex.md#delegations)) without the agent reporting them, so the record survives a compaction
or restart that kills them. `axl hook` sees every step and sends it in its activity report:

- **PreToolUse** on the Agent tool: the dispatch, with its description, brief (at most
  64 KB), subagent type, model and isolation. It is linked to the first task its brief names
  (full id or `axl-` short id) that the session's agent owns; otherwise to the session's only
  `claimed` or `planning` task, if there is exactly one.
- **SubagentStart**: the subagent's `agent_id` is attached to the session's oldest open
  dispatch of the same type that has none yet. For a subagent whose delegation is already
  done, it means the agent was resumed with new work: the delegation is `active` again.
  SubagentStart carries no brief, so it keeps the task it was linked to.
- **PostToolUse** on the Agent tool: the launch, paired by the harness's tool-use id: the
  subagent's id and, for a background subagent, its output file. A foreground subagent's
  PostToolUse comes when it has finished (`status: completed`), so it is done.
- **Any event inside a subagent** (`agent_id` set): the delegation's last activity and tool.
  **SubagentStop** marks it done, and so does any report of the subagent's
  `SubagentHandback` (its last call, which may come with no SubagentStop or PostToolUse
  after it): a delegation whose last tool is `SubagentHandback` is done, finished when that
  tool was recorded, never `quiet`, `lost` or stalled. The stored status is the only truth:
  a SubagentStart that reopens it, or a launch report that moves its subagent to another
  dispatch, clears the last tool, so the reopened row is open again. A tool
  report that lands after a delegation is done records the activity and leaves it done;
  only SubagentStart (a resume) opens one again (a new dispatch is a new delegation).
- **The task's outcome**: when a task becomes `done` or `cancelled`, its `active`
  delegations become `done` in the same write.
- **SessionStart after a resume**: open delegations become `lost` (one that recorded its
  `SubagentHandback` is already `done`); the next event from their subagent makes them
  active again. A compaction keeps running subagents, so their delegations stay active.

Stored status is `active`, `done` or `lost`; an `active` one with no activity for 5 minutes
reads as `quiet`. An `active` one with no activity for its project's `work.stall_minutes`
shows in Needs you as stalled, unless its task is `done` or `cancelled` or its task's PR is
merged or closed: that is finished work. Every activity report also counts as the session's activity (like an MCP
tool call), which renews its `claimed` and `planning` leases while it works without calling
an Axle tool. Delegations show in the resume block (per held task, `lost` ones with a
`delegation_get` hint), on the task page, and through the read-only MCP tools
`delegation_list` and `delegation_get`; each agent's last activity and tool show on the
Overview. The design note is
[2026-11-29-delegations-design.md](superpowers/specs/2026-11-29-delegations-design.md).

## A tool call, end to end

```mermaid
sequenceDiagram
    participant M as Model
    participant H as Harness
    participant B as axl bridge
    participant S as axl serve
    participant D as Database
    M->>H: call task_claim {next: true}
    H->>B: tools/call over stdio
    B->>S: POST /mcp, Authorization: Bearer, X-Axl-Host/Harness/Project/Session
    S->>S: verify token (hash), rate limit
    S->>D: resolve project, agent, session (create on first contact)
    S->>D: record tool call, renew this session's leases
    S->>D: guarded UPDATE … RETURNING (the claim)
    S->>S: publish TaskChanged (outbox row, then broadcast)
    S-->>B: JSON result, peer text framed
    B-->>H: tool result
    H-->>M: tool result
```

1. The bridge adds the token and the identity headers. The model supplies only the tool's
   arguments.
2. The server verifies the token against its stored hash and applies the per-token rate
   limit.
3. It resolves the caller's project, agent and session, creating them on first contact, and
   checks that the session belongs to the token.
4. The call counts as a heartbeat and renews the session's leases. Both writes are
   throttled per session in process (`service::throttle`): the session row is written at
   most every 30 seconds (the first call after a server start, a resume or a register
   always writes), and the leases are renewed at most every minute, or every quarter of the
   session's shortest live lease TTL if that is sooner. A session that holds no live lease
   is checked with a read and its tasks are not written; any change that hands it a lease
   (a claim, an approved plan, a task unblocked or reopened back to it) makes its next call
   renew.
5. The service runs the operation. Every guarded change, such as a claim or a status
   transition, is a single statement or transaction whose `WHERE` clause is the rule, so a
   race has exactly one winner. The current time is computed in Rust and passed in, so both
   databases behave the same.
6. After the commit, the service publishes an event, and the result goes back with all peer
   text framed.

The bridge also runs a presence loop: `POST /v1/register` at start and
`POST /v1/heartbeat` every 30 seconds. If the server is unreachable it keeps serving the
tool list and answers calls with `axle unavailable: <reason>` while it retries.

The bridge also switches to a newly installed `axl` in place (`src/bridge/reexec.rs`): it reads
stdin through its own line reader, so it can pause input at a line boundary, wait until no
request, reply, wake or reset is in flight, write a resume file and `execv` the new binary with
the same pid and pipes. The new process replays the client's `initialize` to itself, keeps the
same Axle session and sends `notifications/tools/list_changed`. See
[the CLI reference](cli.md#the-bridge-switches-to-a-new-axl-in-place).

## Stores

The `Store` trait has two implementations with the same behavior, covered by the same test
suite on both backends:

- **SQLite** (`sqlite://…`): WAL mode, one writer connection with a 5-second busy timeout,
  so guarded writes are serialised. Good for a single machine or a pod with a volume.
- **Postgres** (`postgres://…`): row locks (`FOR UPDATE SKIP LOCKED` for `claim_next`).

Both backends use the same layout: `<backend>/mod.rs` connects, runs migrations and holds an
`impl Store` that only delegates; each area (`tasks`, `messages`, `delivery`, `github`,
`wake`, `wake_queue`, `workspace`, `reservations`, `review_jobs`, `settings`, `usage`, `links`, `options`, `done_ack`, `projects`,
`knowledge`, `agents`, `hosts`, `auth`, `events`, `engine`, `forge`, `fleet`) is a module of inherent methods, and helpers more than one area
uses live in `common.rs`.

**Fleets** (`store/fleet.rs`, `service/fleet.rs`, `http/fleet.rs`): enrolled nodes
(`fleet_nodes`) claim queued runs (`fleet_runs`, with append-only `fleet_run_events`, capped
`fleet_run_logs` and sealed `fleet_run_github_tokens`) over `/v1/fleet/*`. A claim mints a
`run` token; the first session created with it binds the run (`create_session`) and turns it
`running`. A live run reserves its task: the guarded claim (`claim_locked`) and the
claimable set refuse every token but the run's own, and a follow-up run's token takes over a
task an ended run's session still holds. The `fleet-scheduler` job (every 15 s per scope, on
workers) ends runs whose lease lapsed (`lost`, with a retry in the same transaction) or whose
deadline passed (`timed_out`), settles each ended run's outcome from its task, and revokes
ended runs' GitHub tokens; every write is guarded on status and epoch, so workers running it
together change each run once.

Every store handle is bound to one **scope** (`ScopeId`). A `Storage` (`open_storage`) owns
the database and hands out the handles; `open_store` returns the handle of the database's
only scope, which is all the `axl` binary uses. A backend reaches the database only through
its `ScopedPool` (`<backend>/scoped_pool.rs`), whose `read()`, `snapshot()` and `write()`
are the only ways to a connection. On Postgres each of them begins a transaction that first
runs `set_config('axl.scope_id', <scope>, true)`, in the same batch as the `BEGIN`; the
setting ends with the transaction. The advisory locks (`TASK_LOCK`, `MERGE_LOCK`, the
settings lock) take the two-key form keyed by that scope. See
`docs/superpowers/specs/2026-11-29-scoped-storage-design.md`.

Scopes are rows of the unscoped `scopes` table; a database starts with one, `default`.
SQLite holds one (`create_scope` is refused with `SingleScope`); Postgres holds several, and
`Storage::scope` rebinds the same pool to each. Every data
table has `scope_id NOT NULL`, and natural unique keys lead with it. `tokens` is
server-level: `token_grants` lists the scopes each token may act in, and `scope_keys` maps
token, enrollment and hook hashes to a scope for lookups that run before a request has one;
both are written in the same transaction as the row. A request's scope (`X-Axl-Scope`, or
the token's only grant) must be one the token is granted and, when the state is bound to a
scope (`AppState::scope_id`, an embedder's), that scope: `require_token` refuses any other
with 403 `scope_not_served`, since the state's store would act in its own. On Postgres the `scope_id` column
defaults to `axl_current_scope()`, which reads the transaction's `axl.scope_id` and raises
42501 when it is unset, and every scoped table has forced row-level security with one
policy, `axl_scope`, whose `USING` is `scope_id = (SELECT axl_current_scope())` (an
initplan: the function runs once per statement, and an unset scope raises on the first row
reached) and whose `WITH CHECK` is `scope_id = axl_current_scope()`:
Postgres statements carry no scope filter of their own. `scopes`, `scope_keys`,
`token_grants` and `tokens` have none. `Storage::isolation` reports a runtime role the
policies do not apply to (superuser, `BYPASSRLS`, or owner of an unforced table) as
`Bypassed`; `open_storage` then refuses more than one scope (disabled ones too) and `create_scope`
refuses a second. With `AXL_MIGRATE_DATABASE_URL` the owner migrates and
`postgres/roles.rs` grants the runtime role (`tests/pg_rls.rs`, `tests/store_isolation/`).
Foreign-key checks ignore row-level security, so on Postgres every foreign key to a scoped
table is composite, `(scope_id, col) → parent (scope_id, id)`, against a unique
`(scope_id, id)` index on the parent (the `id` primary keys stay): a row naming another
scope's id is refused with 23503, which stores surface as `StoreError::Database` (services
resolve ids under row-level security first and answer not-found). A `SET NULL` key names its
column (`SET NULL (session_id)`), so `scope_id` stays. The 12 keys to the server-level
`tokens` and `scopes` stay single-column; `catalogue_fks_are_composite` pins the inventory.
SQLite keeps single-column keys, as it holds one scope. On SQLite every statement binds the scope as `?1` (the
`ScopedPool` gives it as `scope()`; helpers take it as `in_scope`): inserts write it, and
every other table reference (each `FROM`, `JOIN` and subquery) filters on
`scope_id = ?1`, so no statement reads or changes another scope's rows. The other binds are
numbered `?2…`, never anonymous. `tests/sqlite_scope_lint.rs` reads the SQLite store's SQL
and fails on an unfiltered table reference, an anonymous `?` beside `?1`, a bind count that
misses a placeholder, or a scoped call that does not bind the scope first; statements built
with `format!` (the archive) are reviewed by hand. Two triggers per table abort an insert
that leaves `scope_id` empty and any change of it. An archive leaves `scope_id` out: import takes the target
handle's scope, and the header records the source scope.

**Receipts.** `message_recipients` holds one row per recipient of a message (agent,
session, or the human: both NULL). Agent-, session- and human-addressed mail gets its row at
send time. Project broadcasts and task-thread posts get an agent's row lazily, when that
agent reads or acks its inbox (`materialize`, from the `pending_messages!` rule), since who
is due them depends on cursors and task ownership at read time. The human's row for an
agent's post in the thread of a task the human created is written at send time, in the same
transaction (`insert_message`), so the human never has pending mail: its unread count, Needs
you and the urgent-task list read the partial index `message_recipients_human_open` (its
unacked rows) instead of scanning `messages` on every page
(`human_reads_use_the_human_open_index_sqlite` pins the SQLite plan).

### Extension points

The supported way to embed the server is `axle::embed::ServerBuilder`
([embedding.md](embedding.md)): `axl serve` is built with it, and an embedder adds
background jobs (`with_job`), event subscribers (`with_event_subscriber`), HTTP routes behind
the core's auth (`with_routes`, `with_auth`), MCP tools (`with_mcp_tools`), delivery engine
rules, action handlers, snapshot facts, forge routing and GitHub credentials
(`with_engine_rule`, `with_action_handler`, `with_observer_extension`, `with_forge_scopes`,
`with_github`) and a task lifecycle policy (`with_lifecycle_policy`) without copying
`serve`. The builder starts every
job, subscriber and server-owned task (the leader campaign, the metrics listener) under one
supervisor that restarts a failed job with a backoff and bounds shutdown (`JOB_DRAIN`). The
`AppState` seams below predate it and still work; the builder's methods call them.

An embedder that serves several scopes from one process builds one `AppState` per scope
(over `Storage::scope`) and uses these instead of the binary's environment and tickers:

- **GitHub credentials.** `AppState::with_github(read, merge)` sets the scope's providers
  (`GithubCredentials`, asked per repository and purpose): `state.github`, a fresh engine
  handle, and the **Merge PR** client (`ByPurpose`, only when a merge provider is given).
  `delivery::engine::runner::Engine::from_state` builds the scope's delivery engine over the
  read provider. The binary calls `with_github` with `AXL_GITHUB_TOKEN` and
  `AXL_GITHUB_MERGE_TOKEN`.
- **Forge webhooks.** One URL serves every scope. `AppState::with_forge_scopes` takes a
  `http::forge::ForgeScopes`: `for_installation(forge, host, external_id)` returns the
  scope states a verified delivery from that installation goes to (from the embedder's own
  index), and `scope(id)` the state an install callback's signed `state` names. Each target
  applies its own installation binding, dedupe, health record and enqueue. Without it the
  receiving state is the only target; `with_scope_id` tells it which scope it serves, for
  the install callback. A repository webhook's `?hook=` id routes like
  `/hooks/delivery/{hook_id}` (`Storage::scope_of_key`). `service::forge_webhooks::run_prune`
  prunes the webhook log; `Engine::reconcile_every` reads webhook health.
- **Scheduling.** `AppState::tick_once` runs one pass of the wake, handoff and autonomy
  loops `axl serve` runs on timers. `WakeService::next_due` says when the wake loop next has
  timed work (a receiver lease or reservation end, a task lease expiry, a settled flush);
  it does not cover work that waits for a free session, so call `tick_once` at
  `min(next_due, last tick + TICK)`. `Engine::tick_once(reconcile)` runs one delivery engine
  pass (enqueue, drain, project, rule pass) and `Engine::next_wake_in` says when queued work
  is next due. The handoff bus subscriber stays a task per `AppState`.
- **Archive sequence numbers.** `messages.seq` and `setting_events.seq` are identities
  shared by every scope of a Postgres database, so an import (plain or merge) shifts the
  archive's numbers (`SeqShift`) past the highest any scope has used: `MergeDb::max_of`
  reads the identity sequence as well as the scope's rows. With one scope and an empty
  target the shift is zero.
- **Offboarding.** `Storage::disable_scope` flips the scope to `disabled`: `scope` and
  `scope_of_key` answer `None`, `token_scopes` leaves it out and `check_token` refuses in it,
  so even a handle taken earlier stops authenticating. Its keys, grants, tokens and rows
  stay, and `enable_scope` undoes it. `default` cannot be disabled (`DefaultScope`; on
  SQLite, which holds only it, always): every storage binds it when it opens, so it is
  never purged and some scope always stays active (`LastActiveScope` guards the rest). `disabled_scope` hands out a
  handle for a final `archive_export`. `purge_scope(scope, batch, now)` then deletes the
  disabled scope's rows in short transactions of at most `batch` rows, children before
  parents (`PURGE_ORDER`, self-references nulled first, every statement filtered on
  `scope_id` as well as by row-level security); the call that finds every table empty
  removes the scope's keys and grants, revokes the tokens left with no grant, moves the key
  of a token still granted elsewhere to its oldest other grant, and deletes the `scopes`
  row (`done`). Purging an active scope is refused (`ScopeActive`). Every scoped table has
  an index leading with `scope_id`, so each batch and each parent's foreign-key check is an
  index range.
- **Stale handles.** Stop a scope's `AppState` (tickers, engine, SSE) before purging it.
  `check_token` already refuses requests in a disabled scope; a write by a loop still running
  is deleted by a later purge call, but one that commits after the final call keeps the
  deleted scope's id. Nothing guards every write against that.

Migrations are embedded and run at every start. `0001`–`0015` are sequential; later ones
are named `YYYYMMDDHHMM_name.sql` so parallel branches never collide, and sqlx applies a
pending lower version even after a higher one ran (see `AGENTS.md`, "Migration versions").
History is append-only: task events and
messages are never rewritten; an edit records the previous value.

## Delivery engine

For running it (credentials, webhooks, failure classes, retention, upgrading), see the
operator guide, [Delivery engine](engine.md).

The forge-neutral delivery engine (design:
`docs/superpowers/specs/2026-12-09-delivery-engine-design.md`) is the one system that tracks
delivery; it runs whenever a GitHub credential is configured (DE 8/8 removed the old GitHub
poller). A trigger (a reconcile every `AXL_ENGINE_RECONCILE_SECS` while webhooks are healthy,
else every `AXL_GITHUB_POLL_SECS`; a webhook, which the request stores on its
`forge_webhook_deliveries` row and answers at once, and the `webhook-deliveries` job works
(`forge::drain_webhook_deliveries`: leased claims, renewed every 30 s while a delivery runs
and dropped unsettled once lost, retries with backoff); a nudge from the
engine handle: **Recheck now**,
a UI merge) enqueues work in `engine_work`; the observer claims it, reads the forge through
the `Forge` trait and stores neutral `PrSnapshot`s in `pr_snapshots`. Everything
GitHub-specific (GraphQL, REST, the 20 % rate-budget cap) lives behind the adapter in
`src/delivery/engine/github/`. Each repository is read with the credential
`CredentialResolver` picks for it (the GitHub App installation, a stored token or the env
token); the adapter's transport keeps one lane of permits, backoff and rate-budget share per
credential, and `pr_snapshots.credential` records which one read the snapshot (a label such
as `app:installation/7`, never token text). Snapshots age out under
`AXL_ENGINE_LOG_RETENTION_DAYS`.

Right after a snapshot is stored, the **projector** (`project.rs`) writes what it says to
Axle's own rows through `DeliveryService`: the PR row's state, head, base and `mergeable`
word, conflict episodes, CI, file reservations (once per head), review state, rounds and
findings, cross-task stack parents, the fallback match by short id (with its candidates on the
engine handle), the source's health, and two notes that need the row's previous state (the
restack note after a stacked parent is force-pushed and the note when GitHub retargeted a
stacked PR itself). It records state and never decides.

After each drain the rule pass (`rules.rs`) runs the pure decider (`decide/`: one module per
rule, `decide(registry, snapshot, marks, ctx, now)` returns one `Action`, `Skip` or
`Satisfied` per registered rule) for every in-flight PR with a snapshot, and for
`SETTLED_FOLLOW` (30 minutes) for tasks that just left the in-flight set
(`Store::delivery_settled`). For merged PRs of projects with a GitHub Released or Deployed
stage the observer also reads releases, deployments and compares into `PrSnapshot::delivery`,
so the release rules stay pure. The executor (`execute.rs`) performs the actions of the rules
the engine owns (`owners.rs`: every built-in rule, and an embedder's rule set to `engine` in
`delivery.engine_rules`), each claimed in the `engine_sends` ledger first, through
`perform.rs` (`DeliveryService` effects, `GithubClient` writes); it writes each decision to
`engine_actions`, one row per PR, head, rule, task and decision (a repeat only bumps `seen_count`).
An embedder's rule in shadow is recorded only (the Engine page's Activity tab shows it as
**not sent (shadow)**); because the legacy poller has no counterpart, Axle writes no
comparison row for it to `engine_shadow_diffs`. Before acting, the backfill (`backfill.rs`)
reads what a pre-0.2.0 server's poller already did (its review marks, notes, completions and
stages) so nothing is sent twice across the upgrade. Reviewer specifics (Codex's trigger,
receipts and badges) sit behind the `ReviewService` trait (`review.rs`).

Left from the poller for a future cleanup: the `github_etags` table (its conditional-GET
cache, now used only by `GithubClient::get`) and the `task_prs.review_cursor` /
`review_comment_cursor` columns (frozen).

### Extending the engine

An embedder (a crate that uses `axle` as a library) adds its own rules, actions and snapshot
facts without forking, through `ServerBuilder` (`with_engine_rule`, `with_action_handler`,
`with_observer_extension`; see [embedding.md](embedding.md#delivery-engine)) or the
`AppState` setters below (each defaults to the built-in behaviour):

- **Rules.** `AppState::with_engine_rules(RuleRegistry)`. A rule implements
  `delivery::engine::Rule` (`id`, `label`, and a pure `decide(snapshot, marks, ctx, now)` that
  returns an action or a skip with its reason on every run). Start from
  `RuleRegistry::builtin()` and `register` yours: ids are unique (`RegistryError::DuplicateRule`)
  and stored as the rule word, and the label shows on the Engine page and the task page.
  `RuleContext::extensions` carries embedder data to rules (`RulePass::with_extensions`).
  An embedder's rule is recorded only until `delivery.engine_rules` sets it to `engine`; its
  actions show on the Engine page's Activity tab as **not sent (shadow)**. Since the legacy
  poller has no counterpart for that rule, Axle writes no `engine_shadow_diffs` comparison row.
- **Actions.** A rule returns `ActionKind::Custom { kind, payload }`, and
  `AppState::with_action_handlers(ActionHandlers)` registers an `ActionHandler` per kind (a
  built-in kind word is refused). In shadow the executor only records the action
  (`pending`); a custom kind without a handler is recorded `skipped`, "no handler for action
  kind …". Once the rule is set to `engine`, the executor calls `execute`.
- **Snapshot facts.** `AppState::with_observer_extensions(vec![...])`. An
  `ObserverExtension` (`key`, async `extend(repo, snapshot)`) runs after each forge read and
  before the snapshot is stored, four calls at a time, each bounded by 5 seconds; its value
  lands in `PrSnapshot::extra[key]`, which rules read with `snapshot.extra::<T>(key)`. A
  failed or slow call leaves the key absent and records its error class in
  `PrSnapshot::extra_errors`; it never fails the observe. Snapshots are stored as JSON, so
  the extra facts need no migration.

## Event bus

Each change is first written to an `outbox` table, then broadcast in process to subscribers
(a 1024-event buffer each). The `/v1/events` stream filters events per session; the UI's
`/ui/live` stream re-renders the affected fragments. Events are wake-up hints: a subscriber
that lags gets a `Lagged` event and re-reads, and everything durable stays available through
inboxes and tasks.

## Stateless MCP

`/mcp` keeps no MCP session (`src/mcp/mod.rs`: rmcp's `legacy_session_mode` off, with
`NeverSessionManager`). `initialize` is answered without an `Mcp-Session-Id`; every
`tools/list` and `tools/call` POST is served on its own, from the bearer token and the
`X-Axl-*` headers alone, so a request needs no earlier `initialize` on the same replica,
and a restart or a different replica behind the load balancer never answers 404 for an
expired session. A client's leftover `Mcp-Session-Id` is ignored for routing (identity still
derives a session from it when no `X-Axl-Session` is sent). `GET` and `DELETE` on `/mcp`
answer 405: the server pushes nothing over MCP. Wakes and live updates travel on
`/v1/events`, the bridge's `notifications/tools/list_changed` goes to its harness over
stdio, and the Claude Code socket wake is written by the bridge on the agent's machine.
Each tool call is a POST answered with one short SSE stream that carries the result.

## Process roles

`axl serve` runs in one of three roles (`--role`, else `AXL_ROLE`, default `all`):

| Role | Serves | Runs |
|---|---|---|
| `web` (alias `api`) | `/v1`, `/mcp`, `/ui`, the SSE streams, the probes | no background work: no tickers, no delivery engine, no `JobSpec::on_workers` job; it never campaigns for the leader lease |
| `worker` | `/healthz`, `/readyz` and metrics only | the background work: the wake, handoff and autonomy tickers, the autonomy snapshot publisher, the stats reconciler, the credential refresh and the delivery engine, behind the leader lease on Postgres (on SQLite it always leads), plus every `on_workers` job |
| `all` | everything `web` serves | everything `worker` runs |

The two halves meet only through the database: a change made by a `web` process reaches a
`worker` (and back) as rows plus an outbox event (see [Running more than one
replica](#running-more-than-one-replica)), never through process memory. The UI reads the
autonomy snapshot the leader publishes, so a `web` process never computes autonomy itself.

`GET /readyz` answers plain `ok` for probes. Asked for JSON (`Accept: application/json`) it
answers `{"status":"ok","role":"web","version":"…"}`, and where background work runs also
`"leader": true|false`, whether this process holds the lease now. `axl status` asks for it
and shows the role.

### `all` as two processes

By default `axl serve --role all` is a small supervisor (`src/supervise/`), on SQLite and
Postgres alike. It binds `AXL_BIND` with the startup listener (`/healthz` 200, `/readyz` 503)
while it runs the pending migrations once, under the usual lock, then releases the port and
starts two children of the same binary: `serve --role web` on `AXL_BIND`, and `serve --role
worker` on `AXL_WORKER_BIND` (by default loopback port 0: the kernel picks a free port, and
the worker's `starting on` line tells the supervisor, which passes it to the web child on its
stdin). Each child still opens
the store the usual way and finds nothing pending.

- **Logs:** each child's lines are prefixed `[web] ` or `[worker] `.
- **Restarts:** a child that exits non-zero or by a signal restarts after 1 s, doubling to
  30 s, reset after a minute up; 5 failures of one child within 5 minutes stop the other and
  exit 1, for the service manager to handle. A child that exits 0 stopped on purpose (systemd
  and a terminal signal the whole group): the supervisor stops the other and exits 0.
- **Signals:** SIGTERM and SIGINT are forwarded as SIGTERM; a child still running 12 s later
  is killed. Each child's stdin is a pipe from the supervisor: a supervised child
  (`AXL_SUPERVISED=1`) stops when it reads EOF, so killing the supervisor outright leaves no
  child holding the ports.
- **Readiness:** the web child's JSON `/readyz` adds `"worker"`, the worker child's own
  answer (or `{"status":"unreachable"}`), asked with a 1 s timeout, so `axl status` shows
  both from one address. Plain probes never wait on the worker.
- **Metrics:** unless `AXL_WORKER_METRICS_BIND` gives the worker a listener, the worker
  serves `/metrics` on its loopback probe port and the web child's `/metrics` merges it, every
  sample labelled `role`.
- **Escape hatch:** `AXL_SUPERVISE=off` runs every role in one process. An in-memory SQLite
  database, and a non-Unix build, always do.

**SQLite with two processes.** Both children write the same file: WAL, the busy timeout
(`AXL_SQLITE_BUSY_TIMEOUT_SECS`) and `BEGIN IMMEDIATE` for every write transaction make a
writer wait its turn instead of failing. Events cross between them through the outbox: the
relay polls it every 250 ms on SQLite (which has no `LISTEN`), reading only rows after its
cursor, since SQLite commits outbox rows in order. Cluster locks (`Store::cluster_lock`,
wake routing and **Merge PR**) are OS file locks in `<database>.locks/`, so they hold across
both processes.

**Upgrading to a release with the supervisor.** `axl serve` with role `all` (the default,
and what `axl service` and the chart's single Deployment run) now starts two processes where
it started one. Each opens its own database pool, so on Postgres the connections per host
roughly double: two runtime pools (`AXL_DB_POOL_SIZE` each), and the leader connection and
relay listener per process; size `max_connections` for it, or set `AXL_SUPERVISE=off` to keep
one process. The worker listens on a free loopback port of its own, and leftover backup
files are swept only when 15 minutes old. Nothing else changes for clients: the API, MCP
and UI stay on `AXL_BIND`.

On Kubernetes with Postgres, the chart's `worker.enabled` splits the roles into two
Deployments ([kubernetes](deploy/kubernetes.md)): `<fullname>` runs `web` behind the
Service and may autoscale; `<fullname>-worker` runs `worker`, with no Service port beyond
its probes and metrics.

## Running more than one replica

With Postgres, Axle runs as several replicas behind one Service. SQLite stays one replica:
its database is one file on one volume, served by one machine (the supervisor's web and
worker processes, see [`all` as two processes](#all-as-two-processes)), and the Helm chart refuses
`replicaCount` above 1 with it (in the schema and in the template).

Requirements for more than one replica:

- **Postgres, over a direct connection.** `DATABASE_URL` must reach Postgres directly or
  through a session-mode pooler, never pgbouncer (or another pooler) in transaction mode:
  the leader lease holds a session-level advisory lock, the event relay `LISTEN`s for the
  outbox `NOTIFY`, and the migrator holds sqlx's session lock. All three need the same
  backend session across queries, which transaction pooling does not give.
- **Synchronised clocks** (NTP): the leader heartbeat compares replica clocks.
- **Connections:** each replica opens `AXL_DB_POOL_SIZE` plus the leader connection, the
  relay's listener and up to 8 cluster-lock connections
  ([configuration](configuration.md#database_url)); count them toward `max_connections`.
  [Threads, pool and replicas](configuration.md#threads-pool-and-replicas) covers sizing
  the pool and runtime threads, and why to add replicas rather than processes per pod.
- **Long-lived streams:** `/v1/events` and `/ui/live` are SSE streams that a client keeps
  open; the proxy in front must not buffer them and must allow hour-long idle reads (the
  chart sets this for ingress-nginx). Any replica serves any request: no sticky sessions.

What used to hold the server to one replica, and where it lives now:

- **Event bus:** each replica writes events to the outbox and relays every replica's rows
  to its own subscribers (`LISTEN/NOTIFY`, with a poll as the safety net), so a stream on
  one replica sees changes made on another.
- **Background loops** (wake, retention, autonomy, handoff, the GitHub poller) run on one
  elected leader at a time (the leader lease below).
- **MCP** is stateless: any replica answers any `/mcp` request.

- **UI sessions** (`ui_sessions`, scoped): one row per session, keyed by the SHA-256 of the
  cookie value (the value itself is never stored), with the CSRF token, who signed in, and
  `created_at`, `last_seen` and `expires_at` (12 hours after login, never extended). Every
  `/ui` request reads its session (one primary-key read; `last_seen` is written at most every
  5 minutes), so a login on one replica works on every other and a logout ends the session
  everywhere. Starting a session deletes the expired ones. The cookie and CSRF rules are
  unchanged ([web UI](web-ui.md#sessions)).
- **Login, enroll and webhook limits** (`rate_buckets`, scoped): the same token buckets as
  before (10 a minute per client IP for UI login, enroll, device login and backup; 60 a
  minute per delivery hook), one row per limiter and
  key, taken with one guarded upsert so concurrent requests on any replica each see the one
  before. A request that finds its bucket full deletes the limiter's buckets idle for a whole
  refill. A store error refuses the request (429, retry after 1 second). The forge webhook's
  limit (600 a minute per App or hook) is kept in each replica's memory instead, so N
  replicas take up to N × 600 a minute, and its health counts are buffered per replica and
  written every 5 seconds (`WebhookHealthBuffer`): a crash loses up to 5 seconds of them.
- **Wake routing and UI merges** take cluster locks (`Store::cluster_lock`) as well as
  their in-process locks. Routing that contends for one project's sessions
  (`WakeService::lock_projects`) holds a lock per project, and **Merge PR** from the task
  page (`DeliveryService::merge_from_ui`) one per task, so two replicas never route the same
  project's sessions at once or submit one task's merge twice; the findings embeddings pass
takes one per scope, so worker replicas never embed the same notes twice. On Postgres each is a
  transaction-level advisory lock (`(class, hashtext(schema:scope:key))`,
  classes "axlq" for routing, "axlu" for merges and "axlh" for embeddings, apart from every other lock class and
  from the leader lease's one-key lock), held by a transaction on a dedicated lock pool per
  kind (4 connections for routing, 2 for merges, 2 for embeddings, per replica: `postgres::locks::pool_size`,
  outside `AXL_DB_POOL_SIZE`, so holders never starve the queries they serialise and slow
  merges never block routing). A caller tries all its keys at once
  (`pg_try_advisory_xact_lock`); one that misses any releases what it got and its
  connection, and retries with a short backoff for up to 30 seconds, so nobody waits while
  holding a lock (no deadlocks) or a pooled connection. Dropping the guard rolls the
  transaction back, so a cancelled request leaks no lock, and a replica that dies loses its
  locks with its session. The in-process locks stay in front, so within a replica only one
  caller per project or task tries the database. On SQLite (one process) the cluster guard
  holds nothing. A busy session's steer is reserved in the database
  (`sessions.steer_until`, `Store::reserve_session_steer`), so replicas steer it once.
- **Owner grants** (`admin_grants`, scoped): the requests `axl move`, `axl db backup`,
  `axl host rename` and `axl github` make and the grants they get, as SHA-256 hashes of the
  device code, the user code and the grant only. A request started on one replica is
  approved at `/ui/move-grant` on another, polled on a third (the approved row becomes
  `issued` in one guarded statement, so exactly one poll gets the grant), and the grant
  opens the owner routes on every replica for its hour. Ended rows are deleted when the next
  request starts. A store error refuses the grant.
- **Device login `slow_down`** (`enrollments.last_polled_at`): a poll that answered
  `pending` stamps the row, so a poll sooner than the interval on any replica answers
  `slow_down`.
- **The read token's expiry** (`github_health.token_expires_at` and `token_expires_label`,
  on the `token` row): the soonest expiry among the read credentials in use, and which one
  it is. The engine runs on the leader only, so it stores the expiry GitHub reports (on a change) and
  every replica's project page reads it from there.
- **Already shared through the outbox relay:** engine nudges (Recheck, webhooks) are queued
  in the store (`enqueue_nudge`, `enqueue_hints`) before their `EngineNudge` hint, and the
  fallback match's PR candidates reach every replica as `EngineCandidates` events (a replica
  that starts later shows them after the leader's next read of the repo's recent PRs).
  Settings caches clear on the relayed `SettingsChanged`, and the top bar's pulse is computed
  per replica from relayed events.
- **Per-replica caches with a TTL:** the GitHub credential resolver caches the stored App for
  up to 5 minutes and accounts, stored tokens and the token policy for 60 seconds; a change
  made on one replica reaches the others when that runs out.
- **Per-token API limits stay per replica** (in memory): with N replicas behind a load
  balancer a token may make up to N times `AXL_RATE_LIMIT_PER_SEC`. They bound a runaway
  client, not an attacker, and a database write per API call would cost more than they
  protect. An embedder's extension-route limits (`embed::routes`) are per replica too.

**Rollouts.** The chart rolls Postgres out with `RollingUpdate`, `maxSurge: 1` and
`maxUnavailable: 0`: each new pod migrates (its `migrate` init container) and turns ready
before an old one stops, and the old pods keep serving on the new schema because releases
only expand it (`AGENTS.md`, "Migration versions"). With more than one replica the chart
adds a PodDisruptionBudget (`minAvailable: 1`) and spreads the pods across nodes
(`topologySpreadConstraints` on `kubernetes.io/hostname`, `ScheduleAnyway`). SQLite uses
`Recreate`: the old pod stops before the new one opens the file. **Rollback** (`helm
rollback`, or an old pod restarting mid-rollout) works across additive migrations when the
older release is newer than v0.2.6; v0.2.6 and earlier refuse a schema they do not know
([releasing](releasing.md#schema-changes-across-releases)).

Steady-state database load on Postgres: while the relay's `LISTEN` is connected, `NOTIFY`
wakes it for each outbox row and its outbox poll is only a 30-second safety net (SQLite, and
Postgres while `LISTEN` is down or reconnecting, poll every 1.5 seconds). The wake and
handoff tickers start each Postgres pass with one `EXISTS` read (`Store::wake_tick_due`,
`Store::handoff_tick_due`) and skip the rest of the pass when it finds nothing; SQLite runs
every pass in full. `cargo test --test server idle_polls:: -- --ignored --nocapture` prints the store
calls per minute of the background loops on an idle store.

The background leader lease (`service::leader`, one advisory lock on a dedicated
connection per `all` or `worker` replica) sends one query every 10 seconds
(`POLL_EVERY`): the leader probes its session, a follower tries the lock. That is six
queries a minute per replica (thirty before, at 2 seconds). A leader whose probe does not
answer within 2 seconds of its due time (`IO_TIMEOUT`) ends its term, so a live leader
renews well inside its 12-second window (`LEADER_WINDOW`). A replica that wins the lock on
its first attempt after boot starts the loops after 5 seconds (`STARTUP_GRACE`); one that
takes a lock someone else held waits 13 seconds (`TAKEOVER_GRACE`), the old leader's whole
window plus a margin. Failover after the leader's session ends therefore takes 13 to 23
seconds (`FAILOVER_MAX`; it was about 7 at the 2-second poll).

The lock alone cannot tell a first attempt's clean start from a takeover: Postgres may have
just ended a live leader's session (a terminated backend, a server restart) while that
leader still runs its loops for the rest of its window. So the leader also keeps a durable
heartbeat, one unscoped row for the whole database (`leader_heartbeat`: the holder's random
id and a time from its `Clock`). It stamps the row on the lock session itself: once when it
wins the lock, before work can start, and as every session probe, each time with the instant
the term's window is measured from. So a term starts or renews only when its stamp is stored
(a lost session fails the stamp), the stored time is never older than the term it could
still be running, and the probe stays one query per poll. A replica that wins the lock on
its first attempt reads the row (`Store::leader_heartbeat`) before stamping its own: younger
than 12 seconds, it waits until that window has passed, never less than 5 seconds
(`service::leader::startup_grace`); missing or older, it starts after 5 seconds. A failed
read waits the full takeover grace. The age compares two replicas' clocks, so it assumes
they are synchronised; a stamp ahead of the reader's clock waits the whole window. A network
partition keeps the lock held until Postgres notices the dead connection, longer than that
window.

Bridge heartbeats are the busiest request on a Postgres server (every live session, every
30 seconds), so on Postgres the heartbeat path is trimmed (`ServerConfig::trims_heartbeats`);
SQLite runs every beat in full. Presence is written at most every half `presence_stale`
(45 seconds), so `last_heartbeat_at` stays under about 60 seconds old while beats arrive. A
beat whose turn state, wake channel and pane match both the session row (read anyway to
check the token) and what this process last wrote for it (`service::throttle`) writes none of
them and runs none of the routing an idle report triggers; the wake and handoff tickers cover
that within 15 seconds, and the report is written again every 5 minutes. A newer report time
with nothing else changed writes only the time (one `report_turn_at`, no routing), so the
ordering guard keeps refusing older reports. A beat that carries any change is written at
once, and a resume (SessionStart, which may record another pane) makes the next beat full. A bridge sends `"summary": false`, so a Postgres server skips
the unread count, the held tasks and the agent and project reads behind them. The token check
and the session read are never cached: a revoked token or a hidden session takes effect on
the next beat. `report_turn_at` is one statement on Postgres. `cargo test --test
heartbeat_calls -- --nocapture` prints the store calls of ten minutes of beats by mode.

## Further reading

- [Concepts](concepts.md) for the rules the services enforce.
- [Back up and restore](deploy/backup.md) for what a database backup, an archive and
  `axl move` each carry.
- The [design records](README.md#design-records) for the original reasoning.
