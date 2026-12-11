# Embedding API: `ServerBuilder` — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** `axl serve` and the SaaS build the server through one typed `ServerBuilder`, and the
SaaS adds jobs, event subscribers, routes, sign-in, MCP tools, engine rules and lifecycle
policy without forking.

**Spec:** `docs/superpowers/specs/2026-12-10-server-builder-embedding-design.md`.

**Task:** axl-5cf4f0e1. Every PR below gets its own Axle subtask up front, with the task's
short id in the branch name.

## Global constraints

- **Baseline.** Every PR assumes #271 (DE 8/8, remove the poller) is merged. PRs 1-4 stack
  on `feat/axl-45b73dee-remove-poller` and can start now. PRs 5-6 need #273 (HS 2/9,
  `LeaderLease`) and stack on `feat/axl-32ea9577-leader-lease` or on `main` once it merges.
- **Serialized.** All six PRs touch `src/http/mod.rs` and `src/embed/`. They land in order,
  as one `gh stack`. Rebase only the head of the queue; never `gh stack merge`.
- **No behaviour change for `axl serve`.** Same log lines, env vars, routes, MCP catalog,
  authorization. Each PR has a parity test (job names, route paths).
- **Owner decisions first.** PR 2 needs D1 (CSRF) answered. PR 1 needs D2 (compat promise)
  and D5 (policy timing). D3 (wake channels) gates only the unscheduled PR 7. D4 (config)
  affects only docs and contexts.
- **Store changes** go in both backends with `store_matrix!` tests and the timed delegate in
  `store/metered.rs` (plus `tests/common/pausing_store.rs`). Only PR 4 changes the store.
  No migration is expected; if one is needed, name it `YYYYMMDDHHMM_name.sql` in both
  directories.
- **Docs in the same PR:** new `docs/embedding.md` (the embedder guide) grows with each PR;
  `docs/architecture.md` "Extension points" points to it; `docs/configuration.md`,
  `docs/engine.md` and `docs/cli.md` where a PR changes what users see.
- **Commits:** conventional. PR 1-4 and 6 are `feat:`/`refactor:`; deprecations in PR 6 are
  not breaking. No `feat!` unless D2 says so.
- **Local review** before each push, per `whoami`'s `review_local`.

## PR breakdown

| # | PR | Depends on | Can start |
|---|---|---|---|
| 1 | Foundation: builder, contexts, supervisor, every-replica jobs, subscribers, `LifecyclePolicy` + `BuiltinPolicy` | #271 | now |
| 2 | Routes and `with_auth` (core admission, CSRF, roles) | PR 1, D1 | now (after PR 1) |
| 3 | MCP tools seam and engine seams on the builder | PR 2 | now (after PR 2) |
| 4 | Engine capabilities and `/v1/engine/*` | PR 3 | now (after PR 3) |
| 5 | Once-per-cluster jobs on `LeaderLease`; built-in leader loops and the stall policy job | PR 4, #273 | after #273 |
| 6 | Migrate the remaining built-ins, deprecate adapters, docs | PR 5 | after #273 |
| 7 | (unscheduled) wake channels, `with_ui_pages`, forge/reviewer seams | PR 6, D3 | gated |

Domain-specific SaaS seams are not in this plan. They are designed after the owner names
the first 2-3 SaaS features.

---

## PR 1: Foundation

**Scope.** `axle::embed` module; `ServerBuilder`, `Server`, `Running`, `BuildError`;
`ServerContext`, `ScopeContext`, `ScopeDirectory` (fixed one-scope default); the
supervisor (`JoinSet`, restart backoff, `JOB_DRAIN`, `ShutdownReport`,
`axl_job_restarts_total`); `with_job` for `Placement::EveryReplica` only (a cluster job is
a `BuildError` until PR 5); `with_event_subscriber` (`Source::All`/`Local`, `resync` on
lag); `LifecyclePolicy` trait and `BuiltinPolicy` as a move of the existing decisions
(lease length, `resume_decision`/`gap`, plan gate default and keep-on-release, auto-complete
narrowing, release permission, handoff rules); `with_lifecycle_policy`. `axl serve` moves
onto the builder. `Event` gets `#[non_exhaustive]`.

`build()` does no I/O and spawns nothing. On #271 the bus does not spawn a relay, so no
change there; PR 5 handles #273's constructor spawn.

**Files.** `src/embed/{mod,builder,server,context,supervisor,job,subscriber,policy}.rs` (new);
`src/lib.rs`; `src/http/mod.rs` (shared internal constructor, `AppState::new` delegates);
`src/main.rs` (`serve`); `src/events.rs` (`#[non_exhaustive]`);
`src/service/{tasks,autonomy/mod,autonomy/rules,handoff/mod,handoff/rules}.rs` (call the
policy); `src/delivery/engine/decide/auto_complete.rs` (policy AND);
`docs/embedding.md` (new), `docs/architecture.md`.

**Acceptance.**
- `axl serve` starts the same loops and routes (parity test) and logs the same lines.
- A test embedder registers an every-replica job and a subscriber without touching
  `AppState`.
- `build()` errors leave no task running.
- Every existing lifecycle test passes through `BuiltinPolicy` unchanged.

**Tests.** `tests/embed_build.rs` (validation, no side effects); `tests/embed_jobs.rs`
(cadence under paused time, cancel, panic restart, abort after `JOB_DRAIN`,
`spawn_child`); `tests/embed_events.rs` (`Local` vs `All`, lag → `resync`, slow subscriber
isolation); `tests/embed_policy.rs` (a test policy changes lease length and nudge count;
guard rails hold: lease bounds, auto-complete only narrows, a decision that loses a race is
dropped).

## PR 2: Routes and `with_auth`

**Scope.** `with_routes` with `ExtRoutes` (records `(method, path)`), reserved prefixes,
conflict detection; `RouteAuth::{Bearer, Principal{min_role}, Public}`; server-owned
middleware order; `Authenticator`, `Principal`, `Credential::{Bearer, Ambient}`, `Grant`,
`Role`; core admission (scope via `check_scope`, disabled scopes dropped, per-subject rate
limit, CSRF per D1, role, `Actor::Human` with the subject in the event note); the default
mapping (UI session → Ambient/Owner, admin grant → Owner, agent token → Viewer); routes not
mounted in `AXL_ROLE=worker` (once #273 is in; before that, no role exists).

**Files.** `src/embed/{routes,auth}.rs` (new); `src/http/mod.rs` (`router` composes
contributions); `src/http/scope.rs` (admit a principal's grants); `src/ui/mod.rs` (expose
the session lookup and `constant_time_eq` to `embed::auth`); `docs/embedding.md`.

**Acceptance.**
- An extension route under each `RouteAuth` works; one under `/v1` or duplicating another
  fails `build()`.
- A principal cannot act in a scope it has no grant for, nor in a disabled one.
- An Ambient non-GET without the CSRF header, or with a foreign `Origin`, is 403; Bearer is
  exempt.
- `AuthError` or a panic in `authenticate` is 401, never a pass.
- `/v1` agent endpoints, `/mcp` and `/ui` behave as before.

**Tests.** `tests/embed_http.rs` with a fake `Authenticator`: each case above, roles,
server headers present on extension responses (`version_headers`), parity of the core
router's paths.

## PR 3: MCP tools and engine seams on the builder

**Scope.** `with_mcp_tools` (`ExtTool`, `ToolHandler`, `ToolContext`, `ToolOutput` with
`peer_text` framing); `AxleMcp` merges `list_tools` and dispatches `call_tool` by name after
`identify`; name conflicts fail `build()`. Builder forms of the engine seams:
`with_engine_rule`, `with_action_handler`, `with_observer_extension`, `with_forge_scopes`,
`with_github`, all running the existing `RegistryError` checks in `build()`. The `AppState`
setters stay and delegate.

**Files.** `src/embed/tools.rs` (new); `src/mcp/mod.rs` (merged handler around the
`#[tool_router]`); `src/embed/builder.rs`; `src/http/mod.rs`; `docs/embedding.md`,
`docs/mcp-tools.md` (a note that embedders can add tools).

**Acceptance.**
- `tools/list` shows the 22 core tools then the extension's; core order unchanged.
- An extension tool gets the resolved agent, project, session and scope; it takes no
  identity argument.
- A tool named like a core tool fails `build()`.
- An engine rule registered through the builder appears on the Engine page and records in
  shadow until `delivery.engine_rules` sets `engine`.

**Tests.** `tests/embed_mcp.rs` (list, call, conflict, framing, activity recorded);
`tests/engine_extend.rs` extended to register through the builder.

## PR 4: Engine capabilities and `/v1/engine/*`

**Scope.** `service::engine_api` used by `src/ui/engine.rs` and by new routes:
`GET /v1/engine/{health,activity,shadow,rules}`, `PUT /v1/engine/rules/{rule}`,
`POST /v1/engine/actions` (`Idempotency-Key`, `engine_sends` key `manual:<key>`, 409 on a
different body, audited in `engine_actions` with the caller's subject). Keyset cursor
`(at, id)` on `EngineActionFilter` and `ShadowDiffFilter`. Routes use
`RouteAuth::Principal`. `ScopeContext::engine()` exposes the service. CLI: `axl engine
activity|shadow|rules|set-rule` over the new routes.

**Files.** `src/service/engine_api.rs` (new); `src/http/engine.rs` (new) and
`src/http/mod.rs`; `src/ui/engine.rs`; `src/store/engine.rs`, `src/store/mod.rs`,
`src/store/{sqlite,postgres}/engine.rs`, `src/store/metered.rs`,
`tests/common/pausing_store.rs`; `src/cli/` (engine subcommand); `docs/engine.md`,
`docs/cli.md`, `docs/embedding.md`.

**Acceptance.**
- The Engine page renders from `engine_api` with no visible change.
- Activity and shadow page with `next_cursor` and the repo/PR/rule/outcome filters.
- `PUT` writes `delivery.engine_rules` for defaults or a project and records setting
  history; a built-in rule is 409 `builtin_rule`.
- Two `POST /actions` with one key act once; the second returns the first result.

**Tests.** `tests/engine_api.rs` (every route, roles, idempotency, 409s);
`store_matrix!` cursor tests in the engine store tests; `tests/ui/engine.rs` unchanged and
passing.

## PR 5: Once-per-cluster jobs on `LeaderLease`

**Depends on #273.** Do not start before #273's contract is final.

**Scope.**
- `Placement::OncePerCluster` allowed. The `Server` owns one `LeaderLease` per process; its
  single `run` closure starts every cluster job instance (`Per::Server` once, `Per::Scope`
  per active scope) and follows `ScopeDirectory` changes inside the term.
- `JobContext.cancel` = server shutdown or term loss; `LeaderTerm` (process-local counter,
  not a fencing token).
- Make `LeaderLease::current()` reachable from `embed` (stays crate-private; the context
  wraps it).
- `EventBus` relay start moves from `EventBus::new` (`events.rs:306` (#273)) into
  `Server::start`, so `build()` stays side-effect-free. `AppState::new` keeps starting it
  (adapter).
- The built-in leader group (`spawn_leader_tasks`, `http/mod.rs:418-468` (#273)) becomes
  registered jobs: `wake.ticker`, `wake.pruner`, `handoff.ticker`, `autonomy.ticker`,
  `engine.run`, `engine.prune` (the engine's detached prune task becomes a job).
  `spawn_leader_tasks` stays as an adapter over the same registry.
- **Stall policy job** (D5): a `Per::Scope` cluster job `lifecycle.stalls` reads stalls
  (`service/stalls.rs`) and applies `LifecyclePolicy::stall` (block, release, escalate)
  through guarded transitions. `BuiltinPolicy::stall` returns "do nothing", so behaviour is
  unchanged until axl-b163b6d0 sets its rule.

**Files.** `src/embed/{supervisor,job}.rs`; `src/service/leader.rs`; `src/http/mod.rs`;
`src/events.rs`; `src/main.rs`; `src/delivery/engine/runner.rs`; `src/service/stalls.rs`;
`src/embed/policy.rs`; `docs/embedding.md`, `docs/configuration.md` (roles and cluster
jobs).

**Acceptance.**
- With two Postgres servers on one schema a cluster job runs on one only; on leader loss it
  moves within the #273 grace window.
- With several scope states in one process, every scope's cluster jobs run (fixes the
  per-`AppState` lease contention).
- `AXL_ROLE=api` runs no cluster job; SQLite runs them locally.
- `tests/leader_lease.rs` passes unchanged.

**Tests.** `tests/leader_lease.rs` extended (pg-tests): cluster job once, failover,
per-scope instances, api role; `tests/embed_jobs.rs`: cancel on term loss;
`tests/embed_policy.rs`: a test stall policy releases a stale holder, and a guarded
transition refuses it when the owner renewed first.

## PR 6: Migrate the remaining built-ins

**Scope.** The rest of the "Background work" table onto the registry: handoff subscriber
(`Source::Local`), settings cache subscriber (`Source::All`, `resync` clears the cache),
credential refresh and forge webhook prune (cluster jobs; today they run on every replica),
the MCP cancel watcher and metrics listener as server-owned tasks. `src/main.rs` `serve`
has no `tokio::spawn` left. `spawn_ticker`, `spawn_subscriber`, `spawn_cache_subscriber`,
`spawn_leader_tasks` become `#[deprecated]` wrappers. Docs: `docs/embedding.md` complete;
`docs/architecture.md` "Extension points" rewritten around the builder.

**Files.** `src/main.rs`; `src/service/{handoff/mod,settings,forge_credentials,forge_webhooks,wake/mod,autonomy/mod}.rs`;
`src/mcp/mod.rs`; `src/http/mod.rs`; `src/embed/`; docs.

**Acceptance.**
- Spec success criteria 1, 2 and 5 hold.
- Credential refresh and forge prune run once per cluster (documented in
  `docs/configuration.md` as a change for multi-replica deployments only).

**Tests.** Parity test lists every job and subscriber name; existing handoff, settings and
forge tests pass; `tests/embed_events.rs` covers the two migrated subscribers' lag paths.

## PR 7 (unscheduled): later seams

Wake channels (`with_wake_channel`, after D3: tolerant `ext:` read one release first),
`with_ui_pages`, `with_forge` and `with_reviewer` (replace the hard-coded GitHub forge and
`Codex` in `Engine::from_state`). Each gets its own plan when it is scheduled.
