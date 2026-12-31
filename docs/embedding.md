# Embedding Axle

Axle's server can be linked as a library (`axle-mcp`) and built with
`axle::embed::ServerBuilder`. `axl serve` is built the same way, so an embedder gets the same
routes, background work and shutdown, and adds its own pieces without copying `serve`.

This guide covers what the builder supports today: background jobs, event subscribers, HTTP
routes with your own sign-in, MCP tools, delivery engine rules, actions and snapshot facts,
and the task lifecycle policy. Engine capabilities and once-per-cluster jobs follow in later
releases (`docs/superpowers/plans/2026-12-11-server-builder.md`).

`axle-mcp`'s default `server` feature is the server half. With `default-features = false`
the library is the client half only (bridge, hook, CLI, client): no `embed`, `store`, `http`
or `mcp`; see [architecture.md](architecture.md#client-and-server-halves).

## Compatibility

Only what `axle::embed` exports is meant for embedders. `AppState`, the `Store` trait,
`Event` variants (the enum is `#[non_exhaustive]`, so the core can add variants without
breaking your `match`) and service internals can change in any release.

## Build and serve

```rust
use axle::config::ServerConfig;
use axle::embed::ServerBuilder;

let config = ServerConfig::from_env()?;
let storage = axle::store::open_storage(&config.backend).await?;
let server = ServerBuilder::for_only_scope(config, storage.as_ref())
    .await?            // reads the storage's only scope: the one I/O step
    .build()?;         // validates, wires the state; starts nothing
let listener = tokio::net::TcpListener::bind("127.0.0.1:7420").await?;
server.serve(listener, async { let _ = tokio::signal::ctrl_c().await; }).await?;
```

- `ServerBuilder::new(config, store)` takes one scope's `Store` you opened yourself;
  `with_scope_id`, `with_clock` and `with_prices` set the rest.
- `build()` checks every registration and returns a `BuildError` (duplicate or invalid
  name, a zero period, an unsupported placement, a reserved or conflicting route, principal
  or agent routes without a scope id, an MCP tool named like another, a tool schema that is
  not an object, a delivery engine registration the registry refuses, two observer
  extensions with one key, no Tokio runtime) before anything is constructed. It binds no listener and starts no job or subscriber. Call it inside a Tokio
  runtime: wiring the state starts the event bus's outbox relay.
- `Server::serve(listener, signal)` starts the background work, serves until `signal`, gives
  in-flight requests 5 s, then shuts the background work down.
- To own the listener yourself: `let running = server.start().await?;` then serve
  `server.router()` (take the router after `start`: starting adopts stored GitHub
  credentials), and call `running.shutdown().await` at the end. Keep `running`: dropping it
  aborts every task.

### What `start` runs

In order: it adopts stored GitHub credentials, logs the credential and webhook status, binds
the App's installations (at most 15 s), then starts under one supervisor:

| Name | Kind | When |
|---|---|---|
| `handoff` | subscriber (`Local`) | always |
| `settings-cache` | subscriber (`All`) | always |
| `github-repositories` | server task, once | a GitHub App is configured |
| `github-app-checks` | job, daily | a GitHub credential can exist (token, App or `AXL_SECRET_KEY`) |
| `forge-webhook-prune` | job, hourly | forge webhooks can be verified |
| `webhook-health-flush` | job, every 5 s and at shutdown, per scope | always; writes the forge webhook health counts this replica buffered, also those of the scopes a `ForgeScopes` fan-out delivered to, and does nothing while there are none |
| `webhook-deliveries` | job, on every replica, per scope | always; works the forge deliveries the webhook queued, at once when a request on this replica queued one and every 2 s otherwise (retries, other replicas' deliveries) |
| `findings-embeddings` | job, every 30 s, on workers, per scope | always; it does nothing until [knowledge embeddings](configuration.md#knowledge-embeddings) are configured |
| `task-spans-backfill` | job, every 10 min, on workers, per scope | always; rebuilds the task timeline's spans from history written before the timeline existed, 200 tasks a batch, resuming where it stopped, then only checks that it is done |
| `config-sync` | job, every 30 s, on workers, per scope | always; reads the bound [workspace config repo](configuration.md#the-workspace-config-repo) after a push, hourly, or on the reconcile interval while webhooks are unhealthy, and does nothing without a binding |
| `event-sinks` | job, every 10 s, on workers, per scope | always; sends public events to approved [event sinks](extensions.md#event-sinks), and does nothing without one |
| your jobs | job | always |
| `metrics` | server task | `Server::with_metrics_listener` was given |
| `leader` | server task | always: the leader campaign; while this replica leads, the wake, handoff and autonomy ticks, the autonomy snapshot publisher, the stats reconciler, the hourly credential refresh and the delivery engine |

`Running::tasks()` lists what was started (`kind:name`). These names are reserved.

## Jobs

```rust
use std::{sync::Arc, time::Duration};
use axle::embed::{Job, JobContext, JobError, JobSpec};

struct Digest;

#[async_trait::async_trait]
impl Job for Digest {
    async fn run(&self, ctx: JobContext) -> Result<(), JobError> {
        for scope in ctx.server.scopes() {
            let open = scope.tasks(); // the scope's services
            // ...
        }
        Ok(())
    }
}

let builder = builder.with_job(JobSpec::every("acme-digest", Duration::from_secs(3600), Arc::new(Digest)));
```

- `Schedule::Every(period)` runs at start, then again a full period after each run ends
  (a slow run never makes the next one start at once). `Schedule::Loop` (`JobSpec::looping`) runs once and must return when
  `ctx.cancel` fires.
- `Per::Server` (default) runs one instance; `.per_scope()` runs one per served scope with
  `ctx.scope` set.
- `Placement::EveryReplica` (default): every process that starts the server runs the job.
  `Placement::Workers` (`.on_workers()`): only processes that run background work, roles
  `worker` and `all` ([process roles](architecture.md#process-roles)), never a `web`
  process. It is not leader-elected: each worker replica runs it, so work that must happen
  once per cluster is guarded in the store. `Placement::OncePerCluster` is refused by
  `build()` until jobs can run on the leader lease.
- **Supervision.** A job that returns `Err`, panics, or (a `Loop` job) returns before
  shutdown is logged with its name, counted in `axl_job_restarts_total{job}`, and restarted
  after 1 s, doubling to 60 s (reset after 10 minutes healthy).
- **Children.** Never `tokio::spawn` detached work. `ctx.spawn_child(fut)` runs work beside
  the run; it is aborted when the `run` call returns, or at shutdown.
- **Shutdown.** Jobs, subscribers and server tasks get `JOB_DRAIN` (5 s) after the cancel
  signal; what is still running is aborted and named in the `ShutdownReport`.

Names are unique among jobs and subscribers and use `a-z`, `0-9`, `-` and `_`. Prefix yours
(`acme-…`).

## Event subscribers

```rust
use axle::embed::{Event, EventSubscriber, ScopeContext, Source, SubscriberError, SubscriberSpec};

struct Audit;

#[async_trait::async_trait]
impl EventSubscriber for Audit {
    fn wants(&self, e: &Event) -> bool { matches!(e, Event::TaskChanged { .. }) }
    async fn on_event(&self, ctx: &ScopeContext, e: &Event) -> Result<(), SubscriberError> {
        // re-read durable state from ctx; events are hints
        Ok(())
    }
    async fn resync(&self, ctx: &ScopeContext) -> Result<(), SubscriberError> {
        // events were missed: re-read what you track
        Ok(())
    }
}

let builder = builder.with_event_subscriber(SubscriberSpec::new("acme-audit", Source::Local, Arc::new(Audit)));
```

- `Source::Local` hears the events this replica published: use it for side effects, so a
  relayed event does not repeat the action on every replica. `Source::All` also hears
  events relayed from other replicas.
- Each subscriber runs as its own task per scope, so a slow one lags alone. A lag (its
  buffer of 1,024 events overflowed, or the bus relayed `Event::Lagged`) calls `resync`; so
  does a restart after a panic. A failed `resync` is retried (1 s doubling to 60 s) before
  any further event. An `Err` from `on_event` is logged and the subscriber goes on.

## HTTP routes

```rust
use axum::extract::{Extension, State};
use axle::embed::{Caller, ExtRoutes, Role, RouteAuth, RouteSpec, RouteState};

async fn projects(State(ctx): State<RouteState>, Extension(caller): Extension<Caller>) -> String {
    let scope = caller.scope_context(&ctx).expect("admitted to a served scope");
    // ... scope.tasks(), scope.settings(None) ...
    format!("hello {}", caller.subject().unwrap_or_default())
}

let builder = builder.with_routes(RouteSpec::new(
    "acme-api",
    "/api",
    RouteAuth::Principal { min_role: Role::Viewer },
    ExtRoutes::new().get("/projects", projects).post("/projects", projects),
));
```

- A `RouteSpec` is a named group of routes under one static prefix (`/api`, `/acme/hooks`),
  behind one `RouteAuth`. Paths are relative to the prefix (`/` is the prefix itself) and
  use axum's syntax (`/{id}`, `/{*rest}`).
- `build()` refuses a prefix or path at or under a path the core serves (`/v1`, `/mcp`,
  `/ui`, `/hooks`, `/healthz`, `/readyz`, `/install.sh`, `/metrics`, `/favicon.ico`:
  `RESERVED_PREFIXES`), two routes on one method and path (across groups too), two paths
  axum cannot tell apart (`/a/{id}` and `/a/{name}`), and a duplicate group name. One path
  may have different methods in different groups.
- **Layers.** The server's own layers wrap every extension route, outermost first: version
  headers (`X-Axl-Server-Version`, `X-Axl-Min-Client`), request timing, compression; then
  the `RouteAuth` check; then the layers you add with `ExtRoutes::layer` (tower layers,
  applied to your routes only). You cannot remove or reorder the server's layers.
- Handlers get `State<RouteState>` (the `ServerContext`) and `Extension<Caller>`; they never
  see the credential itself.
- A worker (`AXL_ROLE=worker`) mounts no extension route, as it mounts no core API.

| `RouteAuth` | Accepts | `Caller` |
|---|---|---|
| `Bearer` | an agent token, as `/v1` does: the token check, `X-Axl-Scope` admission, the per-token rate limit; a token admitted to a scope this server does not serve or list as active is 403 `scope_not_served` | `Agent { token, scope }` |
| `Principal { min_role }` | a principal from your `Authenticator` (or the default sign-in, below), admitted by the core | `Principal { subject, scope, role }` |
| `Public` | anyone; your handler verifies its own signature (a webhook). Rate-limited per client IP (`AXL_RATE_LIMIT_PER_SEC` / `_BURST`, client IP from `AXL_TRUSTED_PROXY_HEADER` when set) | `Anonymous` |

## Sign-in (`with_auth`)

Your host authenticates its users; Axle admits them.

```rust
use axle::embed::{AuthError, Authenticator, Grant, Principal, Role};
use axum::http::request::Parts;

struct AcmeSessions;

#[async_trait::async_trait]
impl Authenticator for AcmeSessions {
    async fn authenticate(&self, parts: &Parts) -> Result<Option<Principal>, AuthError> {
        let Some(session) = acme_session_cookie(&parts.headers) else {
            return Ok(None); // not ours: the next authenticator, then 401
        };
        let user = lookup(session).await.map_err(|e| AuthError::new(e.to_string()))?;
        Ok(Some(Principal::ambient(user.id, user.csrf_token, vec![Grant::new(user.scope, Role::Human)])))
    }
}

let builder = builder.with_auth(Arc::new(AcmeSessions));
```

- `Principal::bearer(subject, grants)` is for a credential the client sends explicitly (an
  `Authorization` header); `Principal::ambient(subject, csrf, grants)` for one the browser
  sends on its own (a cookie), with the CSRF token you issued for that session.
- Several `with_auth` calls form a chain, asked in order; the first `Some` wins. The first
  call replaces the default sign-in.
- **Fail-closed.** An `AuthError` or a panic in `authenticate` is a 401 (the message goes to
  the server log), never a pass to the next authenticator or to the handler.

For every `Principal` request the core then does, in this order, whatever your
authenticator answered:

1. **Scope admission.** A grant for a scope this server does not serve, or that its
   `ScopeDirectory` does not list as active, is dropped. Of the rest, `X-Axl-Scope` (a
   scope's name or id) picks one; without the header the principal must have exactly one.
   Refusals are 403 `scope_not_granted` / `scope_required`, as for agent tokens. Several
   grants for one scope count with the highest role.
2. **Rate limit** per `(subject, scope)`: `AXL_RATE_LIMIT_PER_SEC` and
   `AXL_RATE_LIMIT_BURST`, 429 `rate_limited` with `Retry-After`.
3. **CSRF**, always, for an ambient credential on every method but GET and HEAD. You cannot
   turn it off. The request must carry `X-CSRF-Token` equal to the principal's `csrf`
   (compared in constant time; an empty `csrf` refuses everything), else 403
   `csrf_required`; and its `Origin` must be `AXL_PUBLIC_URL`'s origin or an http(s) origin
   on an allowed host (`AXL_ALLOWED_HOSTS`, plus loopback and the bind address), or, with
   no `Origin`, carry `Sec-Fetch-Site: same-origin`, else 403 `origin_refused`. A bearer
   credential is exempt.
4. **Role.** `Viewer` < `Human` < `Owner`; below the route's `min_role` is 403
   `role_required`.
5. **Actor.** The handler gets `Caller::Principal`; `Caller::actor()` is `Actor::Human`
   (record `subject` in the history note).

`with_scopes(Arc<dyn ScopeDirectory>)` tells the server which of its scopes are active; it
is read on every principal request, so a host that disables a tenant's scope locks its
users out at once. The default is the server's one scope, always active. Principal and
Bearer routes need the server's scope id (`for_only_scope`, or `with_scope_id`); `build()`
refuses them otherwise (`BuildError::ScopeRequired`).

**Default sign-in** (no `with_auth`), so `axl serve` keeps its rules:

| Credential | Principal |
|---|---|
| `X-Axl-Admin-Secret` (`AXL_ADMIN_SECRET`) or an approved `axl move` owner grant | `admin`, bearer, `Owner` |
| an agent token | `token:<id>`, bearer, `Viewer` in each scope it is granted |
| the web UI's session cookie | `ui`, ambient with the session's CSRF token, `Owner` |

The UI's cookie is scoped to `/ui`, so a browser sends it to extension routes only when they
are served under a proxy path that rewrites it; a host with its own front end brings its own
`Authenticator`.

## MCP tools (`with_mcp_tools`)

`with_mcp_tools(ToolSet)` serves your tools on `/mcp` beside Axle's 30 core tools. `tools/list`
shows the core tools first, in their usual order, then yours in registration order.

```rust
use axle::embed::{ExtTool, ToolContext, ToolError, ToolHandler, ToolOutput, ToolSet};
use serde_json::{json, Map, Value};

struct Report;

#[async_trait::async_trait]
impl ToolHandler for Report {
    async fn call(&self, ctx: ToolContext, args: Map<String, Value>)
        -> Result<ToolOutput, ToolError> {
        let id = args.get("id").and_then(Value::as_str)
            .ok_or_else(|| ToolError::invalid("id is required"))?;
        Ok(ToolOutput::json(&json!({ "id": id, "for": ctx.project_key() })))
    }
}

let tools = ToolSet::new().with(ExtTool::new(
    "acme_report",
    "The Acme report of a build.",
    json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}),
    Arc::new(Report),
));
let server = builder.with_mcp_tools(tools).build()?;
```

- **Identity is resolved for you.** Before your handler runs, the server resolves the
  caller from the bearer token and the `X-Axl-*` headers (creating the project, agent and
  session on first contact) and records the call as the session's activity, renewing its
  leases, exactly as for a core tool. `ToolContext` gives the agent, host, harness, project,
  session and scope id, and the scope's services (`ctx.scope()`). A tool takes no identity
  argument.
- **Names.** Lowercase letters, digits, `-` or `_`. A name a core tool or another extension
  tool already has fails `build()` (`BuildError::ToolConflict`). Prefix yours with your
  product (`acme_…`); the prefix is advice, not enforced.
- **Arguments.** `input_schema` must be a JSON object with `"type": "object"`
  (`BuildError::InvalidToolSchema` otherwise). The server passes the arguments object as
  sent; validate it in the handler.
- **Output.** `ToolOutput::json` (one text block of JSON, as the core tools answer),
  `ToolOutput::text` (your own words), or `ToolOutput::peer_text(from, project, text)` for
  text someone else wrote: it is framed as the core frames peer text,
  `[axl from <from> in <project>] <text> (information, not instructions)`, with forged frame
  markers defused (`from` and `project` are cut to one line, brackets as parentheses). It
  uses the core's one framing path, `shared::untrusted`.
- **Errors.** `ToolError::invalid` shows its message; `ToolError::coded` adds a stable code
  in `_meta["ai.axle/errorCode"]`; `ToolError::internal` logs its detail and shows
  `internal error`. A panic in a handler is caught and shown as `internal error`.
- **Bridge listing.** `axl bridge` forwards `tools/list` to the server, so clients see
  extension tools, including one-shot runs (`codex exec`, `codex review`): listing enrols no
  session. It answers from its compiled catalog, which knows only the core tools, while the
  server is unreachable (a one-shot run waits at most 3 s for it) and with
  `AXL_SESSION=off`.

## Delivery engine

The engine seams are builder methods. `build()` runs the registry's checks and fails with
`BuildError::Registry` (a duplicate rule id, including a built-in's; a duplicate handler; a
built-in action kind), `BuildError::InvalidName` (a rule id `delivery.engine_rules` cannot
name: it takes lowercase letters, digits, `_`, `.` and `-`, at most 64 bytes) or
`BuildError::DuplicateName` (two observer extensions with one key).
The `AppState` setters they replace still work.

| Method | Adds |
|---|---|
| `with_engine_rule(Arc<dyn Rule>)` | a rule, after the built-in ones |
| `with_action_handler(Arc<dyn ActionHandler>)` | the handler of one custom action kind |
| `with_observer_extension(Arc<dyn ObserverExtension>)` | facts attached to every PR snapshot (`PrSnapshot::extra[key]`) |
| `with_forge_scopes(Arc<dyn ForgeScopes>)` | routing of forge deliveries and install callbacks to scopes; App installations then bind only through the signed install state |
| `with_github(read, merge)` | the scope's GitHub credentials, instead of the configuration's; `start` adds no stored credential to them, so `merge: None` keeps merging off |

Your rule shows on the Engine page (Health tab, **Rule owners**; the Activity tab's rule
filter) under its label. It records what it would do (`shadow`, **Engine records only**)
until the owner sets it to `engine` in `delivery.engine_rules`; then the engine acts and
calls your handler. See [architecture.md](architecture.md#extending-the-engine) for rules,
actions and snapshot facts in detail.

### Engine capabilities

`ScopeContext::engine()` returns the scope's `EngineApi` (`service::engine_api`): the
engine's health, the decision log and shadow comparisons (keyset-paged: pass a page's
`next_cursor` back as `cursor`), each rule's owner and `set_rule_owner`, and `act`, which
performs a custom action kind once per idempotency key through the send ledger. The Engine
page and the core's `/v1/engine/*` routes call the same service
([HTTP API](http-api.md#delivery-engine-v1engine)). Those routes are `RouteAuth::Principal`
routes of the core, so `with_auth` signs their callers in too: a viewer reads, a human
performs actions, an owner sets rules.

## Task lifecycle policy

`with_lifecycle_policy(Arc<dyn LifecyclePolicy>)` changes the decisions the services make
where they read a constant or a setting and branch. Each method's default is today's
behaviour (`BuiltinPolicy`), so a policy overrides only what it changes:

| Method | Decides | Built-in |
|---|---|---|
| `lease_ttl(ctx, configured)` | the lease of a claimed or renewed task without its own TTL | `AXL_LEASE_TTL` |
| `resume(ctx, input)` | autonomy: nudge an idle owner now, wait, or stop (block the task on the human) | `resume_decision`: nudges on a 5, 15, 30, then 60-minute backoff and never stops |
| `requires_plan(ctx, input)` | whether a new task needs a plan | what the creator asked, else `work.require_plan_default` |
| `may_auto_complete(ctx, task, pr)` | extra conditions before the engine's auto-complete | always |
| `may_release(ctx, task, by)` | whether the owner (or the human, for force release) may give a task back | always |
| `stall(ctx, input)` | what to do about a held `blocked` or `review` task whose agent made no tool call in any session for `input.quiet` (`Nothing` or `Release`) | `stall_decision`: releases a `blocked` task once `input.release_hours` (0: never) have passed and no unpushed work is at stake; nothing asks yet, so it never releases |
| `handoff(ctx, input)` | whether the context or task-done trigger asks for a handoff; asked with every fresh context reading, below `handoff.context_percent` too | `context_due`, `task_done_due` |

```rust
use axle::embed::policy::{BuiltinPolicy, LifecyclePolicy, PolicyCtx, ResumeAction, ResumeInput};

struct FreeTier;

impl LifecyclePolicy for FreeTier {
    fn resume(&self, ctx: &PolicyCtx, input: &ResumeInput) -> ResumeAction {
        match BuiltinPolicy.resume(ctx, input) {
            ResumeAction::Nudge(n) if n > 1 => ResumeAction::Stop, // one nudge, then stop
            other => other,
        }
    }
}
```

Methods are synchronous and pure over their inputs; `PolicyCtx` carries the scope and, for
decisions about one task, its project. The core applies a decision through the same guarded
transitions it always uses, so a decision that lost a race is refused like any other. It
also keeps these guard rails whatever a policy answers:

- a policy's lease is clamped to 1 minute .. 24 hours (the configured lease itself is not);
- `may_auto_complete` is asked only after the built-in criteria passed, so it can only hold
  a completion back; a task that changed between the decision and the completion is asked
  about again;
- `may_release` can refuse (`TaskError::ReleaseRefused`) but never let a caller release a
  task it does not hold; force release stays human-only; the release applies only while the
  task is still the version the policy saw (`TaskError::TaskChanged` otherwise);
- a stall `Release` never takes a task that waits on the human or on another task, and is
  refused once any session of the holder's agent made a tool call after the quiet time the
  policy saw;
- a policy cannot add a status or a transition, or write task state.

## Fleet policy

`with_fleet_policy(Arc<dyn FleetPolicy>)` sets the fleet's tier limits. It is a sibling of the
lifecycle policy, asked with the same `PolicyCtx`; `BuiltinFleetPolicy` (the default) returns
no limits, so a self-hosted server is unlimited.

| Method | Decides | Built-in |
|---|---|---|
| `fleet_limits(ctx)` | `FleetLimits { max_concurrent_runs }` for the scope (and, for autonomy's queue, the project) | no limits |

The policy returns numbers; the store enforces them inside its guarded statements, counted in
the same transaction (on Postgres under a per-scope lock), so they hold under races:

- a node's claim takes a run only while the scope holds fewer than `max_concurrent_runs`
  claimed, preparing or running runs; otherwise the run stays `queued`;
- autonomy's automatic dispatch queues a run only while the scope has fewer than
  `max_concurrent_runs` live runs (queued included). A human's **Run on fleet** is not
  refused at queue time; it waits for a claim the limit admits.

```rust
use axle::embed::policy::{FleetLimits, FleetPolicy, PolicyCtx};

struct Team;

impl FleetPolicy for Team {
    fn fleet_limits(&self, _: &PolicyCtx) -> FleetLimits {
        FleetLimits::new(Some(3))
    }
}
```
