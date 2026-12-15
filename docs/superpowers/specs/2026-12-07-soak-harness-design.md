# Load and soak harness: design

Axle task `axl-215be89c`, approved option A: the harness and the docs. Declaring a minimum
supported Rust version and adding the OpenSSF Scorecard are separate subtasks.

## Goal

Say, with measured numbers, how many agents one Axle server carries on SQLite and on
Postgres, what breaks first, and what to tune; and give contributors a repeatable way to
measure it again after a change.

## Shape

`examples/soak.rs`, run with `cargo run --release --example soak -- [flags]`. It does not ship
in `axl`; CI only compiles it (`--all-targets`). It uses dependencies already in the tree:
the rmcp Streamable HTTP client, reqwest, tokio, sqlx (for the Postgres admin connection),
clap, and `axle::bridge::sse::SseParser`. Percentiles are computed from sorted samples, with
no histogram crate.

## Safety and cleanup

- **Its own server only.** Each step starts a throwaway `axl serve` built from this tree
  (`target/<profile>/axl` next to the example, or `--axl-bin`) on a free loopback port. It
  never takes a server URL. It refuses to bind port 7420 and refuses a non-loopback
  `--pg-url`.
  (Update 2026-12-15: a separate remote mode, `--target-url`, now drives an existing staging
  server under a guard; see [Soak remote mode](2026-12-15-soak-remote-mode-design.md). Local
  mode is unchanged.)
- **Its own data only.** SQLite: a file in a new temp directory. Postgres: a new
  `axl_soak_<random>` database on the given server, created with the admin URL and dropped
  (`WITH (FORCE)`) when the step ends. The token comes from `axl token create` run against
  that database. `HOME` points at the temp directory for both processes, so nothing reads or
  writes `~/.axl`. The token is never printed.
- **The server always dies.** It is killed when the step ends, on Ctrl-C or SIGTERM (the
  run future is dropped, then the pid is killed and a pending Postgres database dropped), on
  a panic (a panic hook kills the recorded pid), and if the harness itself is killed outright
  (a small watchdog shell process kills the server once the harness pid is gone; it exits on
  its own as soon as the server does, so it never signals a reused pid for long).
- **Bounded load generator.** It runs on a tokio runtime with half the cores, at most 4
  worker threads (`--workers`), and raises its own open-file limit.

## Workload model

N simulated agents, `--agents-per-project` (10) to a project, one host each, one shared
token. The server's per-token rate limit is lifted (`AXL_RATE_LIMIT_*`), since one token
stands in for every machine.

Each agent:

1. Registers like a bridge (`POST /v1/register`), then heartbeats every 30 s
   (`POST /v1/heartbeat`, wake channel `claude-socket`, turn state idle or busy) and every
   5 minutes reports a low rate-limit reading (`POST /v1/limits`), so autonomy's
   subscription gate can wake it.
2. Holds an MCP Streamable HTTP session on `/mcp` with `X-Axl-Host/Harness/Project/Session`
   and a `/v1/events?session=…` stream.
3. Loops with jitter (`--think-ms`, 2 s mean, ±50% between calls): `whoami`, `fetch_inbox`,
   `ack_messages` (when there is mail), `send_message` to a random peer agent, `task_create`
   → `task_claim` → `task_renew` → `task_complete`, and with 30% probability, when
   `fetch_inbox` lists available tasks, `task_claim next` and the same lifecycle.
4. On a `WakeRequested` frame for its session: `POST /v1/wake/result` (`sent`),
   `POST /v1/turn` busy, `task_claim` the task (losing the race is an expected refusal),
   renew and complete it when won, `POST /v1/turn` idle.
5. On an `AutonomyWakeRequested` frame: first `POST /v1/wake/validate` with the wake id, as
   the bridge does, and drop the wake unless the answer is `valid: true` (fail closed); then
   the same as 4.

Background load:

- **New-task fan-out bursts:** every `--burst-every-secs` (30) one random agent creates
  `--burst-size` (5) tasks and leaves them open, with `work.wake_on_new_task` on.
- **Autonomy:** `work.autonomy = pickup` and `work.autonomy_idle_minutes = 5`, set at the
  owner scope through the web UI's settings form (`GET /ui/settings` for the cookie and CSRF
  token, `POST /ui/settings/set`) and read back through `GET /v1/settings`. Each step saves
  `GET /v1/autonomy` at its end.

A step connects every agent first (32 at a time); setup is not measured. The event streams
open two seconds before the loops start.

## Measurement boundaries

- **Latency** is per call, from just before the request to its answer, for every MCP tool
  and every `/v1` POST, grouped by operation. Each call has a 30 s timeout.
- **Outcomes:** ok; refused (an answer a correct client expects in a race: `already owned`,
  `the task is done`, `not the owner`, `lease lost`, `no open task`, a 404 wake result, a
  `valid: false` wake validation); error (anything else, including transport failures and
  unexpected tool errors); timeout. Up to five distinct samples per operation are kept.
- **The window** starts after setup and lasts `--step-secs` (or `--soak-secs`). At its end
  the harness stops generating work: no new call starts. The calls in flight finish or time
  out, bounded by the call timeout plus 5 s, and are counted; the event streams stay open
  meanwhile. Only then are the streams and the sleeping loops aborted. `drain_s` and
  `undrained_calls` record it.
- **A per-minute timeline** (calls, p50, p95, errors plus timeouts) shows whether a server
  degrades within the window.
- **Event lag:** from just before `send_message` to the recipient's `MessageCreated` frame
  with that message id.
- **Wake lag:** from just before `task_create` to a `WakeRequested` frame naming that task.
  A frame that arrives before the create call returns is held and settled against the
  call's start time once it returns. Each wake is classified against the receiving agent's
  own history at the task's creation time: **sent at once** when that agent had no wake in
  the 61 s before, fewer than 30 in the hour, and was not busy (handling a wake, plus a 6 s
  settle); otherwise **held**, since the router's per-session caps or a busy turn deferred
  it by design. Only the first class counts toward the target; the second is reported apart.
  Autonomy wakes are not timed (their delay is the idle time, on purpose); they are counted
  by trigger.
- **Server resources** every 5 s: RSS (`ps -o rss=`), open files and sockets
  (`lsof -nP -p <pid>`), and on Postgres the step database's connections in
  `pg_stat_activity`.
- **Server log:** after the step, lines with `database is locked`, `SQLITE_BUSY`,
  `database is busy`, `internal error` and `pool timed out` are counted.

## Target and RSS rule

A step meets the target when:

- the p95 over every call is under 200 ms;
- there are no errors and no timeouts, and the server log has no busy, locked, internal or
  pool-timeout lines;
- the new-task wake lag p95 (sent at once) is under 2 s, with at least one wake measured;
- RSS grows under 5% over the window, judged only for windows of at least 10 minutes
  (`--rss-judge-secs`), from a least-squares line over the samples after the warm-up (the
  first quarter of the window, at least 30 s). A fresh server's caches fill for minutes, so
  a two-minute step cannot tell growth from warm-up.

## Ladder and soak

`--ladder 10,50,100,250,500 --step-secs 120` runs each N on a fresh server; `--soak-secs`
then soaks at the highest N that met the target (or at `--agents`). Output per step:
`<label>.json`, `<label>.md`, `<label>-server.log`; per run: `summary.json` (with the
machine: CPU, cores, memory) and `summary.md`.

## Results

Measured on an Apple M4 (10 cores, 24 GB), Postgres 16 in a local Docker VM; the full
tables are in [Supported scale](../../configuration.md#supported-scale).

- Fresh servers meet the target up to **150 agents on SQLite** and **50 on Postgres**.
- **The wake router breaks first.** One server-wide lock serialises every wake decision,
  and a new task's fan-out reads every session under it. Past the knee, `task_create`,
  `send_message`, heartbeats, turn reports and wake results queue behind it while calls that
  do not route stay fast. Throughput tops out near 150 calls/s on SQLite and 50 on Postgres.
- **It slows down as history grows.** At 100 agents on SQLite, p95 climbed from 22 ms to
  810 ms over 15 minutes at constant traffic; at 150 agents for an hour, throughput fell from
  101 to 42 calls/s with 9,920 timeouts. The per-session cap checks count `wake_attempts`
  rows with optional `? IS NULL OR column = ?` filters, which SQLite plans as a full scan,
  under the router lock. Memory does not leak and file descriptors stay flat.

## Follow-ups

- `axl-a24e73c4` (high): make the wake-cap counts index-friendly, so a wake decision does not
  scan the whole wake log.
- `axl-c5a472a0`: make the router cheaper: read only the live sessions of the task's
  projects, and narrow the server-wide lock.

After either lands, re-run the ladder and the soak and update Supported scale.
