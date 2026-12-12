# Bridge re-exec: the bridge switches to a newly installed `axl` in place

Status: approved (owner, plan A). Written after the fact from what PR #305 ships, as
AGENTS.md asks for a change this size; [the plan](../plans/2026-12-11-bridge-reexec.md)
lists the steps as built. User docs: [cli.md](../../cli.md#the-bridge-switches-to-a-new-axl-in-place),
[http-api.md](../../http-api.md) (`/v1/events`).

## Intent

A harness spawns `axl bridge` once per session and keeps its stdin and stdout as the MCP
channel. An `axl upgrade` (Homebrew, the installer) replaced the file but left every running
session on the old binary until the human restarted the harness, so a fix or a new tool
reached nobody until then. The bridge should move itself onto the new binary without the
harness noticing: same process, same pipes, same MCP session, same Axle session, no lost
request and no lost or doubled wake.

## Approach (plan A)

The bridge watches the file it was started from and, once a different version is installed
there, replaces itself with `execv`. The pid, stdin and stdout survive an exec, so the
harness keeps its MCP session. Everything else the new process cannot learn again is handed
over in a private resume file. Rejected alternatives: a long-lived bridge daemon the harness
talks to through a thin shim (a second process per session and a new IPC layer to keep
alive), and asking the harness to reconnect (no harness supports it).

`src/bridge/reexec.rs` holds all of it; `src/bridge/mod.rs` starts it (`run`, `serve_stdio`,
`watch_setup`), `src/bridge/wake.rs` gates the wake listeners, and `src/http/v1.rs` serves the
replay.

## Detecting a new binary

- The launch path is `argv[0]`, looked up in `PATH` the way the harness did (for Homebrew a
  symlink into the versioned `Cellar`), else `current_exe`.
- Every `POLL` (60 s, `AXL_BRIDGE_REEXEC_POLL_MS`) it compares the real path, inode and mtime
  with what it saw at start (`examine`).
- A changed file counts only once it is `MIN_AGE` (3 s, `AXL_BRIDGE_REEXEC_MIN_AGE_MS`) old
  and its `--version` answers within `VERSION_TIMEOUT` (2 s) with a version other than the
  running one. Anything else is an install in progress, looked at again next poll; the same
  version just becomes the new baseline.
- At most one switch per `COOLDOWN` (10 min). `AXL_BRIDGE_AUTO_REEXEC=off` turns the watcher
  off. A bridge that never enrolled a session (a one-shot `codex exec`, `AXL_SESSION=off`)
  does not watch at all.

## The handover protocol

### When a switch is allowed

The switch happens only at a safe point, and nothing may start between the last look and the
exec:

1. **Pause stdin.** The bridge reads stdin through its own transport (`StdioTransport`), so
   pausing it holds new requests in the pipe.
2. **Wait idle** (`wait_idle`, up to `HOLD` = 10 s): no MCP request in flight, no reply being
   written (`Shared::idle`) and no admitted wake or reset being delivered (`Busy::idle`).
3. **Gate new work** (`Busy::begin_switch`, refused while anything is counted): from now on a
   wake or reset taken off a stream is deferred (`Busy::admit` returns `None` and keeps it in
   `deferred`), never started.
4. **Stop the listeners** (`wait_readers`, up to 2 s): each wake listener's read loop is a
   `biased` select whose first branch is `switch_started`, so it stops taking events, and
   one that opened after the count takes nothing either.
5. **Look once more**: `Shared::idle` and `Busy::idle` again. Busy at any step: end the
   switch, let the held requests and deferred work through, try again next poll.

`BusyGuard` is the counter behind `Busy::idle`. Every admitted wake or reset holds one from
the moment it is queued until its result is reported. A late wake cancellation whose
delivery had already settled starts an external cleanup (OpenCode's DELETE of a queued
prompt) after its id has left the book; that cleanup holds a `BusyGuard` too
(`Busy::hold`), so an exec never cuts it off.

### What the resume file carries

`<axl home>/sessions/<pid>.resume.json`, mode 0600, `format` 1, read once and deleted by the
new process (`Start::detect`); a file for another pid or format is refused:

- the client's `initialize` params and the negotiated protocol version;
- the Axle session id and the identity the bridge sends (host, harness, project, folder,
  server URL, server, scope);
- OpenCode's mapped chat sessions with how long ago each was last active, so an idle chat
  stays idle (no heartbeats, no wake worker);
- stdin read but not yet a whole line (base64);
- the deferred wakes and resets (step 3);
- when the listeners stopped, and the wake and reset ids recently taken (`seen`, kept
  `SEEN_KEEP` = 11 min), so a replay never delivers one twice;
- each session's **`WakeBook`**: the delivered wakes whose cancel would still need the
  adapter's cleanup (`settled_cleanup`), the cancels that arrived before their wake
  (`cancelled`), and the session's last stream position (`cursor`, see below).

### stdio and MCP session continuity

- `execv` keeps the pid and the pipes. The new process answers the replayed `initialize` to
  itself (the client will not send it again), keeps the protocol version, and sends
  `notifications/tools/list_changed` so the client lists the tools of the new version.
- It continues as the same Axle session: the presence loop heartbeats before it registers
  (`Config::resumed`), it does not register a new session.
- An unusable resume file still resumes the pipe (`ResumedBlind`): a default `initialize` and
  a new Axle session, so the harness keeps working.

## Compatibility decisions

- **The session goes in the `X-Axl-Session` header, never in a URL.** `/v1/events` reads
  `?session=` or the header; the bridge and `axl watch` send only the header (a CodeQL
  cleartext-transmission alert on the URL form). A `?session=` fallback for old servers was
  built and then removed: the owner rejected shipping it behind a dismissed High CodeQL
  alert.
- **Old servers.** A server older than the header answers `400 missing field `session``
  (axum's `Query<SessionQuery>` rejection; pinned by
  `an_old_servers_missing_session_rejection_is_recognised`). The bridge logs one warning per
  process ("upgrade the server to the same version (or later) to get wake-ups") and stops
  subscribing for the rest of the process, without a fail-and-retry loop; tools and the
  switch keep working. `axl watch` exits with the same error. Any other 400 behaves as
  before. Upgrade the server before the agents.

## Event replay across the switch

Between the old process's listener stopping and the new one subscribing, the server may
publish wakes, cancels or resets that neither sees. `/v1/events` subscribes only to future
broadcasts, so the gap is replayed from the outbox.

- **Positions on the server's clock.** Every stream sends `event: Cursor {"at": <Unix ms>}`:
  once when it opens (after any replay) and every `CURSOR_EVERY` (30 s). A position is issued
  only when no publish is under way (`EventBus::settled`: a publish is counted from before
  its time is read until its broadcast) and nothing broadcast waits to be sent, so every
  event stamped before `at` has been sent ahead of it. The bridge keeps each session's last
  one and carries it across the exec in the `WakeBook`.
- **`replay_from=<at>`.** The new process asks from that position. The server replays this
  session's `WakeRequested`, `AutonomyWakeRequested`, `WakeCancelled` and `ResetRequested`
  rows created at or after `at - CURSOR_SLACK` (2 s, the time between an event's stamp and
  its broadcast inside the server; never a client's latency, so a slow request does not
  move the bound). Rows are read and sent one page (500) at a time, however many, then
  `ReplayDone`, then the stream's new position, then live events, skipping a live wake or
  reset whose id was just replayed. A store error mid-replay ends the response without
  `ReplayDone`, so the client asks again.
- **No position yet** (no stream ever reached one): `replay_ms` = the time since the
  listeners stopped plus `REPLAY_SLACK` (60 s), at most 10 minutes.
- **Once per stop.** A session's replay request is cleared only by `ReplayDone` or
  `ReplayGone`; a stream that drops before either asks again, and `seen` skips what it
  already took.

## Failure recovery

- **Exec fails.** The old process ends the switch (`end_switch`), unpauses stdin, delivers the
  deferred work itself, logs once and never retries that file (it becomes the baseline).
- **Resume file unusable.** Served blind (above); the old session ages out on the server.
- **Replay gone.** A `replay_from` older than `AXL_OUTBOX_RETENTION_DAYS` gets `ReplayGone`
  instead of a partial replay. The bridge marks the replay done and logs that the gap's
  wake-ups are lost; durable state is what is left (unread mail waits in the inbox for the
  next turn, tasks are unchanged). It does not yet re-read durable state itself: see
  axl-7d2e6c8f.

## Known gaps and follow-ups

- **axl-7d2e6c8f, durable reconcile after resume.** The replay is a fast path over hints.
  After a resume, the bridge should re-read durable state once (a lease-free
  `POST /v1/wake/pending` over `WakeService::receiver_pending`) and act on mail the replay
  missed. Task, autonomy and handoff-reset wakes have no durable source yet.
- **axl-86a14939, the remaining `?session=` URLs.** `src/client/api.rs` (`/v1/session`) and
  the hook (`project`, `session`, `inbox/summary`, `leases`) still name the session in the
  query; their endpoints read only the query, so moving them needs server support first.
- **axl-e7238521.** Filed during the #305 review rounds; see the task.
