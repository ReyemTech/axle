# Load and soak harness Implementation Plan

> **For agentic workers:** implement this plan in the task worktree and follow the approved Axle plan.

**Goal:** Measure how many agents one Axle server carries per backend, document it as
"Supported scale", and leave a harness contributors can re-run.

**Architecture:** One example binary (`examples/soak.rs`) that starts its own throwaway
`axl serve` per step, drives N simulated agents over `/mcp`, `/v1` and `/v1/events`, samples
the server process, and writes JSON and Markdown.

**Tech Stack:** Rust, tokio, rmcp (Streamable HTTP client), reqwest, sqlx (Postgres admin
connection), clap.

**Spec:** [`docs/superpowers/specs/2026-12-07-soak-harness-design.md`](../specs/2026-12-07-soak-harness-design.md);
Axle task `axl-215be89c`, approved option A (harness and docs; the MSRV declaration and the
OpenSSF Scorecard are separate subtasks).

## Global Constraints

- Never touch a real server: only a server the harness started, on a free loopback port,
  never 7420; only a loopback Postgres, in a database it created and drops.
- The harness kills its server on step end, Ctrl-C, SIGTERM, panic, and (watchdog) when it is
  killed itself.
- The load generator uses at most half the cores.
- Dev-only: nothing new in `axl`, no new dependencies.
- `cargo fmt --check` and `cargo clippy --all-targets --features pg-tests -- -D warnings`
  pass; examples count.

## Steps

1. **Server lifecycle.** Build or find `target/<profile>/axl`; temp `HOME`; SQLite temp file
   or a new Postgres database; `axl token create`; `axl serve` with `AXL_BIND`,
   `AXL_UI_AUTH=none` and the rate limit lifted; wait for `/readyz`; watchdog; stop and drop.
2. **Settings.** `work.wake_on_new_task = true`, `work.autonomy = pickup`,
   `work.autonomy_idle_minutes = 5` through the web UI form, read back from `/v1/settings`.
3. **Agents.** Register, heartbeat, limit readings, MCP session with identity headers, event
   stream; the jittered call loop and the task lifecycle.
4. **Wakes.** `WakeRequested`: report, busy, claim, renew, complete, idle.
   `AutonomyWakeRequested`: validate with `/v1/wake/validate` first, fail closed, then the
   same.
5. **Background load.** New-task bursts.
6. **Measurements.** Per-operation latency and outcomes, per-minute timeline, wake and event
   lag (with the at-once/held classification), RSS, fds, sockets, Postgres connections, the
   server log's busy, locked, internal and pool-timeout lines.
7. **End of step.** Stop starting calls, drain the calls in flight (bounded by the call
   timeout plus 5 s) with the streams still open, then abort; summarise.
8. **Output and modes.** Per-step JSON and Markdown, summary; `--ladder`, `--soak-secs`,
   `--agents`, the target flags, `--rss-judge-secs`.
9. **Run it.** Smoke `--ladder 5,20 --step-secs 30` on both backends; the ladder
   `10,50,100,250,500` at 120 s on both; knee probes; a 1-hour soak on SQLite at the highest
   passing N, and a 15-minute soak below it.
10. **Docs.** "Supported scale" in `docs/configuration.md` (numbers per backend, machine,
    what breaks first, knobs), linked from `docs/deploy/`; "Load and soak test" in
    `CONTRIBUTING.md`.

## Follow-ups filed

- `axl-a24e73c4` (high): index-friendly wake-cap counts.
- `axl-c5a472a0`: the router lock and the all-sessions scan.
