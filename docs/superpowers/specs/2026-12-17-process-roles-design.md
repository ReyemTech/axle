# Process roles: `--role`, the worker split, and the `all` supervisor

Task axl-03b9f8d0. Owner's decision: option C. Delivered as two stacked branches:

1. `feat/axl-03b9f8d0-process-roles`: `--role` (with `web` as the canonical name and `api` its
   alias), the role in `/readyz` and `axl status`, the `Placement::Workers` job seam, and
   the Helm `worker.enabled` split (Postgres only).
2. `feat/axl-03b9f8d0-role-supervisor`: `axl serve --role all` (the default) becomes a small
   supervisor that runs `--role web` and `--role worker` as two child processes on the same
   machine, on SQLite too.

## Where we start

`AXL_ROLE=api|worker|all` already exists (4d0d322e) and runs in one process:

- `api` serves `/v1`, `/mcp`, `/ui` and SSE; the leader lease is `Disabled`, so no ticker, no
  autonomy publisher, no delivery engine.
- `worker` serves only `/healthz`, `/readyz` (and the metrics listener); it campaigns for the
  lease on Postgres and always leads on SQLite (`Election::Local`).
- `all` does both.

Everything a `web` process and a `worker` process share already goes through the database:
rows, plus the outbox for events (`src/events.rs`). Each process's `EventBus` writes an
outbox row per event and relays every other process's rows to its own subscribers: on
Postgres a `LISTEN/NOTIFY` wake-up with a 30 s safety poll, on SQLite a poll (1.5 s today).
The UI reads the autonomy snapshot the leader publishes (`AutonomyStatusChanged` then a
stored-row read), so a `web` process never computes autonomy.

## Roles

`ServerRole::{Web, Worker, All}`. `Web` is the canonical name of the old `Api`; the parser
accepts `web` and `api` (so `AXL_ROLE=api` keeps working everywhere it is deployed), and
`ServerRole::name()` and `Display` say `web`. `--role` on `axl serve` takes precedence over
`AXL_ROLE` (`Overrides::role`), parsed by the same function, so the flag and the variable
share one error text: `--role and AXL_ROLE must be web, worker or all (api is an alias of
web), got "…"`.

`ServerRole::serves_web()` and `runs_background()` replace the `!= Api` / `== Worker`
comparisons where new code needs them.

## Readiness and liveness

- `/healthz` is unchanged: the process answers.
- `/readyz` keeps its plain `ok` / 503 `store unavailable` body for probes and scripts (a test
  pins it). With `Accept: application/json` it answers
  `{"status":"ok"|"unavailable","role":"web"|"worker"|"all","version":"…"}` plus, where
  background work runs, `"leader": bool` (`LeaderLease::is_leader()`, a watch read: cheap).
- `axl status` asks for the JSON (`Api::readiness`) and adds a `Role` row under Connection:
  `web (API, MCP and UI; background work runs elsewhere)`, `worker|all (holds the leader
  lease: …)` or `(this process is not leading: …)`, which claims nothing about who leads. An older server sends plain `ok`, which parses to a
  `Readiness` with nothing known, and the row is left out.
- Branch 2: a supervised `web` child adds `"worker": {...}` (the worker child's own JSON
  readiness, or `{"status":"unreachable"}`) to its JSON `/readyz`, by asking the worker's
  probe port with a 1 s timeout, only for JSON requests. Plain probes never wait on the
  worker. `axl status` then shows a `Worker` row too, which works for a remote server as
  well, because the question goes through the web child.

## Cross-process events per backend

- **Postgres:** unchanged. Outbox row per event, `NOTIFY` per row, every process relays the
  others' rows; 30 s safety poll while `LISTEN` is up, 1.5 s while it is down.
- **SQLite, one process** (`--role all` with the escape hatch, `web` or `worker` alone, tests):
  unchanged in-process broadcast. The relay's poll skips this process's own rows
  (`_axl_origin`), so nothing is delivered twice.
- **SQLite, supervised:** the same relay. Branch 2 shortens the poll when the store has no
  `LISTEN` at all (`outbox_listener()` returns `Ok(None)`, which only SQLite does) from 1.5 s to
  250 ms: one indexed `seq > ?` read per tick per process, which costs nothing next to the
  request load, and keeps SSE and wakes (`WakeRequested` published by the worker's ticker,
  read by a bridge on the web child's `/v1/events`) within a quarter second. Postgres keeps
  1.5 s while `LISTEN` is down, so a database outage does not turn N replicas into a
  4-a-second poll each.

## SQLite with two writer processes

Already in place, and checked:

- WAL for every file database (`journal_mode(Wal)`), set under the migration lock.
- `busy_timeout` (`AXL_SQLITE_BUSY_TIMEOUT_SECS`, default 5).
- Every write transaction is `BEGIN IMMEDIATE` (`ScopedPool::write`), so a writer takes the
  lock up front and waits in the busy handler; there is no read-then-upgrade that SQLite
  would fail at once with `SQLITE_BUSY_SNAPSHOT`.

Not in place, fixed in branch 2: **cluster locks.** `Store::cluster_lock` on SQLite returns an
empty guard ("one process serves the database"). With two processes, `WakeRouting` (the web
child routes wakes for requests; the worker's ticker routes due wakes) and `UiMerge` would no
longer serialise. Branch 2 implements the SQLite guard as OS file locks
(`std::fs::File::try_lock`, `flock` on Unix, per open file description): one file per
`(kind, key)` in `<db>.locks/`, named by a hash of the key, all tried at once and released on
a miss, retried with the Postgres backoff (5 ms doubling to 100 ms, 30 s then
`LockTimedOut`), and released when the guard drops or the process dies. An in-memory
database keeps the empty guard.

An in-memory SQLite database cannot be shared between processes, so the supervisor runs
`all` in one process for it (with a log line), as today.

## Migrations

**The supervisor migrates, once, before it spawns either child.** It binds `AXL_BIND` with
the existing startup listener (`http::starting`: `/healthz` 200, `/readyz` 503), runs
`store::run_migrations` (the same `run_logged` path, under the SQLite `<db>.migrate.lock` or
the Postgres advisory lock), stops the startup listener and spawns the children. Each child
still opens the store the usual way, takes the same lock, and finds nothing pending.

Why not "the web child migrates and the worker waits on `/readyz`": the worker would need the
web child's address and a wait loop, and a crash-looping web child would hold the worker in
it; the supervisor's order is simpler and keeps one migrator per start. The cost is a short
gap between the startup listener closing and the web child binding, in which a connection is
refused; probes and `axl status` tolerate one refusal. A crashed child restarted by the
supervisor reopens the store and finds nothing pending.

On Kubernetes with `worker.enabled`, the web Deployment's `migrate` init container still
migrates; the worker pod's open finds nothing pending (and a worker that starts first
migrates under the same advisory lock, which is safe).

## Binding

- The web child binds the address the supervisor's startup listener got for `AXL_BIND` /
  `--bind` (so `--bind 127.0.0.1:0` names one real port throughout), and the metrics
  listener `AXL_METRICS_BIND` if set.
- The worker child binds `AXL_WORKER_BIND` as given; unset, loopback port 0, so the kernel
  picks a free port: nothing to collide with (a metrics listener on the next port, a second
  local server on `:7421`), and no check-then-bind race. A fixed port is the operator's
  choice and fails like any taken port (the supervisor restarts the worker).
- The worker reports where it listens: its own `axl: starting on http://ADDR` line, which
  the supervisor already reads to prefix it. The supervisor writes `worker-addr ADDR` to the
  web child's stdin (the pipe it already holds), at each web start and whenever a restarted
  worker reports a new address. The web child keeps the last one and asks it for readiness
  and metrics; before it knows one, its JSON `/readyz` says the worker is unreachable. No
  file, no environment variable, so nothing goes stale across restarts.
- The worker child gets no `AXL_METRICS_BIND`: the web child's `/metrics` appends the worker's
  series (fetched from the worker port), every sample labelled `role="web"` or
  `role="worker"`, so the one scrape target the chart and existing scrape configs know keeps
  the job loops' and the leader's series. `AXL_WORKER_METRICS_BIND` gives the worker its own
  listener instead (and then the web child does not merge).

## Signals and supervision

- SIGTERM and SIGINT on the supervisor are forwarded to both children as SIGTERM; it waits up
  to 12 s (under the chart's 15 s grace; the children drain requests and jobs for 5 s each),
  then SIGKILLs what is left. Unix only: the release targets are macOS and Linux; on another
  target `all` runs in one process.
- A child that exits with status 0 stopped on purpose (it got a signal too, as systemd and a
  terminal send one to the whole group): the supervisor stops the other and exits 0.
- A child that exits non-zero or by a signal is restarted after a backoff: 1 s, doubling to
  30 s, reset once a child has run for 60 s. 5 failures of the same child within 5 minutes:
  the supervisor stops the other child and exits 1, and the service manager (systemd
  `Restart=on-failure`, launchd `KeepAlive`, Kubernetes) takes over.
- Each child's stdout and stderr lines are prefixed `[web] ` / `[worker] `.
- Each child's stdin is a pipe the supervisor holds; a supervised child (`AXL_SUPERVISED=1`)
  reads it on a plain thread (not the runtime's blocking pool, which runtime shutdown would
  wait for) and shuts down at EOF, so a supervisor killed with SIGKILL leaves no orphan
  holding the ports. The supervisor closes it together with the SIGTERM, and a child whose
  `serve` fails exits at once and is restarted.
- Only a process that serves backups (web, or one-process `all`) sweeps leftover backup
  files at start, and only those untouched for 15 minutes: a restarting worker never
  deletes a backup the web child is writing.

## Service units

`axl service` keeps managing one unit (systemd user unit / launchd agent) that runs `axl
serve`: the supervisor. Nothing in the unit changes. systemd's default `KillMode=control-group`
sends SIGTERM to every process of the unit; the children's clean exit is handled as above.

## Escape hatch

`AXL_SUPERVISE=off` with role `all` runs everything in one process, as before branch 2.
Documented as advanced (tests and debugging, and an operator who wants one process). The
children are started with `--role web` / `--role worker`, so they never supervise.

## Helm

`worker.enabled` (default false), Postgres only (schema `allOf` and template `fail`):

- `<fullname>` gets `AXL_ROLE=web`; `replicaCount`, `resources`, `probes`, the PDB (when its
  minimum replicas > 1) and the migrate init container stay on it.
- `<fullname>-worker` runs `serve --role worker --bind 0.0.0.0:7420` with `AXL_ROLE=worker`,
  `worker.replicaCount`, `worker.resources` (default `resources`), `worker.probes` (merged
  over `probes`), its own PDB above one replica, no init container, and no Service except
  `<fullname>-worker-metrics` (plus a ServiceMonitor) when metrics are on. Its pod labels use
  the name `<name>-worker`, so the main Service, PDB and metrics Service never select it.
- `autoscaling` (CPU HPA) targets the web Deployment only and needs `worker.enabled`; with it
  on the Deployment renders no `replicas`.
- `worker.enabled=false` renders exactly what it rendered before (asserted in
  `tests/helm.sh`). The single pod sets no `AXL_ROLE`: after branch 2 it runs the
  supervisor and two processes in one container, which is fine (one PID 1 that forwards
  signals and reaps its children).

## Extending: a job that runs only where background work runs

`JobSpec::on_workers()` sets `Placement::Workers`: `Server::start` starts the job on
`worker` and `all` processes (under the supervisor, in the worker child) and skips it on a
`web` process. It is not leader-elected: with several worker replicas on Postgres each runs
it, so a job whose work must happen once per cluster guards that work in the store (a claim
under a lease, an advisory lock, an idempotent write). Usage:

```rust
ServerBuilder::for_only_scope(config, storage)
    .await?
    .with_job(JobSpec::every("task-sources", Duration::from_secs(60), job).on_workers())
```

`Placement::OncePerCluster` stays refused by `build()`; a once-per-cluster job that rides on
the leader lease is a later change.

## Not in scope

- A once-per-cluster job placement.
- Autoscaling on anything but CPU.
- Splitting SQLite across machines (it stays one file on one volume).
