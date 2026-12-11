# Embedding API: `ServerBuilder` seams

Status: for the owner's approval · Task: axl-5cf4f0e1 · 2026-12-10

Plan: `docs/superpowers/plans/2026-12-11-server-builder.md`.

## Why

A private SaaS crate will embed `axle-mcp` as a library. It must add background jobs, event
reactions, HTTP routes, a user sign-in, MCP tools, wake channels and lifecycle logic without
forking Axle. Its front end is a standalone React app; it does not use Axle's server-rendered
UI.

Axle already has some embedding seams, but each is a one-off `AppState::with_*` setter, and
the composition itself (which loops run, which routes mount, in what order things start and
stop) lives in the binary's `serve` function. An embedder has to copy that function and keep
it in sync. This spec replaces the copy with one typed builder that the binary and the SaaS
both use.

## Baseline

This design assumes **PR #271** (DE 8/8, `feat/axl-45b73dee-remove-poller`: the delivery
engine is the only driver, the old poller is gone) has merged. Once-per-cluster jobs also
assume **PR #273** (HS 2/9, `feat/axl-32ea9577-leader-lease`: `LeaderLease`, `AXL_ROLE`, the
cross-replica event relay). Citations marked **(#271)** are to the #271 branch and
**(#273)** to the #273 branch. Unmarked citations are the same on both.

## Current state

### Composition

- **`axl serve`** (`src/main.rs:879-993` (#271)) reads `ServerConfig`, opens storage,
  builds one `AppState` (`main.rs:936`), then starts each piece by hand: credential sync
  and hourly refresh (`main.rs:945`, `:1077`), the wake ticker (`:946`), the handoff ticker
  (`:947`), the handoff bus subscriber (`:948-951`), the settings cache subscriber
  (`:952-956`), the autonomy ticker (`:957`), the delivery engine (`:958`, `:1119-1140`) and
  the forge webhook log prune (`:959`, `:1108`). Then it binds the metrics and main
  listeners and calls `http::serve` (`:982`).
- **(#273)** moves the wake ticker, wake pruner, handoff ticker, autonomy ticker and engine
  into `AppState::spawn_leader_tasks` (`src/http/mod.rs:418-468` (#273)), which runs them
  as one `tokio::join!` group inside `LeaderLease::run`. The subscribers, credential refresh
  and forge prune still start in `main.rs` on every replica (`main.rs:945-955`, `:1080`,
  `:1111` (#273)).
- **`AppState`** (`src/http/mod.rs:48-128` (#271)) is one struct with 35 public fields:
  services, rate limiters, engine registries, credentials, UI sessions, metrics.
  `AppState::new` (`:225-331`) wires every service. On (#273) it also builds `EventBus::new`
  (`http/mod.rs:240` (#273)), which **spawns the outbox relay task in its constructor**
  (`src/events.rs:300-326` (#273)).
- **`http::router`** (`src/http/mod.rs:510-541` (#271)) is fixed: probes, `/install.sh`,
  `/hooks/delivery/{hook_id}`, `/v1` (behind `require_token`), enroll, forge and admin
  routes, `/ui`, `/mcp`; then version headers, request timing and compression. On (#273),
  `AXL_ROLE=worker` serves the probes only (`http/mod.rs:572-578` (#273)).
- **`http::serve`** (`src/http/mod.rs:159-186`) runs axum with graceful shutdown and gives
  in-flight requests `SHUTDOWN_DRAIN` (5 s) before it returns anyway.

### Background work

Every long-lived task in the server, as of (#273):

| Loop | Started at | Runs on | Cancellation |
|---|---|---|---|
| Wake ticker, wake pruner | `service/wake/mod.rs:2153`, `:2178` (#273) | leader | term `Shutdown` |
| Handoff ticker | `service/handoff/mod.rs:807` (#273) | leader | term |
| Autonomy ticker | `service/autonomy/mod.rs:235` (#273) | leader | term |
| Delivery engine, plus its own detached prune task | `delivery/engine/runner.rs:298-346` | leader | term (the prune task is a detached `tokio::spawn` that watches the same signal) |
| Handoff subscriber (`subscribe_local`) | `service/handoff/mod.rs:634-660` | every replica | server `Shutdown` |
| Settings cache subscriber (`subscribe`) | `service/settings.rs:65-87` | every replica | server `Shutdown` |
| GitHub credential refresh | `service/forge_credentials.rs:462`, spawned `main.rs:1080` (#273) | every replica | server `Shutdown` |
| Forge webhook log prune | `service/forge_webhooks.rs:136`, spawned `main.rs:1111` (#273) | every replica | server `Shutdown` |
| Outbox relay | `events.rs:306` (#273), from `EventBus::new` | every replica, every `AppState` | the bus is dropped |
| MCP cancel watcher | `mcp/mod.rs:189` | every replica | server `Shutdown` |
| Metrics listener | `main.rs:972` | every replica | server `Shutdown` |

Panics are handled one loop at a time: the engine runs each tick in its own task
(`runner.rs:287-293`); the others do not. Errors go to `eprintln!`.

### Seams that exist today

- **Engine rules and actions.** `Rule` and `RuleRegistry` (`delivery/engine/registry.rs:22`,
  `:48`), `ActionHandler` and `ActionHandlers` (`:149`, `:157`), attached with
  `AppState::with_engine_rules` and `with_action_handlers` (`http/mod.rs:456-471` (#271)).
  A duplicate rule id or a built-in action kind is refused (`registry.rs:79`, `:167`).
  An embedder's rule records only (`shadow`) until `delivery.engine_rules` sets it to
  `engine` (`delivery/engine/owners.rs:1-7`, setting key at `settings.rs:343`).
- **Snapshot extensions.** `ObserverExtension` (`delivery/engine/extend.rs:45`), attached
  with `with_observer_extensions` (`http/mod.rs:475`).
- **Forge routing.** `ForgeScopes` (`http/forge.rs:47`), attached with
  `with_forge_scopes` (`http/mod.rs:449`).
- **Credentials and scope.** `with_github`, `with_scope_id`, `adopt_stored_credentials`.
- **Hand-driven loops.** `AppState::tick_once` and `Engine::tick_once`
  (`docs/architecture.md`, "Extension points").
- **Not seams.** The forge (`Forge`, `delivery/engine/forge.rs:164`) and the reviewer
  (`ReviewService`, `delivery/engine/review.rs:25`) are traits, but `Engine::from_state`
  hard-codes GitHub and `Arc::new(Codex)` (`runner.rs:66-130`, `:104`, `:110`).

### Identity and auth today

- **Agents:** `require_token` (`http/mod.rs:603-630` (#271)) verifies the bearer token,
  applies the per-token rate limit and admits the request's scope with
  `scope::admit_granted` (`http/scope.rs:134`), which sets `RequestScope` from the token's
  grants and `X-Axl-Scope` (`check_scope`, `scope.rs:100`). `/mcp` then resolves project,
  agent and session from the `X-Axl-*` headers (`AxleMcp::identify`, `mcp/mod.rs:225-239`).
- **The human:** `ui::routes` (`src/ui/mod.rs:190-322`) uses an in-memory cookie session
  (`require_session`, `:422`) with a per-session CSRF token checked on every non-GET
  (`csrf_ok`, `:549`), a `Host` allowlist when there is no sign-in (`allowed_host`, `:324`)
  and security headers. Sign-in is `AXL_UI_AUTH`: none, admin secret or trusted header.
- **The owner:** the admin routes accept a UI-approved grant or the admin secret
  (`owner_gate`, `http/admin.rs:420`). The `Actor` type knows only `Agent` and `Human`
  (`domain.rs:591`).

### MCP catalog

`AxleMcp` serves 22 tools from one `#[tool_router]` (`src/mcp/tools.rs:513`). The bridge
answers `tools/list` from the compiled catalog when the server is unreachable
(`AxleMcp::tool_definitions`, `mcp/mod.rs:216`).

### Wake channels

`WakeChannel` (`src/domain.rs:283-315`) is a closed enum persisted as text on the session
row. Its `text_enum!` parse fails on an unknown word (`domain.rs:183`). The bridge reports
the channel and does the delivery on the agent's machine (`bridge/wake.rs:173`,
`WakeAdapter`); the server only routes. There is no server-side delivery path.

## Goals

1. One composition path. `axl serve` and the SaaS build the server the same way, and every
   built-in loop, subscriber, route and tool goes through the same registration an
   extension uses.
2. Generic seams first: jobs, event subscribers, HTTP routes, authentication, MCP tools,
   engine rules/actions/extensions, lifecycle policy.
3. Shared engine capabilities under `/v1/engine/*` that the CLI, the UI, MCP and the SaaS
   all call.
4. The core keeps its rules: identity resolution, scope admission, CSRF, rate limits,
   guarded SQL and append-only history apply to extension traffic as they do to built-in
   traffic.
5. Lifecycle is explicit: `build()` has no side effects, `start()` starts everything,
   shutdown is bounded.

## Non-goals

- SaaS features. Domain-specific seams are designed only after the owner names the first
  2-3 SaaS features. This spec invents none.
- Runtime plugins (dynamic libraries, WASM). Extensions are Rust crates linked at build
  time.
- A stable `AppState`, `Store` trait or `Event` enum. They stay internal (see
  "Compatibility promise").
- Replacing the server-rendered UI. `with_ui_pages` is last and optional.
- A second leader-election protocol. Once-per-cluster work uses #273's `LeaderLease`.
- Extensible task states or transitions (see "Task lifecycle policy", layer 1).

## Approaches considered

| Approach | For | Against |
|---|---|---|
| **A. More `AppState::with_*` setters plus hook functions** | Smallest diff. | Composition stays in `main.rs`; every embedder copies `serve`. Each seam invents its own validation and lifecycle. `AppState` becomes the public API, so every internal field change breaks embedders. |
| **B. A typed `ServerBuilder` with a contribution registry** (recommended) | One path for built-ins and extensions. Validation happens once, before anything starts. Contexts are narrow, so `AppState` can stay internal. The lease, roles and shutdown are handled once. | A larger first PR; the built-ins have to move onto it. |
| **C. Runtime plugins (dylib/WASM, loaded by name)** | Separate deployment of extensions. | No stable Rust ABI; async traits across a dylib boundary are fragile; WASM cannot reach the store or the bus without a host API as large as B. One SaaS crate does not need it. |

**Recommendation: B.** A is what we have, and it is why `serve` cannot be reused. C solves a
distribution problem we do not have.

## Design

### Public surface

Everything an extension uses lives in one module, `axle::embed`, re-exporting the few
existing types it needs (`ScopeId`, `ProjectId`, `TaskId`, `Event` read-only, `Rule`,
`ActionHandler`, `ObserverExtension`, `ForgeScopes`). Anything not reachable from
`axle::embed` is outside the compatibility promise.

```rust
pub struct ServerBuilder { /* config, storage, clock, contributions */ }

impl ServerBuilder {
    /// The storage is opened (and migrated) by the caller: `build` does no I/O.
    pub fn new(config: ServerConfig, storage: Arc<dyn Storage>) -> Self;
    pub fn with_clock(self, clock: Arc<dyn Clock>) -> Self;
    /// Which scopes this process serves. Default: the storage's only scope.
    pub fn with_scopes(self, scopes: Arc<dyn ScopeDirectory>) -> Self;

    // Generic seams (first priority)
    pub fn with_job(self, job: JobSpec) -> Self;
    pub fn with_event_subscriber(self, sub: SubscriberSpec) -> Self;
    pub fn with_routes(self, routes: RouteSpec) -> Self;
    pub fn with_auth(self, auth: Arc<dyn Authenticator>) -> Self;
    pub fn with_mcp_tools(self, tools: ToolSet) -> Self;
    pub fn with_lifecycle_policy(self, policy: Arc<dyn LifecyclePolicy>) -> Self;

    // Delivery engine seams (wrap today's setters)
    pub fn with_engine_rule(self, rule: Arc<dyn Rule>) -> Self;
    pub fn with_action_handler(self, handler: Arc<dyn ActionHandler>) -> Self;
    pub fn with_observer_extension(self, ext: Arc<dyn ObserverExtension>) -> Self;
    pub fn with_forge_scopes(self, scopes: Arc<dyn ForgeScopes>) -> Self;
    pub fn with_github(self, read: Arc<dyn GithubCredentials>,
                       merge: Option<Arc<dyn GithubCredentials>>) -> Self;
    // Later: with_forge, with_reviewer, with_wake_channel, with_ui_pages

    /// Validates every registration and wires the states. Spawns nothing, binds nothing,
    /// opens no connection.
    pub fn build(self) -> Result<Server, BuildError>;
}

pub struct Server { /* per-scope states, contributions, supervisor plan */ }

impl Server {
    /// The full router, for an embedder that owns its listener. Serves requests only;
    /// background work needs `start`.
    pub fn router(&self) -> axum::Router;
    /// Starts the relay, every-replica jobs, subscribers and the leader campaign.
    pub async fn start(&self) -> Result<Running, StartError>;
    /// `start`, then serve `listener` until `signal`, then bounded shutdown.
    pub async fn serve(self, listener: TcpListener,
                       signal: impl Future<Output = ()> + Send + 'static) -> io::Result<()>;
}

pub struct Running { /* supervisor handle */ }
impl Running {
    /// Cancels everything, waits at most `JOB_DRAIN`, then aborts what is left.
    pub async fn shutdown(self) -> ShutdownReport;
}

#[non_exhaustive]
pub enum BuildError {
    DuplicateName { kind: &'static str, name: String },
    RouteConflict { method: String, path: String, with: String },
    ReservedPath { path: String },
    ToolConflict { name: String },
    PlacementNotAllowed { job: String, role: ServerRole },
    Registry(RegistryError),
    MissingAuth { route: String },
}
```

`ScopeDirectory` answers which scopes this process serves (`active() -> Vec<ScopeId>`) and
is told of changes (`changed()` notify). The default is a fixed one-scope directory, which
is what `axl serve` uses today (`main.rs:933-940`). The `Server` builds one internal state
per active scope over `Storage::scope`, as `docs/architecture.md` "Extension points"
already tells embedders to.

### Contexts

Extensions never get `AppState`. They get one of two narrow handles:

- **`ServerContext`**: read-only `ServerConfig`, the clock, the metrics registry (to add
  their own series), the `ScopeDirectory`, a `scope(id) -> Option<ScopeContext>` lookup.
- **`ScopeContext`**: the scope id; the task, message, delivery and wake services; settings
  reads (`Effective`); `publish(Event)` for the events the core already defines;
  the engine capabilities (below). `store()` is available but marked unstable: the `Store`
  trait changes often and is outside the promise.

Request-scoped handlers also get a `Caller` (the verified principal or agent, its scope and
role).

### Seam 1: jobs (`with_job`)

```rust
pub struct JobSpec {
    pub name: &'static str,          // unique; used in logs and metrics
    pub placement: Placement,
    pub per: Per,
    pub schedule: Schedule,
    pub job: Arc<dyn Job>,
}
pub enum Placement { EveryReplica, OncePerCluster }
pub enum Per { Server, Scope }       // Scope: one instance per active scope
pub enum Schedule { Every(Duration), Loop }  // Loop: the job owns its timing

#[async_trait]
pub trait Job: Send + Sync {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError>;
}
pub struct JobContext {
    pub server: ServerContext,
    pub scope: Option<ScopeContext>,
    pub cancel: Shutdown,            // fires on shutdown and, for cluster jobs, on term loss
    pub term: Option<LeaderTerm>,    // cluster jobs only
}
```

- `Every(d)` calls `run` once per period (`MissedTickBehavior::Delay`, as the built-in
  tickers do). `Loop` calls `run` once and expects it to return on `cancel`.
- **Roles.** `EveryReplica` runs in every role. `OncePerCluster` runs only in `all` and
  `worker` (#273's `ServerRole`); in `api` it is never started. A job that needs a role is
  checked in `build()` (`PlacementNotAllowed`) only when the config makes it impossible
  everywhere (for example a cluster job with `ServerRole::Api` and SQLite, where no other
  replica can exist).
- **Supervision.** Each job instance is one task in the supervisor's `JoinSet`. A panic or
  an `Err` is logged with the job name, counted in `axl_job_restarts_total{job}`, and the job
  is restarted after a backoff (1 s doubling to 60 s, reset after 10 min healthy). A `Loop`
  job that returns `Ok` before cancellation is restarted the same way. Jobs must not
  `tokio::spawn` detached work; `JobContext` gives them `spawn_child` on the same `JoinSet`.
  The engine's detached prune task (`runner.rs:301`) becomes its own job.
- **Once-per-cluster** jobs run inside #273's `LeaderLease`. See "Leader lease contract".

### Seam 2: event subscribers (`with_event_subscriber`)

```rust
pub struct SubscriberSpec {
    pub name: &'static str,
    pub source: Source,
    pub per: Per,
    pub subscriber: Arc<dyn EventSubscriber>,
}
pub enum Source {
    /// Every event, including those relayed from other replicas (`EventBus::subscribe`).
    All,
    /// Events this replica published (`EventBus::subscribe_local`). Use for side effects,
    /// so a relayed event does not repeat the action on every replica.
    Local,
}

#[async_trait]
pub trait EventSubscriber: Send + Sync {
    fn wants(&self, event: &Event) -> bool { true }
    async fn on_event(&self, ctx: &ScopeContext, event: &Event) -> Result<(), SubscriberError>;
    /// Called after `RecvError::Lagged` or a relayed `Event::Lagged`: events were missed.
    /// Re-read durable state here. Default: nothing.
    async fn resync(&self, ctx: &ScopeContext) -> Result<(), SubscriberError> { Ok(()) }
}
```

- Subscribers run on every replica (`Source` chooses which events). Events are hints;
  durable state is re-read from the store, as today.
- One task per subscriber per scope, so a slow subscriber lags alone. Lag calls `resync`.
  Today each subscriber handles lag by hand: the settings cache clears itself
  (`settings.rs:78`), the handoff subscriber skips what it missed (`handoff/mod.rs:652`).
- An extension cannot define new `Event` variants in this spec. `Event` gets
  `#[non_exhaustive]` so the core can add variants without breaking a `match`.

### Seam 3: HTTP routes (`with_routes`)

```rust
pub struct RouteSpec {
    pub name: &'static str,
    pub prefix: &'static str,            // e.g. "/api"; must not overlap a reserved prefix
    pub auth: RouteAuth,
    pub routes: ExtRoutes,               // our wrapper over axum::Router<RouteState>
}
pub enum RouteAuth {
    /// Agent bearer token: `require_token`, `RequestScope`, per-token rate limit.
    Bearer,
    /// A principal from `with_auth` (or the default UI session): scope admission,
    /// role check, CSRF for ambient credentials.
    Principal { min_role: Role },
    /// No credential. The handler verifies its own signature (a webhook). Per-IP rate limit.
    Public,
}
```

- `ExtRoutes` records each `(method, path)` it is given, so `build()` can reject a
  duplicate and any path under a reserved prefix (`/v1`, `/mcp`, `/ui`, `/hooks`,
  `/healthz`, `/readyz`, `/install.sh`, `/metrics`) before axum would panic on overlap.
- **Server-owned middleware**, outermost first: version headers, request timing,
  compression (as `http/mod.rs:534-539` (#271)); then the `RouteAuth` layer; then
  whatever layers the extension adds to its own routes. An extension cannot remove or
  reorder the server's layers.
- Handlers get `RouteState` (a `ServerContext`) and a `Caller` extension. They never see
  the raw token.
- Roles: extension routes are not mounted in `AXL_ROLE=worker`, as the built-in API is not.

### Seam 4: authentication (`with_auth`)

The host (the SaaS) authenticates its users. Axle admits them.

```rust
#[async_trait]
pub trait Authenticator: Send + Sync {
    /// `Ok(None)`: no credential of this authenticator on the request (next one, then 401).
    async fn authenticate(&self, parts: &Parts) -> Result<Option<Principal>, AuthError>;
}

pub struct Principal {
    pub subject: String,                 // the host's stable user id; logged and audited
    pub credential: Credential,
    pub grants: Vec<Grant>,              // the scopes this user may act in, with a role
}
pub enum Credential {
    /// Sent explicitly by the client (Authorization header). No CSRF check.
    Bearer,
    /// Sent by the browser on its own (a cookie). CSRF applies to every non-GET.
    Ambient { csrf: String },            // the token the host issued for this session
}
pub struct Grant { pub scope: ScopeId, pub role: Role }
#[non_exhaustive]
pub enum Role { Viewer, Human, Owner }
```

**Contract.** The host verifies the credential and maps the user to grants. The core then
always does, in this order, and the host cannot skip any of it:

1. **Scope admission.** `check_scope` (`scope.rs:100`) over the principal's grants and
   `X-Axl-Scope`, as for tokens. A grant naming an unknown or disabled scope is dropped
   (the same check `check_token` makes for tokens).
2. **Rate limit** per `(subject, scope)`.
3. **CSRF** for `Credential::Ambient` on every non-GET/HEAD: the `X-CSRF-Token` header must
   equal `csrf` (constant-time, as `ui::constant_time_eq`), and `Origin` (or
   `Sec-Fetch-Site: same-origin`) must match `AXL_PUBLIC_URL` or an allowed origin.
   See decision D1.
4. **Role** against the route's `min_role` or the capability's.
5. **Actor.** A principal acts as `Actor::Human` in its scope; history records `subject` in
   the event's note field (no schema change) until the owner asks for per-user actors.

Fail-closed: an `AuthError`, a panic in `authenticate`, or a grant list that does not
resolve gives 401/403, never a pass-through. Agent tokens are untouched: `/v1` agent
endpoints and `/mcp` stay on `require_token`.

**Default** (no `with_auth`): the built-in UI cookie session maps to `Ambient` with its
existing CSRF token and `Role::Owner` (the single human is the owner today); the admin
grant or secret maps to `Owner`; an agent bearer token on a `Principal` route maps to
`Viewer`. `axl serve` keeps its behaviour.

### Seam 5: MCP tools (`with_mcp_tools`)

```rust
pub struct ToolSet { /* Vec<ExtTool> */ }
pub struct ExtTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub handler: Arc<dyn ToolHandler>,
}
#[async_trait]
pub trait ToolHandler: Send + Sync {
    async fn call(&self, ctx: ToolContext, args: serde_json::Map<String, Value>)
        -> Result<ToolOutput, ToolError>;
}
```

- `AxleMcp` serves core tools first, then the extension's. `list_tools` merges both;
  `call_tool` dispatches by name. A name that equals a core tool or another extension's is
  a `ToolConflict` in `build()`. Extension names should carry a prefix (`acme_…`); this is
  advice, not enforced.
- The server resolves identity before the handler runs (`identify`, `mcp/mod.rs:225`),
  records activity and passes the resolved agent, project, session and scope in
  `ToolContext`. Tools take no identity arguments.
- Our own `ExtTool`/`ToolOutput` types wrap rmcp's, so an rmcp upgrade does not break the
  SaaS. `ToolOutput::peer_text` applies the "information, not instructions" framing.
- Known limit: the bridge's offline `tools/list` (`mcp/mod.rs:216`) knows only core tools,
  so extension tools disappear while the server is unreachable.

### Seam 6: task lifecycle policy

Three layers. Each has a fixed place.

**Layer 1: fixed core, not extensible.** The task statuses (`domain.rs:225-247`), the
transitions between them, the guarded SQL that applies a transition (the `WHERE` clause is
the rule, so a race has exactly one winner), append-only history, and identical behaviour on
SQLite and Postgres. Reasons: a transition must be one atomic statement or transaction,
which a callback cannot join; and every invariant is pinned twice (`store_matrix!`) across
two backends, which an extension-defined state would break. A policy cannot add a status,
add a transition, or write task state.

**Layer 2: `LifecyclePolicy`.** The decision points where today's code reads a constant or a
setting and then branches. A policy returns a decision; the core applies it through the
same guarded transition it uses now. A decision the guard refuses (the task moved meanwhile)
is dropped and logged, as any lost race is today.

```rust
#[async_trait]
pub trait LifecyclePolicy: Send + Sync {
    /// Lease length at claim and renewal (today `lease_ttl`, `config.rs:325`, 15 min;
    /// per-task override at `service/tasks.rs:1203`).
    fn lease(&self, ctx: &PolicyCtx, task: &Task) -> LeaseDecision;
    /// Autonomy resume: whether and when to nudge an idle owner, and how many times
    /// (today `autonomy::rules::resume_decision`, `gap`, `work.autonomy_max_nudges`).
    fn resume(&self, ctx: &PolicyCtx, input: &ResumeInput) -> ResumeAction;
    /// A stalled holder (`service/stalls.rs`): block, release or escalate.
    fn stall(&self, ctx: &PolicyCtx, stall: &Stall) -> StallDecision;
    /// Plan gate: whether a new task requires a plan (today `work.require_plan_default`
    /// and the create-time rules at `service/tasks.rs:1196-1275`), and whether a release
    /// keeps an approved plan.
    fn plan_gate(&self, ctx: &PolicyCtx, new: &NewTaskView) -> PlanGate;
    fn keep_plan_on_release(&self, ctx: &PolicyCtx, task: &Task) -> bool;
    /// Extra conditions before the engine's auto-complete may complete a task
    /// (`delivery/engine/decide/auto_complete.rs`). Can only narrow, never widen.
    fn may_auto_complete(&self, ctx: &PolicyCtx, task: &Task, pr: &PrView) -> bool;
    /// Who may release or force-release (today: owner for `release`,
    /// `service/tasks.rs:2034`; human for `force_release`, `:3282`).
    fn may_release(&self, ctx: &PolicyCtx, task: &Task, by: &ActorView) -> bool;
    /// Handoff: when to ask a session to save context and how to continue
    /// (today `service/handoff/rules.rs`).
    fn handoff(&self, ctx: &PolicyCtx, input: &HandoffInput) -> HandoffAction;
}
```

- `PolicyCtx` carries the scope, the project and the effective settings. Policies are
  scope-aware, so they can differ per workspace or plan tier; the builder takes one policy
  and the policy branches on `ctx`.
- Methods are synchronous and pure over their inputs, like `resume_decision`. A policy that
  needs data asks for it through a precomputed field on the input, added to the core when a
  real policy needs it.
- **`BuiltinPolicy`** reproduces today's behaviour exactly. Each method is a move of the
  existing code, not a rewrite. The parity tests run every current lifecycle test against
  `BuiltinPolicy` through the trait.
- **Settings stay the place for plain values.** `work.autonomy_max_nudges` stays a setting;
  `BuiltinPolicy` reads it. A policy is for logic a value cannot express (for example
  "release instead of block on a free-tier scope").
- The plan's earlier `AutonomyPolicy` and `HandoffDriver` traits do not exist in the code
  yet. They are folded in here as `resume` and `handoff`; there are no separate traits.
- Guard rails the core keeps regardless of the policy: a lease is between 1 min and 24 h;
  `may_auto_complete` is an AND with the built-in criteria; `may_release` cannot grant a
  release to an agent that is not the owner (the guarded `owner_transition` still checks
  ownership); force-release stays human-only.
- **First user: stall handling.** Stalls are computed on read today and only shown in
  Needs you (`stalls.rs:1-12`). The stall decision (block, release or escalate a stale
  holder; task axl-b163b6d0) is the first behaviour that goes through the policy, as a
  once-per-cluster per-scope job that applies `stall()` with guarded transitions.

**Layer 3: engine rules (reactions).** Reactions to forge state are delivery engine rules
registered with `with_engine_rule` and performed by `with_action_handler`, for example
"release a `review` task whose PR is broken and whose owner is quiet". They run under the
existing `shadow`/`engine` modes (`delivery.engine_rules`, `owners.rs`) and the
`engine_sends` ledger, so a decision acts at most once. They act through the delivery
service, never by writing tasks directly.

### Seam 7 (later): wake channels and UI pages

- **`with_wake_channel`**: a server-side delivery path for channels that do not live on
  the agent's machine (Slack, push, hosted runners), beside the bridge-side adapters
  (claude-socket, herdr, Codex/Copilot RPC). Blocked on decision D3: `WakeChannel` is a
  closed enum persisted on sessions, and an old binary fails to parse a new word.
- **`with_ui_pages`**: server-rendered pages under `/ui/x/{name}`, inside `require_session`.
  Last, optional; the SaaS front end does not need it.

### Delivery engine seams

They keep their types and move from `AppState` setters to the builder:
`with_engine_rule`, `with_action_handler`, `with_observer_extension`, `with_forge_scopes`,
`with_github`. `build()` runs the existing registry checks (`RegistryError`). Two follow
later, once a second forge or reviewer exists: `with_forge(Arc<dyn Forge>)` and
`with_reviewer(Arc<dyn ReviewService>)`, replacing the hard-coded GitHub forge and
`Arc::new(Codex)` in `Engine::from_state`. The engine itself becomes a built-in
once-per-cluster, per-scope job.

### Engine capabilities and `/v1/engine/*`

One service, `service::engine_api`, backs the UI's engine pages (`src/ui/engine.rs`), new
`/v1/engine/*` routes, the CLI and, if wanted later, MCP tools. SaaS routes call the same
service through `ScopeContext::engine()`.

| Route | Role | Backed by |
|---|---|---|
| `GET /v1/engine/health?window=` | Viewer | `service::engine_health::health` |
| `GET /v1/engine/activity?repo=&pr=&rule=&outcome=&task=&cursor=&limit=` | Viewer | `Store::list_engine_actions`; `EngineActionFilter` (`store/engine.rs:370`) gains a keyset cursor `(at, id)` |
| `GET /v1/engine/shadow?rule=&repo=&cursor=&limit=` | Viewer | `list_shadow_diffs`, `shadow_diff_counts` |
| `GET /v1/engine/rules?project=` | Viewer | the registry plus the effective owner per rule (`owners.rs`) |
| `PUT /v1/engine/rules/{rule}` `{owner, project?}` | Owner | writes `delivery.engine_rules` (defaults or the project's), recorded in setting history; a built-in rule is refused (409 `builtin_rule`) |
| `POST /v1/engine/actions` `{kind, repo, pr, head_sha, params}` + `Idempotency-Key` | Human | claims `engine_sends` (`Store::claim_engine_send`) with key `manual:<key>`; a repeat with the same key and body returns the first result; a different body is 409; the action is recorded in `engine_actions` with the caller's subject |

- These routes use `RouteAuth::Principal`, so with no `with_auth` the default mapping
  applies: an agent token can read, the owner can write.
- Responses are JSON with stable field names; the activity and shadow lists return
  `next_cursor`.
- The cursor is a store change in both backends with a `store_matrix!` test.

### Leader lease contract (from #273) and how cluster jobs use it

What #273's `LeaderLease` (`src/service/leader.rs` (#273)) and `LeaderConnection`
(`src/store/postgres/leader.rs` (#273)) actually do:

- **Election.** `Api` role: disabled, never leads. SQLite: `Local`, leads from construction
  (`leader.rs:33-46`). Postgres: a dedicated `PgConnection` (not pooled) takes
  `pg_try_advisory_lock(0x4158_4c4c_0000_0000 + schema OID)`, so there is **one leader per
  Postgres schema**, not per scope (`postgres/leader.rs:13`, `:26-40`).
- **Acquire.** Poll every 2 s. After acquiring, wait `TAKEOVER_GRACE` (5 s) while pinging
  the session, then mark leading (`leader.rs:99-121`).
- **Loss.** A ping that misses its deadline (`IO_TIMEOUT` 2 s, checked after the response
  too, `postgres/leader.rs:49-61`) ends the session. `run_session`'s `select!` **drops the
  work future** and `HeldTerm::drop` triggers the term `Shutdown` (`leader.rs:111-152`).
- **Fencing.** Time-based only: the 5 s grace gives the old leader its full heartbeat
  window to notice and stop. There is no fencing token, no term number, and no store write
  checks the lease.
- **One group.** `run` takes one closure. A second concurrent `run` on the same lease
  returns at once (`running.try_lock()`, `leader.rs:64`).
- **Visibility.** `current()` (the term `Shutdown`) is `pub(crate)`; `is_leader()` is public.

How the builder uses it, without a second lock protocol:

- The `Server` owns **one** `LeaderLease` per process (per schema), not one per scope
  state. Its single `run` closure starts every once-per-cluster job instance: for each
  built-in and extension job, `Per::Server` once, `Per::Scope` once per active scope.
  Scope changes from the `ScopeDirectory` start and stop per-scope instances inside the
  term.
- `JobContext.cancel` fires on server shutdown or term loss, whichever is first. On SQLite,
  where the term never ends, it is the server shutdown.
- `LeaderTerm` exposes a process-local term counter for logs and metrics. It is not a
  fencing token. Cluster jobs must make their writes safe to repeat: guarded SQL, the
  `engine_sends` ledger, or idempotency keys. That is already true of every built-in loop.
- On term loss the supervisor follows #273: the futures are dropped. Jobs must be
  cancel-safe at every await.

## Lifecycle

1. **Build** (`ServerBuilder::build`, sync): validate names, routes, tools, placements,
   registries and auth requirements; build per-scope states with the bus relay deferred;
   compose the router. No task, no listener, no connection. A `BuildError` leaves nothing
   running.
2. **Start** (`Server::start`, async, once; a second call is an error): start each scope's
   bus relay and wait for `wait_relay_ready`; run the startup steps the binary does today
   (adopt stored credentials, credential sync with its 15 s cap); start every-replica jobs
   and subscribers; start the leader campaign if the role allows.
3. **Serve** (`Server::serve`): start, bind is the caller's, serve axum until the signal.
4. **Shutdown**: trigger `Shutdown`; HTTP drains up to `SHUTDOWN_DRAIN` (5 s, as now);
   jobs and subscribers get `JOB_DRAIN` (5 s) to return; then the supervisor aborts the
   rest and returns a `ShutdownReport` naming what it aborted. Total bound: 10 s plus the
   metrics listener's drain.

## Compatibility during migration

- `AppState::new`, `http::router(state)`, `http::serve`, `AppState::tick_once`,
  `Engine::tick_once` and the `with_*` setters keep working. `AppState::new` and the builder
  share one internal constructor; `router(state)` is the builder's router with no
  contributions.
- `spawn_ticker`/`spawn_subscriber` stay as thin wrappers, `#[deprecated]` in the last PR.
- `axl serve` moves onto the builder in the first PR. Its log lines, flags and env vars do
  not change. `axl serve` passes no extension.
- MCP catalog, `/v1` responses and authorization rules do not change for built-ins.

## Compatibility promise

Pre-1.0 Axle can break anything. The proposal (decision D2): only `axle::embed` is covered.
A breaking change there ships only as `feat!` in a minor version, with a CHANGELOG
"Embedding" note and, where it can be done, the old item deprecated one release earlier.
`AppState`, `Store`, `Event` variants, service internals and the UI are not covered.

## Test strategy

New tests follow `AGENTS.md`: store changes get `store_matrix!` tests; spawned fake binaries
go through `fake_bin`.

- **Build validation** (`tests/embed_build.rs`): duplicate names, route conflicts, reserved
  prefixes, tool conflicts, registry errors, placement errors. Assert nothing was spawned
  (a counting `Job` whose `run` must not be called; no `TcpListener`).
- **Jobs** (`tests/embed_jobs.rs`): `Every` cadence under paused time; cancel on shutdown;
  a panicking job restarts with backoff; a job that ignores cancel is aborted after
  `JOB_DRAIN` and named in the report; `spawn_child` tasks end with the parent.
- **Cluster jobs** (`tests/leader_lease.rs`, extended; Postgres under `pg-tests`): two
  servers on one schema run a cluster job once; killing the leader's session moves it;
  per-scope instances follow `ScopeDirectory` changes; `api` role runs none; SQLite runs
  them locally.
- **Subscribers**: `Local` does not see relayed events; `All` does; a forced lag calls
  `resync` once; a slow subscriber does not delay another.
- **Routes and auth** (`tests/embed_http.rs`): each `RouteAuth`; a fake `Authenticator`;
  scope binding (a grant for scope A cannot act in B, a disabled scope is refused);
  CSRF (Ambient non-GET without the token or with a foreign `Origin` is 403, Bearer is
  exempt); role checks; fail-closed on `AuthError` and on a panic; server middleware
  present on extension responses (version headers).
- **MCP tools**: merged `tools/list`; identity resolved before the handler; a core-name
  conflict fails `build()`; peer text framed.
- **Engine API** (`tests/engine_api.rs`): every route; activity cursor pages
  (`store_matrix!`); `PUT` rules writes the setting and refuses built-ins; a double
  `POST /actions` with one key acts once; a different body with the same key is 409.
- **Lifecycle policy**: the existing lifecycle tests pass through `BuiltinPolicy`; a test
  policy changes lease length, nudge count and stall handling, and the guarded transition
  still refuses a decision that lost a race; guard rails (lease bounds, auto-complete AND,
  force-release human-only) hold against a hostile policy.
- **Parity**: `axl serve` starts the same loops and routes before and after (a test lists
  the supervisor's job names and the router's paths).

## Success criteria

1. `src/main.rs` `serve` is config, storage, `ServerBuilder::new(..).build()?.serve(..)`
   plus logging. No `tokio::spawn` left in it.
2. Every row of the "Background work" table runs as a registered job, subscriber or
   server-owned task, and the supervisor can list them.
3. A test crate (`tests/embed_*`) registers a job, a subscriber, routes behind a fake
   `with_auth`, a tool and an engine rule, and every one works without touching `AppState`.
4. `/v1/engine/*` serves everything the Engine page shows; the page calls the same service.
5. All existing tests pass unchanged, including `tests/leader_lease.rs`.

## Open decisions for the owner

**D1. Who enforces CSRF for `with_auth` cookie credentials?**
- A. The server, always: the host marks a credential `Ambient` and supplies the session's
  CSRF token; the core checks the header and `Origin` on every non-GET.
- B. The host, inside `authenticate`.
- C. Neither; require bearer credentials only (the React app keeps a token in memory).

Recommended: **A.** It keeps "CSRF on every POST" a core rule; a host that forgets cannot
open a hole; C would push the SaaS into storing tokens in JavaScript.

**D2. Source-compatibility promise for linked extensions.**
- A. None until 1.0.
- B. `axle::embed` only: breaking changes only in a minor bump as `feat!`, with a CHANGELOG
  "Embedding" note and one release of deprecation where feasible.
- C. Semver on the whole crate.

Recommended: **B.** The SaaS gets a narrow, predictable surface; the rest of Axle stays free
to change. C would freeze `AppState` and `Store`.

**D3. Wake-channel registration vs the persisted `WakeChannel`.**
- A. Add `WakeChannel::Extension(String)` stored as `ext:<name>`. Ship a tolerant parse
  (unknown `ext:` words read as `Extension`) one release before any extension channel can
  be written, so a rolling deploy never meets a word an old binary cannot read.
- B. Keep `WakeChannel` closed; extension channels are a separate server-side "notify"
  path that does not touch the session's channel.
- C. Defer until the SaaS names a channel.

Recommended: **A, in two releases.** Hosted runners are real session wakes and belong in
the same routing; B would fork the routing logic. The tolerant read is cheap to ship early.

**D4. Where does the extension crate get its config?**
- A. Axle passes through `AXL_EXT_<NAME>_*` variables in `ServerConfig`.
- B. The SaaS reads its own config and passes typed values into its registrations; Axle
  gives extensions read-only `ServerConfig` only.
- C. Extension-registered keys in Axle's settings table, per scope, editable.

Recommended: **B** for process config. Use C only when a feature needs per-scope settings
the owner edits, and register those keys through the builder then.

**D5. When does the lifecycle policy seam ship relative to the generic seams?**
- A. With the jobs and events seams (PR 1): the trait plus `BuiltinPolicy` (a move of the
  existing code), and stall handling as its first user once cluster jobs exist (PR 5).
- B. After all generic seams.
- C. Only when the SaaS names a lifecycle feature.

Recommended: **A** (the owner's stated preference). The trait is a move of existing
decisions, cheap to land early, and the stall work (axl-b163b6d0) needs a home now.

## Risks

- **No fencing token.** A leader stalled longer than the 5 s grace (a blocked executor
  thread) can still write after a new leader starts. Mitigation: idempotent writes in every
  cluster job. A DB-side fencing token is a follow-up to #273, not part of this work.
- **Multi-scope leadership.** Under #273 as written, each `AppState` builds its own
  `LeaderLease` (`http/mod.rs:123` (#273)) on the same schema lock, so with several scope
  states only one scope's loops would ever run. The builder's single lease fixes this; an
  embedder that keeps calling `spawn_leader_tasks` per scope keeps the bug.
- **Bus relay per scope state.** Each `EventBus::new` opens its own relay and `LISTEN`.
  With many scopes that is many connections; a shared relay per storage is a follow-up.
- **Bridge offline catalog** omits extension tools.
