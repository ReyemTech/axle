# Harness adapters — design

Status: draft for owner review (2026-11-30). This is step 0 of the approved harness plan
(parent task axl-c64d06db, this task axl-aacd05e3). It is docs only.

It builds on [`2026-11-28-wake-up-design.md`](2026-11-28-wake-up-design.md), which covers
triggers, the router, reservations and guards, and on the research report
[`2026-11-30-harness-adapters-research.md`](2026-11-30-harness-adapters-research.md), which
covers how Concord reaches each harness. Concord is MIT licensed. Axle reimplements its
approaches and copies no code.

## Why

Axle can wake one harness today: Claude Code, through its inbox socket. Codex and OpenCode
are installed but report `wake: none`, and the other 18 harnesses in the research are not
installed at all.

Each harness reaches an idle session differently:
- an app-server RPC;
- an embedded server behind a launcher;
- an HTTP API;
- a monitor process the agent starts;
- a gateway call;
- or no wake at all.

The current `WakeAdapter` (`src/bridge/wake.rs:45-57`) fits only the first and simplest
case: one stateless `poke(text)` from inside the bridge.

Success:
- Each harness in the plan has an installer.
- It has an identity source that keeps separate chats separate.
- Mail reaches a busy turn wherever the harness has a hook or controller for it.
- An idle session wakes wherever the harness offers a mechanism Axle has verified.
- In every other case, Axle falls back to pull at the next turn and says so in `axl status`.

## Goals

1. One adapter contract that hosts every pattern in the research:
   - an app-server controller;
   - a launcher with a remote TUI or embedded server;
   - a push-prompt API;
   - an agent-run monitor;
   - a gateway RPC;
   - hook-only pull.
2. Steer a busy turn and start an idle one, with a busy probe the adapter owns where it can.
3. Receipt ids and read evidence, so a wake can move from `sent` to `read` without guessing
   from timing.
4. Correct identity for harnesses that run one MCP process for many sessions.
5. Version-gated and fail-closed: an unknown version or a failed probe means `wake: none`
   and pull, never a guess.
6. One installer shape and one file per harness, so parallel PRs touch different files.

## Non-goals

- Approving tool calls, changing permission modes, or answering a harness's own prompts.
- Headless runs. That is phase 2 of the wake-up design, and it is not changed here.
- Windows. Each step records what it would need.
- Copying Concord code, depending on Concord, or reading Concord's state.

## The generalised adapter

### Shape

The adapter is split in two:
- a **factory** that is checked once per bridge start;
- a **session**: one long-lived connection, which lasts as long as the harness session does.

```rust
// src/bridge/wake.rs
#[async_trait]
pub trait WakeAdapter: Send + Sync {
    fn channel(&self) -> WakeChannel;
    /// Version gate, computed once (see "Version gating").
    fn gate(&self) -> &Gate;
    /// Opens the long-lived connection. `Err` means no wake channel this round.
    async fn open(&self, sink: AdapterSink) -> Result<Box<dyn WakeSession>, OpenError>;
}

#[async_trait]
pub trait WakeSession: Send + Sync {
    /// The harness's own view of the turn. `Unknown` when the adapter has no controller.
    async fn probe(&self) -> TurnProbe;
    /// Start a turn in an idle session.
    async fn start(&self, delivery: &Delivery) -> Outcome;
    /// Add input to the running turn `turn`. Adapters without steering return `Held`.
    async fn steer(&self, delivery: &Delivery, turn: &TurnRef) -> Outcome;
    /// Resolves when the harness side is gone (TUI exited, socket closed, lease lost).
    async fn closed(&self);
    async fn close(self: Box<Self>);
}

pub enum TurnProbe { Busy(TurnRef), Idle, Unknown }
pub struct TurnRef(pub String);                       // e.g. Codex turn id
pub struct Delivery { pub attempt: WakeAttemptId, pub text: String, pub task: Option<TaskId> }
pub enum Outcome {
    Accepted { receipt: Option<String> },             // reported to the server as `sent`
    Held(String), Refused(String), Failed(String),
}
pub enum AdapterEvent {
    Turn { state: TurnState, exact: bool },
    Read { attempt: WakeAttemptId, evidence: ReadEvidence },
    Closed(String),
}
pub enum ReadEvidence { ModelOutput, TurnCompleted, PromptContainsId, TranscriptEntry }
pub type AdapterSink = tokio::sync::mpsc::Sender<AdapterEvent>;
```

`PokeOutcome` becomes `Outcome`. Its wire names (`sent`, `held`, `refused`, `failed`) stay
the same, so `POST /v1/wake/result` keeps its shape and only gains the optional `receipt`
field. `NoneAdapter` keeps returning `Failed("no wake channel")`.

### Lifecycle

`wake_loop` (`src/bridge/wake.rs:97-133`) becomes:

1. **Gate.** If `gate()` is not `Supported`, report `wake: none`, log why once, and stop.
   Hooks keep busy delivery.
2. **Open.** Call `open(sink)`. On `Err`, report `none`, wait one heartbeat interval, then
   retry. Retries back off up to 5 minutes and never exit the bridge.
3. **Serve.** With a session open, run three things concurrently:
   - read the `/v1/events` stream for `WakeRequested`;
   - read `AdapterEvent`s from the sink;
   - await `closed()`.

   Each heartbeat carries `wake_channel`, plus `turn_state` from the latest exact
   `AdapterEvent::Turn` when there is one. An exact adapter state beats the hook-written
   `<pid>.turn` file. A hook state is used only when the adapter reports `Unknown`.
4. **Close.** When `closed()` resolves or the stream fails, `close()` the session, report
   `none`, and go back to step 2. When the bridge exits, close the session.

A panic in any arm is caught as it is today (`catch_unwind`) and never ends the loop. The
Claude socket adapter's session is trivial: `open` checks that the socket accepts
connections, `start` is today's `poke`, `probe` returns `Unknown`, and `closed` resolves
when a periodic `check` fails.

### Steer and start

`handle()` picks the mode from `probe()`:
- `Idle` → `start`.
- `Busy(turn)` → `steer` when the server allows it for this wake, otherwise `Held("busy")`.
- `Unknown` → `start`. This is today's behaviour: the session's own harness queues it, and
  the router only reserves sessions the hooks reported idle.

**Decision (owner, 2026-11-30): who may steer a busy turn.** A wake may steer only when
its trigger is one of these:
- mail from the human (an inbox reply, a post in the task thread, a Needs-you action);
- a review or CI wake on a task that session owns (a PR review, a check result).

Peer mail never steers. Neither do peer posts in an owned thread, child-closed notes, or
routed new work. They are held until the turn ends and then delivered as today. Routing new
work never steers in any case, because a free session must be idle (wake-up design, "When
a session is free").

The server sets `steer_ok: bool` on `WakeRequested` from the trigger, and the bridge never
decides it. This keeps the wake-up design's non-goal: steering adds input to a turn and
does not interrupt it.

A steer that loses a race (Codex rejects a stale `expectedTurnId`) falls back to `start`
once, then reports what happened.

### Receipt ids and read evidence

- **Correlation.** `WakeRequested` gains `attempt` (the `wake_attempts` row id). The adapter
  passes it as the harness's client message id where one exists: Codex
  `clientUserMessageId`, the Copilot prompt id. The wake text also ends with
  `[axl wake id=<attempt>]`, so transcript and prompt evidence can find it.
- **Receipt.** `Outcome::Accepted { receipt }` carries the harness's id for what it took:
  the Codex turn id, the Copilot `messageId`, the OpenCode prompt id, the OpenClaw `runId`.
  It is stored as the `detail` of the `sent` row. `outcome` is unchecked text
  (`migrations/sqlite/0010_wake_up.sql:128-143`), so no migration is needed.
- **Read.** Read means the model took the wake as input, and only evidence counts:
  - *Codex.* The adapter follows `item/started`. A `userMessage` item whose `clientId` is
    ours, followed by a model item in the same turn or by `turn/completed` with
    `status: completed`, is read. An interrupted or failed turn proves nothing either way.
  - *Claude Code and other hook harnesses.* `axl hook user-prompt-submit` finds
    `id=<attempt>` in the prompt. A Stop or PostToolUse transcript shows the wake line
    followed by an assistant entry. Only the last 4 MB of the transcript is read.
  - There is no timing fallback. A wake without evidence stays `sent`.
- **Reporting.** The bridge sends `POST /v1/wake/result { outcome: "read", detail:
  "<evidence>" }` as one more append-only row. The UI shows "woken · read" next to "woken".
  The caps keep counting `sent` rows only.

### `wake.json`: one file, a union of channels

`~/.axl/sessions/<harness-pid>.wake.json` (0600, directory 0700) becomes:

```json
{ "session_id": "<axle session>",
  "channels": [
    { "kind": "claude-socket", "socket": "/…", "token": "…" },
    { "kind": "codex-app-server", "thread_id": "…", "via": { "proxy": {} } },
    { "kind": "codex-app-server", "thread_id": "…", "via": { "url": "ws://127.0.0.1:…" } },
    { "kind": "copilot-ui", "address": "127.0.0.1:…", "session_id": "…" },
    { "kind": "opencode-api", "server": null, "session_id": "ses_…" } ] }
```

```rust
// src/bridge/session_file.rs
pub struct WakeFile { pub session_id: SessionId, pub channels: Vec<ChannelRecord> }
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ChannelRecord { ClaudeSocket{..}, CodexAppServer{..}, CopilotUi{..}, OpencodeApi{..} }
```

- **Who writes it.** `axl hook session-start` writes it, adding to the file and never
  dropping a channel another hook wrote. It replaces the file atomically (temp file and
  rename, as `write_wake` does now).
- **Old files.** A file in today's shape (`socket`, `token` and no `channels`) reads as one
  `claude-socket` record, so an upgrade needs no rewrite.
- **Order.** The bridge uses the first record its gate supports.
- **Session check.** A record is accepted only when the file's `session_id` is the
  bridge's, as today.
- **Secrets.** Tokens never leave the file. `Debug` redacts them.

Monitor and gateway channels need no record. They are reached through the receiver lease.

### Receiver lease (monitor adapters)

For Gemini, Cursor, Grok, Antigravity and the Claude SDK fallback, the harness itself runs
`axl watch`. That is the agent's background command or an `asyncRewake` hook. The bridge
cannot poke it.

- **Claiming the lease.** `axl watch [--once]` claims
  `POST /v1/receiver { session, receiver_id, ttl_s: 30 }`. The write is guarded: it
  succeeds only when no other receiver holds an unexpired lease for the session, or the
  holder is this `receiver_id`. A newer watcher of the same harness kind may take over
  with `replace: true` (an `asyncRewake` re-arm). The old watcher sees the takeover on its
  next renewal and exits 0 without printing.
- **Serving.** While it holds the lease, `axl watch`:
  - reads `/v1/events?session=…`;
  - on `WakeRequested` prints the framed wake, reports `sent`, and exits 0 in `--once`
    mode (exit 2 for `--rewake`);
  - renews every 10 s;
  - exits when its parent harness pid is gone.
- **How the server sees it.** `WakeChannel::Monitor` counts as live when the lease is
  unexpired. The bridge's heartbeat does not decide it. The router treats a monitor
  session like any wakeable one.
- **Store.** Step 1a keeps the lease in memory on the server: a map from session to
  `(receiver_id, until)` behind the same guarded check. That is safe because the server
  runs as a single replica. A restart drops every lease, and live watchers re-claim on
  their next renewal within 10 s. Step 1b moves the lease to `sessions.receiver_id` and
  `sessions.receiver_until` (below). Since it landed, `StoreLeases`
  (`src/service/receiver.rs`) holds the lease, and it survives a restart.
  The watcher is `src/cli/watch.rs` with its client `src/bridge/receiver.rs`; while a
  lease is live, `/v1/heartbeat` records a bridge's `none` as `monitor`
  (see [`axl watch`](../../cli.md#axl-watch)).

### Per-request identity

The rule "one bridge is one session" breaks where one MCP process serves many chats.
OpenCode's shared service is the known case; Hermes, OpenClaw and DeepSeek are others.

- **The bridge proxies stdio JSON-RPC, so it can see every request.** With a
  `SessionSource::RequestMeta(key)` configured for the harness
  (`_meta["ai.opencode/sessionID"]` for OpenCode), the bridge maps each native id to its
  own Axle `SessionId`:
  - The first request with a new native id registers a session.
  - The mapping is kept in `~/.axl/sessions/<pid>.natives.json` (0600).
  - That session's id goes in `X-Axl-Session` on the request.
- **Native ids are hashed** (SHA-256, first 16 hex) before they go anywhere but that file.
- **No metadata.** A request without the key uses the process session, which is today's
  behaviour.
- **Heartbeats and wake loops.** The bridge heartbeats every mapped session and runs one
  wake loop per mapped session. A session not seen for 10 minutes stops heartbeating, and
  its lease rules apply.
- **No per-request id: pull only (decision, owner, 2026-11-30).** This covers harnesses
  that run one MCP process for every chat and give no per-request id: today Hermes,
  OpenClaw and DeepSeek.
  - They are never merged into one Axle session.
  - The bridge registers the process with `pull_only: true`. The router never reserves or
    wakes it, no hook claims to speak for one of its chats, and mail is read with
    `fetch_inbox` inside a turn.
  - `axl status` shows the harness as **pull only**, with the note "revisit if <harness>
    adds a per-request session id".
  - The support catalog records the condition, so the row changes once a harness release
    adds such an id.
- **Identity stays out of tool arguments.** Nothing here makes identity a tool argument.
  The model never passes an id.

### Version gating (fail closed)

```rust
pub enum Gate {
    Supported { version: Version },
    Unsupported { found: Option<Version>, minimum: Version },
    ProbeFailed(String),
}
```

- **Computing it.** Each adapter computes its gate once per bridge start:
  - run `<bin> --version` with a 2 s timeout;
  - check any harness-specific probe (for Codex, `codex app-server daemon version`);
  - compare against `minimum` in the support catalog.
- **Anything but `Supported` means `wake: none`** with the reason in `axl status`. Hooks
  still deliver mail while the session is busy.
- **At runtime.** Inside a session, an RPC answered with "method not found" or a schema
  error closes the channel for that session and reports `ProbeFailed`. Axle does not retry
  on a protocol it has not verified.
- **Newer versions.** A version above the newest one recorded in the PR as verified is
  still `Supported`. `axl status` marks it "newer than verified". Concord's practice is a
  minimum gate only, and Axle matches it.

### Support catalog and `axl status`

There is one static table, `src/install/support.rs`, which Concord keeps in
`harness-config.ts`. It is the only place that says what a harness can do:

```rust
pub struct HarnessSupport {
    pub harness: Harness, pub binary: &'static str, pub minimum: Version,
    pub identity: IdentitySource,        // HookPayload | Env(&str) | RequestMeta(&str) | Process
    pub busy: BusyDelivery,              // Hooks(&[Event]) | Controller | None
    pub idle: IdleWake,                  // Socket | AppServer | EmbeddedServer | Api | Monitor | Gateway | None
    pub channel: WakeChannel,
    /// Set for shared-process harnesses with no per-request id: shown as "pull only" plus this note.
    pub pull_only: Option<&'static str>,
}
pub const SUPPORT: &[HarnessSupport];
```

`axl status` gains a **Harnesses** section, one row per catalog entry:

```text
harness      installed  version (min)        identity      busy        idle wake        now
claude-code  yes        2.1.329 (2.1.224)    hook          hooks       socket           1 live, claude-socket
codex        yes        0.172.0 (0.147.0)    hook payload  controller  app-server       1 live, codex-app-server
opencode     yes        2.3.2 (2.0.0)        request meta  none        api (launcher)   2 live, none
gemini       no         —                    —             —           —                —
hermes       yes        0.22.5 (0.22.5)      pull only     none        none             pull only: revisit if Hermes adds a per-request session id
```

Every value is text; no glyph carries meaning alone (PRODUCT.md). `--json` gives the same
rows. `docs/cli.md` documents the columns.

### Store changes (step 1b, queued) — decision, owner, 2026-11-30

Step 1 is split in two.

- **Step 1a** is the Codex adapter, and it merges first with no store change.
  `codex-app-server` is already allowed by the existing `wake_channel` CHECK
  (`migrations/sqlite/0010_wake_up.sql:95-96`), and the receiver lease is in memory.
- **Step 1b** is its own store PR, queued behind scoped storage. It has one migration,
  `<stamp>_harness_channels.sql`, for SQLite and Postgres:
  - widen `sessions.wake_channel`'s CHECK to the full planned list: `none`,
    `claude-socket`, `claude-monitor`, `codex-app-server`, `opencode-api`, `copilot-ui`,
    `monitor`, `gateway`;
  - add `sessions.receiver_id` and `sessions.receiver_until`;
  - add the store methods `claim_receiver` and `renew_receiver`, following AGENTS.md, with
    `store_matrix!` tests. The in-memory lease is then removed.

The full channel list goes in at once, so no later step touches the store.

- **Steps that wait for 1b.** The existing CHECK already allows `opencode-api` and
  `claude-monitor`, so steps 3 (OpenCode) and 4 (Claude SDK) are not blocked. Two steps
  are: Copilot (5, `copilot-ui`) and the monitor family (6, `monitor`).
  - Either may still merge before 1b. Until 1b lands, its heartbeat reports `none` and it
    logs once that its channel will be stored after the store PR.

### Embedding hosts

`src/bridge/embedding.rs` holds `fn embedding_host(env) -> Option<EmbeddingHost>`:
- `CONDUCTOR_SESSION_ID` means `Conductor`;
- `T3CODE_*` means `T3`. This marker is unconfirmed, so step 1 records the variables T3
  actually sets.

A controller adapter, whether Codex or Copilot, refuses to `open` under a known embedding
host that owns the session's writer. It reports
`ProbeFailed("<host> owns this thread")`. Hooks keep delivering.

## Installer shape

Today each installer is a module with `plan_install(home, axl, manifest) -> Result<(Plan,
Vec<ManifestEntry>, Vec<String>), EditError>` and `plan_uninstall(home, manifest)`, picked
by a `match` on `Harness`. That stays. It becomes a trait so the CLI, status and tests treat
every harness the same way:

```rust
// src/install/mod.rs
pub trait Installer {
    fn harness(&self) -> Harness;
    fn detect(&self, home: &Path, path_env: Option<&OsStr>) -> Detection; // binary, version, config dir
    fn plan_install(&self, ctx: &InstallCtx) -> Result<InstallPlan, EditError>;
    fn plan_uninstall(&self, home: &Path, manifest: &Manifest) -> Result<Plan, EditError>;
    fn check(&self, home: &Path, manifest: &Manifest) -> InstallCheck; // for axl status / doctor
}
pub struct InstallCtx<'a> { home: &'a Path, axl: &'a Path, manifest: &'a Manifest, repo: Option<&'a Path>, opts: &'a InstallOpts }
pub struct InstallPlan { plan: Plan, entries: Vec<ManifestEntry>, notes: Vec<String> }
pub fn installers() -> Vec<Box<dyn Installer>>;
```

Every installer keeps the existing guarantees:
- edits on a CST (JSONC, `toml_edit`, YAML with comments kept where the format allows),
  with a timestamped backup per file;
- a manifest entry for everything written;
- adoption of hand-made `axle` entries;
- `NeedsManual` with the exact snippet when a file cannot be parsed;
- an uninstall that removes only what the manifest lists.

The pieces a harness can have: MCP entry, instructions block, hooks, plugin or extension
link, settings key, launcher shim. Each one is a helper in `src/install/parts.rs`, so a new
harness is mostly a list of paths.

**Per-harness files** (one PR touches its own files plus one line in each registry):

| Kind | File |
|---|---|
| Installer | `src/install/<harness>.rs` |
| Wake adapter | `src/bridge/adapters/<harness>.rs` (registered in `adapters/mod.rs::select_adapter`) |
| Hook output format | `src/hook/format/<harness>.rs` when its JSON differs from Claude/Codex |
| Support row | one entry in `src/install/support.rs` |
| Docs | `docs/harnesses/<harness>.md` |
| Tests | `tests/install_<harness>.rs` (golden files under `tests/fixtures/install/<harness>/`), `tests/adapter_<harness>.rs` (stub server or CLI) |

Shared code goes in first, in step 1 and in the shared part of step 6. A harness PR adds
files and registry lines but does not edit shared modules. If one has to, it says so in its
PR.

## The nine steps

The minimum versions come from Concord's catalog and are re-checked live in each step. The
risks are the ones the research found.

### 1. Codex: daemon-proxy adapter, plus the `axl codex` fallback (1a: M, 1b: S)

The step is split, by owner decision (see "Store changes").

- **Builds, 1a (merges first, no store change):**
  - the generalised trait, lifecycle, `Outcome`, the `wake.json` union, `Gate`, the
    support catalog and the `axl status` section;
  - the in-memory receiver lease and `POST /v1/receiver`;
  - `steer_ok` set from the trigger;
  - `src/bridge/adapters/codex.rs`;
  - the Codex installer check;
  - `axl codex [args]`;
  - the `axl hook session-start` record for Codex;
  - embedding-host detection.

  The Claude adapter moves onto the new trait with no change in behaviour.
- **Builds, 1b (a store PR, queued behind scoped storage):** the `harness_channels`
  migration, `claim_receiver` and `renew_receiver`, and the switch from the in-memory lease
  to the store.
- **Mechanism:**
  - **Main path, for plain `codex` and `codex resume`.** The SessionStart hook payload's
    `session_id` is the thread id, and the hook writes a `codex-app-server` record with
    `via: proxy`.
    - The bridge spawns `codex app-server proxy` and speaks JSON-RPC over WebSocket on its
      stdio (one message per text frame, no `jsonrpc` field).
    - It sends `initialize { clientInfo, capabilities: { experimentalApi: true } }`, then
      `initialized`, then `thread/resume { threadId }`.
    - It tracks `turn/started` and `turn/completed` to know the turn.
    - `start` sends `turn/start { threadId, input: [{type:"text", text}],
      clientUserMessageId }`. `steer` sends `turn/steer { …, expectedTurnId }`.
    - `item/started` gives read evidence.
  - **Daemon.** The owner's machine runs daemon 0.172.0, with its socket at
    `~/.codex/app-server-control/app-server-control.sock`.
    - `axl install` checks `codex app-server daemon version`.
    - It enables remote control (`codex app-server daemon enable-remote-control`) only
      after an explicit yes, or with `--codex-remote-control`, because that changes Codex's
      config.
    - Without remote control the gate is `ProbeFailed("remote control off")`.
  - **Fallback: `axl codex`.** It starts `codex app-server --listen <addr>` and
    `codex --remote <addr>`, passes `AXL_CODEX_APP_SERVER` in env, and the hook records
    `via: url`. The listen address is `unix://` under `~/.axl/run/` (0700) where Codex
    accepts it, and a loopback port otherwise. Only `-c/--config` flags are forwarded to
    the app-server; `--profile` stays on the TUI.
  - **Conductor.** The adapter refuses, because Conductor's app-server is the thread's only
    writer. T3 is detected and refused in the same way.
- **Minimum:** Codex 0.147.0 for `turn/steer` and `clientUserMessageId`. The proxy has
  existed since 0.125.0.
- **Risks:**
  - The app-server API is experimental.
  - `<harness-pid>` keying: under `--remote`, hooks and MCP children belong to the
    app-server, and under the daemon path they belong to the TUI. The live smoke test checks
    both.
  - A loopback `ws://` listener is unauthenticated, so prefer `unix://`.
  - A competing writer appears if detection misses an embedding host.
  - Codex must trust the hooks first, otherwise no thread id arrives.

### 2. OpenCode: per-request session identity (S)

- **Builds:**
  - `SessionSource::RequestMeta` in the bridge, with the `natives.json` map;
  - per-session heartbeats;
  - the OpenCode support row with identity `request meta`.
- **Mechanism.** Read `params._meta["ai.opencode/sessionID"]` from each MCP request and
  map it to an Axle session, as described under per-request identity above.
- **Minimum:** OpenCode 2.0.0, the version that sends `_meta`.
- **Risks:**
  - If a request lacks the key, it falls back to the process session, which is where the
    merge happens today.
  - Several chats now appear as several sessions under one bridge pid. `<pid>.json` stays
    the process file, and hooks do not exist for OpenCode.

### 3. OpenCode: wake through `opencode api` (M)

- **Builds:** `src/bridge/adapters/opencode.rs`, `axl opencode [args]`, and the
  `opencode-api` record.
- **Mechanism:**
  - Every call is `opencode api [--server <url>] [--data <json>] <METHOD> <path>`. The
    OpenCode CLI handles auth, so there is no pairing and no stored credential. This
    replaces the wake-up design's `/api/pair` plan.
  - The busy probe polls `GET /api/session/active` once a second. Listed means busy.
  - `start` sends `POST /api/session/<id>/prompt {text, delivery:"queue"}` and `steer`
    sends `{delivery:"steer"}`.
  - The launcher picks the id `ses_axl<hex>`. It calls `POST /api/session {id, title,
    location:{directory}}`, then `POST /api/session/<id>/synthetic {text, resume:false}`
    with an identity notice, then runs `opencode --session <id> …`.
  - Sessions the user opens themselves are identified (step 2) and pull only, unless their
    id is found as the most recently active session in the project directory. That match
    is behind a flag and off by default.
- **Minimum:** 2.0.0.
- **Risks:**
  - The `/api` routes are experimental.
  - The busy state can lag by about 1 s.
  - The launcher refuses `--session` and `--continue`.
  - The desktop-only install finds its CLI under the app bundle.

### 4. Claude Agent SDK hosts: `asyncRewake` and the AskUserQuestion drain (S)

- **Builds:**
  - an `asyncRewake` Stop hook entry running `axl watch --rewake`, active only when
    `CLAUDE_CODE_ENTRYPOINT` is `sdk-ts` or `sdk-py` and the socket is not live;
  - a PreToolUse hook on `AskUserQuestion|mcp__conductor__AskUserQuestion` that denies the
    question once, with unread wakes or mail as the reason, at most once per 2 minutes;
  - prompt and transcript read evidence.
- **Mechanism.** The waiter holds the receiver lease (`replace: true` on re-arm). On a wake
  it prints to stderr and exits 2, which wakes the idle SDK session. It is not armed at
  SessionStart, because SDK sessions wait for SessionStart hooks to finish.
- **Minimum:** Claude Code 2.1.105 for monitors and hooks. The socket path stays 2.1.224
  or later.
- **Risks:**
  - The T3 live smoke test did not see a rewake, so it needs its own live check.
  - The deny shows as a "hook error", and the model sees the message twice.
  - Permission prompts are not covered.
  - Depends on the receiver lease from step 1.

### 5. GitHub Copilot CLI (L)

- **Builds:**
  - `src/install/copilot.rs`, which writes `~/.copilot/mcp-config.json`,
    `~/.copilot/hooks/axle.json` (`sessionStart`, `postToolUse`, `agentStop`) and
    instructions, and honours `COPILOT_HOME`;
  - hook output formats;
  - `src/bridge/adapters/copilot.rs`;
  - `axl copilot [args]`.
- **Mechanism:**
  - Identity comes from `COPILOT_AGENT_SESSION_ID` in the bridge environment and from hook
    `sessionId`.
  - The launcher runs `copilot --ui-server --port <free>` and exports the address. The
    hook records `copilot-ui`.
  - The adapter speaks JSON-RPC 2.0 with `Content-Length` framing over TCP: `connect
    {token:null, supportedTaskKinds:[]}`, then `session.resume {sessionId}`, then
    `session.send {sessionId, prompt, mode}`, with `enqueue` to start a turn and
    `immediate` to steer.
  - The busy probe reads `session.event`: `user.message` and `assistant.turn_start` mean
    busy, `session.idle` means idle.
  - Read evidence comes from `<COPILOT_HOME>/session-state/<id>/events.jsonl`.
- **Minimum:** 1.0.0 for hooks, 1.0.100 for `--ui-server`. An older version starts plain,
  with hooks only.
- **Risks:**
  - The embedded server is unauthenticated loopback. `axl copilot` warns about this, and
    the docs advise plain `copilot` on shared machines.
  - Copilot also runs a project's `.claude/settings.json` hooks. The Claude hook must stay
    silent when `COPILOT_AGENT_SESSION_ID` is set.
  - Copilot's hook `TMPDIR` is long, so `~/.axl` paths are used.

### 6. The monitor family: a shared `axl watch`, then Gemini, Cursor, Grok, Antigravity (M each)

- **Builds:**
  - **Shared PR first:** `axl watch [--once|--rewake] [--session-from-hook]`, the receiver
    lease client, `WakeChannel::Monitor`, and the hook "nudge" helper. If step 4 merged
    first, its waiter already uses these.
  - **Then one PR per harness:** installer, hook formats, support row, docs.
- **Mechanism.** The agent starts the watcher, because only an agent-run background task's
  completion or output wakes these harnesses.
  - *Gemini:*
    - install a `~/.gemini/extensions/axle` extension (SessionStart, AfterTool,
      AfterAgent `decision:"deny"`);
    - set `tools.shell.backgroundCompletionBehavior = "inject"`;
    - the agent runs `axl watch --once` with `is_background: true`;
    - `axl gemini` gives the first turn with `-i`.
  - *Cursor:* `~/.cursor/hooks.json` (sessionStart, stop → `followup_message`, sessionEnd),
    `.cursor/rules/axle.mdc`, and a one-shot background Shell task.
  - *Grok:* `grok plugin install <dir> --trust` (SessionStart, PostToolUse, Stop) and a
    persistent `monitor`. The Stop hook nudges once when no watcher holds the lease.
    As built (axl-593a4001): the same hooks go in `~/.grok/hooks/axle.json` instead of a
    plugin (always trusted, no `grok` binary needed, recorded in the manifest), MCP goes in
    `~/.grok/config.toml` (it outranks the `axle` servers Grok imports from Claude Code and
    Cursor), and instructions in `~/.grok/rules/axle.md` (Grok drops SessionStart output).
  - *Antigravity:* `.agents/hooks.json` (SessionStart, PreInvocation, Stop), plus
    `~/.gemini/config/*` kept apart from Gemini CLI, and a one-shot background command.
    As built (axl-8dda2b43): global hooks as the named `axle` entry of
    `~/.gemini/config/hooks.json`, MCP in `~/.gemini/config/mcp_config.json`, the rule in
    `~/.gemini/config/rules/axle.md` (`trigger: always_on`). PreInvocation injects new mail
    (`injectSteps`, nested `systemMessage`) and asks for `axl watch --once` when no watcher
    holds the lease; Stop continues (`decision: continue`) on urgent mail unless
    `continuationActive`. Identity is the process tree, with the conversation id the bridge
    records from `ANTIGRAVITY_CONVERSATION_ID` as the tie-breaker and fallback. Live-checked
    with agy 1.5.25 and the App 2.38.0.
- **Minimum:** Gemini 0.55.0, Cursor 3.0.0, Grok 1.0.0, Antigravity 1.0.0.
- **Risks:**
  - The watcher exists only after the agent starts it, so a fresh session is unreachable
    until its first turn. Each harness's launcher or first-turn prompt mitigates this.
  - Duplicate watchers are prevented by the lease.
  - Approval prompts for the watch command.
  - Cursor's Desktop Bridge is out of scope (feature-gated).
  - A monitor may not inherit the session's environment, so the hook prints the exact
    command with the session baked in.

### 7. Hook-only harnesses: Kiro and Devin (M), Hermes pull-only (S)

- **Builds:** installers and hook formats for Kiro and Devin. Hermes gets an installer
  only. None of them has a wake adapter; the channel is `none` by design.
- **Mechanism:**
  - *Kiro:* `.kiro/settings/mcp.json`, `.kiro/steering/axle.md` (`inclusion: always`), and
    `.kiro/hooks/axle.json` with `SessionStart` and `UserPromptSubmit` (stdout becomes
    context). There is **no Stop hook**, because its output would never reach the model.
    As built (axl-aa78eade): user-level files (`~/.kiro/settings/mcp.json`,
    `~/.kiro/hooks/axle.json` in the V3 `version: "v1"` array form,
    `~/.kiro/steering/axle.md`). Identity needs no model-passed id: the bridge and hooks
    are children of the same `kiro-cli` process, so hooks find the bridge's session file by
    process ancestry. Stdout is plain text, not `hookSpecificOutput`. A `Stop` hook is
    installed, but it only reports the turn idle and prints nothing.
  - *Devin:* `.devin/mcp_config.json` and `.devin/hooks.v1.json` (SessionStart,
    UserPromptSubmit `additionalContext`, SessionEnd).
    As built (axl-51d4dc57): user-level files (`~/.config/devin/mcp_config.json`, the
    `hooks` key of `~/.config/devin/config.json`, `~/.config/devin/AGENTS.md`). Devin's
    hooks take Claude Code's shapes, including PostToolUse `additionalContext` and Stop
    `decision: block`, so Axle installs SessionStart, UserPromptSubmit, PostToolUse and
    Stop (no SessionEnd: there is no usage parser). Identity comes from process ancestry,
    as for Kiro. Axle's Claude Code hook stays silent under Devin (`DEVIN_PROJECT_DIR`),
    because Devin loads Claude Code's hook files.
  - *Hermes:* `$HERMES_HOME/config.yaml` with `mcp_servers.axle` only.
    - Its MCP process serves every session and gives no per-request id, so by owner
      decision it is **pull only**: the bridge sets `pull_only`, and mail is read with
      `fetch_inbox`.
    - No `pre_llm_call` hook is installed, because it could not tie a turn to an Axle
      session.
    - Revisit if Hermes adds a per-request session id.
- **Minimum:** Kiro CLI 3.0.0 or IDE 1.0, Devin 3000.3, Hermes 0.22.5.
- **Risks:**
  - Delivery waits for the next prompt.
  - Kiro runs workspace and user hooks together, which can duplicate output.
  - Hermes chats share one pull-only process session until Hermes exposes a
    per-request id.

### 8. MCP-only harnesses, pull delivery: Qwen, Goose, DeepSeek (S)

- **Builds:** installers and support rows only.
- **Mechanism:** MCP entry plus instructions. Mail is read with `fetch_inbox` during a
  turn. Identity is the process session.
  - Qwen and Goose start one MCP process per session, so that is per chat (**inferred**;
    the live smoke test checks it).
  - DeepSeek shares one process across its chats, so it is marked `pull_only` (owner
    decision).
  - *Qwen:* `.qwen/settings.json`.
  - *Goose:* `~/.config/goose/config.yaml` `extensions`. YAML comments are lost, so the
    installer warns and backs up.
  - *DeepSeek:* a row in `$DSH_HOME/cordis.patch.yml`. Other patches are kept and `!!js`
    is never evaluated.
- **Minimum:** Qwen 0.26.4, Goose 1.52.0, DeepSeek 0.2.2-rc.1 (Node 24.9 or later).
- **Risks:**
  - No push delivery at all.
  - DeepSeek stays pull only until it exposes a per-request id.

### 9. OpenClaw pull-only (S) and OpenHands (L)

- **Builds:**
  - *OpenClaw:* an installer (`mcp.servers.axle` in `openclaw.json`; JSON5 becomes JSON
    with a backup) and a pull-only support row.
  - *OpenHands:* a documented image recipe plus a Python tool that sets the session per
    conversation.
- **Mechanism:**
  - *OpenClaw:* the gateway serves every agent from one MCP process with no per-request
    id, so by owner decision it is **pull only**. The bridge sets `pull_only`, and mail is
    read with `fetch_inbox`.
    - The gateway receiver Concord uses (`openclaw gateway call agent`, with a pointer and
      an idempotency key) is recorded in the research for when OpenClaw adds a
      per-request id. It is not built now.
    - As built (axl-3a031bcf): the config is found through `$OPENCLAW_CONFIG_PATH`, else
      `openclaw.json` in `$OPENCLAW_STATE_DIR` / `~/.openclaw[-<profile>]`
      (`$OPENCLAW_HOME` replaces home). The JSON5 file is edited in place on the shared
      JSONC CST, whose parser (jsonc-parser 0.34) accepts JSON5, so comments survive
      instead of being lost; a file it rejects is a manual step. Current OpenClaw docs
      (checked 2026-12-06) say the gateway starts a stdio MCP process per OpenClaw session,
      not one for every agent, but still pass the process no agent, session or request id
      and offer no wake path, so it stays pull only.
  - *OpenHands:* each conversation gets its own session from the tool, so it is not
    pull-only. Wake through `POST /api/conversations/<id>/events {run:true}` is an
    **inferred** option. Concord does not use it, so it is checked live before it is built.
    - As built (axl-b662e8fa, owner's option A): pull only over HTTP. An `axle` server in
      OpenHands' MCP settings points at `/mcp` with `Authorization: Bearer ${AXL_TOKEN}`
      and `X-Axl-Harness: openhands`. Live-tested on Agent Server 1.66.0 / Agent Canvas
      1.48.0, every conversation of one Agent Server shares one Axle session over HTTP
      (not one per conversation, as predicted above), so mail, claims and turn state are
      shared; one conversation per agent keeps them apart. No bridge and no image. `axl install`
      does not write `settings.json`: the Agent Server owns it (schema-versioned, rewritten
      whole under its own lock, header values Fernet-encrypted on save), so axl only checks
      it and prints the entry as a manual step. The Agent Server expands `${VAR}` in MCP
      entries from the conversation's secrets, then its environment, so no token is
      written. Hooks and wake are follow-ups (axl-b31cb862).
- **Minimum:** OpenClaw has no stated version. OpenHands Agent Server 1.63.
- **Risks:**
  - OpenClaw has no push delivery until it adds a per-request id.
  - Both have the fewest users.
  - OpenHands runs in a container, so Axle state and auth must be reachable from inside it.

## Testing

- Each adapter is tested against a stub of the harness's protocol:
  - a fake app-server on a WebSocket over a pipe;
  - a fake Copilot JSON-RPC TCP server;
  - a fake `opencode` binary that records `api` calls;
  - a fake `openclaw`.

  The stubs cover gate refusal, open failure and retry, start, steer, a stale-turn
  fallback, `closed`, read evidence, and never-block behaviour.
- Installers get golden files: install on an empty home, install on a hand-made config, a
  second install that changes nothing, uninstall, and an unparseable file
  (`NeedsManual`).
- The store gets `store_matrix!` tests for `claim_receiver` races, renewal, takeover and
  expiry.
- Each harness PR records one live smoke test by hand: an idle session wakes within 5 s,
  3 out of 3 times, or the reason it cannot.

## Decisions (owner, 2026-11-30)

1. **Steering.** Only mail from the human, and review or CI wakes on a task the session
   owns, may steer a busy turn. Peer mail waits until the turn ends. See "Steer and start".
2. **Shared-process harnesses with no per-request id** (Hermes, OpenClaw, DeepSeek). They
   are pull only and never merged into one session. Each gets a "pull only" row in
   `axl status` with a note to revisit if the harness adds a per-request id. See
   "Per-request identity".
3. **Step 1 is split.** The Codex adapter (1a) merges first, with an in-memory receiver
   lease. The migration (the wider `wake_channel` CHECK and the lease columns) is its own
   store PR (1b), queued behind scoped storage. See "Store changes".
