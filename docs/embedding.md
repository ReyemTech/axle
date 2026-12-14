# Embedding Axle

Axle's server can be linked as a library (`axle-mcp`) and built with
`axle::embed::ServerBuilder`. `axl serve` is built the same way, so an embedder gets the same
routes, background work and shutdown, and adds its own pieces without copying `serve`.

This guide covers what the builder supports today: background jobs, event subscribers and
the task lifecycle policy. Routes, sign-in, MCP tools and engine seams follow in later
releases (`docs/superpowers/plans/2026-12-11-server-builder.md`).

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
  name, a zero period, an unsupported placement, no Tokio runtime) before anything is
  constructed. It binds no listener and starts no job or subscriber. Call it inside a Tokio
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
- `Placement::EveryReplica` is the only placement for now: every process that starts the
  server runs the job. `Placement::OncePerCluster` is refused by `build()` until jobs can
  run on the leader lease.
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

## Task lifecycle policy

`with_lifecycle_policy(Arc<dyn LifecyclePolicy>)` changes the decisions the services make
where they read a constant or a setting and branch. Each method's default is today's
behaviour (`BuiltinPolicy`), so a policy overrides only what it changes:

| Method | Decides | Built-in |
|---|---|---|
| `lease_ttl(ctx, configured)` | the lease of a claimed or renewed task without its own TTL | `AXL_LEASE_TTL` |
| `resume(ctx, input)` | autonomy: nudge an idle owner now, wait, or stop | `resume_decision` with `work.autonomy_max_nudges` |
| `requires_plan(ctx, input)` | whether a new task needs a plan | what the creator asked, else `work.require_plan_default` |
| `may_auto_complete(ctx, task, pr)` | extra conditions before the engine's auto-complete | always |
| `may_release(ctx, task, by)` | whether the owner (or the human, for force release) may give a task back | always |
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
- a policy cannot add a status or a transition, or write task state.
