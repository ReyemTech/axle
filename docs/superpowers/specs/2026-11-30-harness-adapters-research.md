# Harness adapters: what Concord does, and what maps onto Axle

Status: research only (2026-11-29). No Axle code was changed. Concord was read as untrusted
data, at commit `3d8fd8e` (2026-11-27, package version 0.26.0). None of its scripts were
run. The clone is at the session scratchpad's `concord-src/`.

Citations of the form `src/relay/adapters.ts:25-36` point into Concord. Axle paths are
written as `axle:src/bridge/wake.rs`. Anything not shown in Concord's code or docs is marked
**inferred**. Concord's own "unverified" labels are kept as they appear.

## Summary table

Concord's catalog lists **15 harnesses** (`src/domain/harness-config.ts:9-25`). Its docs
cover 3 more: OpenHands, Aider and generic MCP clients. Conductor and T3 Code are not
harnesses. They are apps that host other harnesses, and they get their own rows because
they change the Codex and Claude paths.

"Busy" means a turn is running. "Idle" means the session sits at its prompt.

| Harness | Install target | Identity source | Busy delivery | Idle wake mechanism | Min version | Axle today | Effort |
|---|---|---|---|---|---|---|---|
| Claude Code (terminal) | Plugin dir linked at `~/.claude/skills/concord-relay`; `.mcp.json`; `CLAUDE.md` | `CLAUDE_CODE_SESSION_ID` env; pid binding fixes `/resume` drift | PostToolUse `additionalContext`, Stop `decision:block`, PreToolUse deny on `AskUserQuestion` | Plugin **monitor** (`experimental.monitors`): a shell loop drains every 2 s, and each printed line wakes the session | 2.1.105 | **Yes**: hooks plus the inbox-socket wake (2.1.224+) | — |
| Claude Code under the Agent SDK (Conductor, T3) | Same plugin | Same | Same hooks | `asyncRewake` Stop hook waits, then exits 2 | 2.1.105 | Hooks only. The socket is unverified in SDK hosts (**inferred**) | S |
| Codex (plain `codex` / `codex resume`) **main path** | `~/.codex/config.toml` `[mcp_servers]` + `[[hooks.*]]`; `AGENTS.md`; managed daemon bootstrap + remote control | SessionStart hook payload `session_id`. MCP env is scrubbed | PostToolUse / Stop drains; host `turn/steer` with `expectedTurnId` | SessionStart starts a detached host: `codex app-server proxy` (WebSocket over stdio to the managed daemon's control socket) → `thread/resume` → `turn/start` | 0.147.0 (owner's daemon: 0.172.0) | Hooks; wake `none` | M |
| Codex via launcher (`concord adapters codex`), **fallback** | Same | Same; app-server URL passed in env | Host `turn/steer` | Launcher: `app-server --listen ws://127.0.0.1:<port>` + `codex --remote` | 0.147.0 | No | (in the same PR) |
| Codex in Conductor | Same (Conductor reads `~/.codex`) | Hook payload | PostToolUse / Stop | **None.** Host refused: "thread … already has an active writer" | — | Hooks (same as bare) | S |
| Codex in T3 Code | Same | Hook payload | Hook drains | Host still starts, because T3 sets no marker: a hidden competing writer | T3 0.1.12 tested | Hooks | S (guard) |
| Codex + Concord Cloud | Same | Same | Host steers | Host long-polls the cloud, then `turn/start` / `turn/steer` | 0.147.0 | N/A. Axle's bridge already talks to a remote server | — |
| OpenCode | `opencode mcp add --global …` (OpenCode writes `opencode.json[c]`) | MCP request `_meta["ai.opencode/sessionID"]` | Launcher host only: `POST /api/session/:id/prompt` `delivery:"steer"` | Launcher picks the `ses…` id, creates the session, hosts it: `delivery:"queue"`. Busy = polling `GET /api/session/active` once a second | 2.0.0 | MCP + `AGENTS.md`; wake `none` | M |
| GitHub Copilot CLI | `~/.copilot/mcp-config.json`, `~/.copilot/hooks/concord.json`, `.github/mcp.json`, `.github/copilot-instructions.md` | `COPILOT_AGENT_SESSION_ID` env, hook `sessionId` | postToolUse / agentStop hooks; launcher host `session.send mode:"immediate"` | Launcher `copilot --ui-server --port <p>`; host sends JSON-RPC `session.resume` + `session.send mode:"enqueue"` | 1.0.0 hooks, 1.0.100 ui-server | No | L |
| Gemini CLI | Extension linked at `~/.gemini/extensions/concord-relay`; `.gemini/settings.json` | SessionStart hook (`session-register.mjs`) | AfterTool `additionalContext`; AfterAgent `decision:"deny"` (retry) | Agent-run **one-shot** background shell `inbox watch --once`; `backgroundCompletionBehavior: inject` | 0.55.0 | No | M |
| Cursor | `.cursor/mcp.json`, `.cursor/rules/concord.mdc`, `~/.cursor/hooks.json`, extension | Hook payload `session_id` / `conversation_id` | Stop → `followup_message` | Agent-run one-shot background Shell task. Desktop Bridge only probed | 3.0.0 | No | M |
| Grok Build | `grok plugin install <dir> --trust`; `.grok/config.toml` | `GROK_SESSION_ID` env (not passed to monitors) | PostToolUse / Stop hooks | Agent-run **persistent** native `monitor`. Stop nudges once if it is missing | 1.0.0 | No | M |
| Kiro (CLI, IDE) | `.kiro/settings/mcp.json`, `.kiro/steering/concord.md`, `.kiro/hooks/concord.json` | Hook stdin `session_id` | **None** (no usable mid-turn hook) | **None.** Next prompt only (UserPromptSubmit) | CLI 3.0.0 / IDE 1.0 | No | M |
| Qwen Code | `.qwen/settings.json` (MCP only) | None found in code (**inferred**: `CONCORD_AGENT_ID`) | MCP pull (`inspect_work`) during a turn | Not verified | 0.26.4 | No | S |
| DeepSeek Harness (`dsh`) | Row in `$DSH_HOME/cordis.patch.yml` | Operator `CONCORD_AGENT_ID` only | Manual `inbox drain` / `inspect_work` | Not verified | 0.2.2-rc.1 | No | S |
| Hermes Agent | `$HERMES_HOME/config.yaml`: MCP + `pre_llm_call` hook | Hook payload; project from Hermes `state.db` | Start of each turn only (`pre_llm_call` context) | None | 0.22.5 | No | L |
| OpenClaw | `mcp.servers.concord` in `openclaw.json`; per-agent `AGENTS.md` | Operator: `agent_id: "openclaw:<id>"` | Gateway queues the turn | Receiver `concord adapters openclaw --agent <id>` → `openclaw gateway call agent` | none (0.0.0) | No | M |
| Antigravity (`agy`, IDE) | `.agents/mcp_config.json`, `.agents/hooks.json`, `.agents/rules/concord.md`; `~/.gemini/config/*` | `ANTIGRAVITY_CONVERSATION_ID` env or hook `conversationId` | PreInvocation inject; Stop continue | Agent-run one-shot background command | 1.0.0 | No | M |
| Devin CLI | `.devin/mcp_config.json`, `.devin/hooks.v1.json`, `AGENTS.md` | Hook stdin `session_id` | UserPromptSubmit `additionalContext` (next prompt) | None | 3000.3 | No | M |
| Goose | `~/.config/goose/config.yaml` `extensions` | `AGENT_SESSION_ID` env | None (messaging "not currently supported") | None | 1.52.0 | No | S |
| OpenHands Agent Server | Docker image + Python tool plugin | `CONCORD_OPENHANDS_CONVERSATION_ID` set by the plugin | `inspect_work` during a turn | None (an idle conversation waits) | 1.63.0 | No | L |
| Aider | None (no MCP client) | Operator `CONCORD_AGENT_ID` | Shell `concord inbox drain` | None | — | No | S |
| Generic MCP (VS Code, Windsurf, Zed) | Manual server entry | Operator `CONCORD_AGENT_ID` | Manual drain | None | — | Generic MCP works | — |

Effort is for Axle: S is under a day, M is a few days with tests, L is a new component or a
change to the identity model. These are estimates (**inferred**).

## How Concord's delivery stack is built (shared by every harness)

- **One capability catalog.** Each harness declares a `defaultCapability` (no receiver
  running) and a `monitorCapability` (receiver live). Both are built from `transport` (`pull
  | local-ipc | app-server`), `reach` (`busy | idle`) and `operations` (`pull | inject |
  steer`) (`src/domain/harness-config.ts:28-74`).
  - Idle promises are removed whenever the receiver lease has lapsed
    (`src/domain/delivery.ts:124-148`).
  - The sender gets a hedged "outlook" sentence (`src/domain/delivery.ts:84-108`).
- **Live hosts.** A launcher-hosted session runs a detached `concord adapters host-*`
  process (`src/cli/detached-host.ts:8-23`).
  - The host listens on a per-session Unix socket at
    `$TMPDIR/concord-relay-<uid>/<sha256>.sock`: mode 0600, a directory the user must own,
    and a 32-byte credential whose SHA-256 is stored on the endpoint row
    (`src/relay/address.ts:13-44`, `src/relay/server.ts:142-439`).
  - The sender's MCP server connects and writes one NDJSON `deliver` frame
    (`src/relay/socket-dispatcher.ts:13-92`, `src/relay/protocol.ts:6-33`).
  - The host checks that the message is still `sent` in the store, then calls `steer` when
    `adapter.isBusy()` is true and `inject` otherwise (`src/relay/server.ts:244-259`).
  - Results are cached per message id for 5 minutes, so a retry never delivers twice
    (`server.ts:166-284`).
  - The endpoint lease is 15 s, renewed every ttl/3. A host that loses its row closes
    itself (`server.ts:384-410`).
- **The adapter contract** is four members: `provider`, `isBusy()`, `steer(delivery)` and
  `inject(delivery)`, each returning an optional receipt string
  (`src/relay/server.ts:19-24`).
  - `PushPromptSession` (`isBusy`, `pushPrompt(content, 'steer' | 'inject')`) wraps Copilot
    and OpenCode (`src/relay/adapters.ts:49-72`).
  - `TrackedSessionAdapter` adds a straggler sweep. Every 5 s it hands over messages that
    have been pending for more than 10 s (`src/cli/commands/session-sweep.ts:14-109`).
  - While a host is live, that session's hooks stop draining, so the host is the single
    consumer (`src/cli/commands/copilot-hooks.ts:119-128`).
- **Monitors.** A harness-owned process runs `concord inbox watch [--once]`, which prints
  one framed line per message. It heartbeats a *receiver* lease that is separate from the
  endpoint lease (`src/cli/commands/inbox.ts:753-806`, `heartbeatReceiver` at `:654`).
- **Read receipts are evidence only** (`docs/messaging-v2.md`, "Read detection").
  - Status moves sent ✓ → delivered ✓✓ → read (blue ✓✓) → replied. A message is read only
    when its id shows up where only the model's input can put it: the UserPromptSubmit
    prompt text, a transcript entry followed by model output, or a Codex `userMessage`
    item followed by a model item.
  - There is no timing fallback.
  - Unread deliveries are requeued on `SessionEnd` or a fresh `SessionStart`
    (`src/cli/commands/inbox-observe.ts:236-258`).
  - Subagent hooks are ignored (`inbox.ts:615-619`).
- **Identity.**
  - `agentIdForSession(kind, id)` is `kind:` plus the first 8 hex digits of SHA-256 of the
    session id (`src/domain/identity.ts:98-100`).
  - Sources, in order: operator `CONCORD_AGENT_ID`, the hook payload, then the env var for
    that kind (`identity.ts:196-230`). `SESSION_SOURCES` is at `identity.ts:38-53`.
  - `CONCORD_AGENT_KIND` in every server entry pins which env var may be read, so a client
    started from another harness's shell cannot pick up the parent's id
    (`identity.ts:240-243`, `src/install/mcp-config.ts:31-46`).

---

## Claude Code

**Install.**
- `concord setup` writes `.mcp.json` `mcpServers.concord` (`docs/claude-code.md:15-29`) and
  a `CLAUDE.md` block.
- It links the packaged `plugin/concord-relay` into `$CLAUDE_CONFIG_DIR/skills/concord-relay`,
  a skills-directory plugin that needs no marketplace (`src/install/claude-plugin.ts:12-22`,
  `src/install/adapters/links.ts:44-67`).
- The plugin's `.claude-plugin/plugin.json` declares
  `experimental.monitors: ./monitors/monitors.json`.
- Optional repo hooks go into `.claude/settings.json`: a PreToolUse edit guard and
  SessionStart (`src/install/claude-hooks.ts:38-70`).

**Identity.**
- `CLAUDE_CODE_SESSION_ID` from the environment (`identity.ts:39`).
- SessionStart records a pid binding for the client process and any wrapper shells
  (`src/cli/session-binding.ts:46-88`). MCP servers spawned before a `/resume` then adopt
  the new session's agent (`identity.ts:272-290`).

**Busy.** Plugin hooks (`plugin/concord-relay/hooks/hooks.json:1-86`):
- `SessionStart`: `inbox register` and `inbox observe`.
- `UserPromptSubmit` and `Notification`: `observe`.
- `PostToolUse`: drain, rendered as `hookSpecificOutput.additionalContext`.
- `Stop`: drain as `decision:"block"` (`src/domain/pull-inbox.ts:119-147`).
- `PreToolUse` on `AskUserQuestion|mcp__conductor__AskUserQuestion`: if messages are
  waiting, the question is denied with them as the reason. That happens at most once per
  2-minute window (`docs/claude-code.md:101-121`).

**Idle wake.**
- *Interactive sessions.* The monitor runs `scripts/watch-inbox.sh` for the session's whole
  life. It drains with `--format monitor` every `CONCORD_INBOX_POLL_SECONDS` (default 2 s),
  and each line becomes a session notification that wakes an idle session
  (`plugin/concord-relay/scripts/watch-inbox.sh:92-102`).
  - It finds the harness pid through up to 3 shell parents and exits once that pid is gone,
    so an orphaned monitor never claims delivery into a dead pipe (`:21-35`).
  - It gates on `concord inbox status` with retries (`:57-79`).
  - With Concord Cloud linked it long-polls with `inbox watch` instead (`:85-90`).
- *Agent SDK hosts* (Conductor, T3; `CLAUDE_CODE_ENTRYPOINT` is `sdk-ts` or `sdk-py`). Monitors
  never start there.
  - The Stop hook arms `concord inbox rewake` with `asyncRewake: true` and a timeout of
    86400 s (`hooks.json:59-73`).
  - The waiter blocks until the next message, prints it to stderr and exits 2. That wakes
    the idle session (`src/cli/commands/inbox-rewake.ts:27-53`, `inbox.ts:699-751`).
  - Each new waiter writes a token to `$TMPDIR/concord-rewake/<hash>.waiter`. An older
    waiter stands down (exit 0) once it is superseded (`inbox-rewake.ts:55-108`).
  - It is not armed at SessionStart, because an SDK session waits for its SessionStart hooks
    to finish (`inbox-rewake.ts:16-20`).
- **Minimum version:** 2.1.105 (`harness-config.ts:98`).
- **Busy detection:** none in the monitor. Claude Code itself holds the notification until
  the next tool boundary.

**Receipts and fallbacks.**
- A message drained by the monitor is ✓✓ only.
- It becomes read when UserPromptSubmit's prompt contains `id=<message_id>`, or when the
  transcript (last 4 MB) shows the framed entry followed by an assistant entry
  (`docs/messaging-v2.md`, read table; `src/domain/receipts.ts:98-211`).

**Documented caveats.**
- While an `AskUserQuestion` picker or a permission prompt is open, nothing reaches the
  model. Tested on v2.1.308 (`docs/claude-code.md:87-99`).
- A message that arrives just before a permission prompt is not covered: `PermissionRequest`
  runs with the dialog already up (`:129-132`).
- The pre-question deny is labelled a "hook error", and the model sees the message twice.
- The T3 live smoke did **not** observe an `asyncRewake` idle wake (`docs/t3-code.md:106-117`).
- Conductor's doc says a Claude chat "starts a turn by itself" (`docs/conductor.md:91-93`).
  The two docs disagree.

**Axle comparison.**
- Axle wakes through Claude Code's own cross-session inbox socket instead
  (`axle:src/bridge/adapters/claude.rs`). The hook copies `CLAUDE_CODE_MESSAGING_SOCKET` and
  `_TOKEN` to `~/.axl/sessions/<pid>.wake.json`. The bridge writes an auth line and a user
  line. Needs 2.1.224+.
- Concord never uses that socket: no reference in `src/`, `plugin/` or `docs/`. It relies
  on the monitor and `asyncRewake`, which are the two fallbacks Axle's design lists and did
  not build (`axle:docs/superpowers/specs/2026-11-28-wake-up-design.md` §Claude Code). The
  Concord code above is a worked example of both.
- The socket returns no receipt, so Axle reports `sent` and cannot tell held from refused.
  Concord's transcript and prompt evidence would give Axle a real read signal from hooks
  Axle already has (UserPromptSubmit, Stop).

## Codex (bare CLI, launcher, Conductor, T3, cloud)

**Install.**
- `~/.codex/config.toml` (or `$CODEX_HOME`) gets `[mcp_servers.concord]`
  (`docs/codex.md:15-21`).
- A fenced block `# >>> concord hooks >>>` holds `[[hooks.SessionStart]]`
  (`concord inbox register --from-hook --provider codex`), `PostToolUse` and `Stop` drains
  (`src/install/codex-config.ts:71-110`).
- `AGENTS.md` and `.codex/concord.md` get instruction blocks.
- On a supported version, install runs `codex app-server daemon bootstrap`, then `start`,
  then `enable-remote-control` (`src/install/adapters/index.ts:737-746`).
- Status probes `codex app-server daemon version` and reports `action_required` if it fails
  (`index.ts:224-259`).
- Codex asks the user to trust new hooks. Until they are trusted, identity and delivery are
  degraded (`docs/codex.md:73-74`).

**Identity.**
- Codex spawns MCP servers with a scrubbed environment: no session id, not even `PWD`
  (`identity.ts:30-37`).
- The session id reaches only hook stdin, so the SessionStart hook prints the derived
  `codex:<hash>` for the model to pass back (`inbox.ts:543-546`, `registeredLine` at
  `:316-327`).
- `resolveActorId` honours a model-supplied id only when no session is visible
  (`identity.ts:311-323`).
- Under T3 this splits a thread into two inboxes: an explicit id the model chose, and the
  hook-derived one (`docs/t3-code.md:147-166`).

**Busy delivery.**
- Hook drains (PostToolUse `additionalContext`, Stop `decision:block`).
- When a host is live, `turn/steer`.

**Idle wake: the app-server host.**
- SessionStart launches the detached `concord adapters host-codex --agent <id> --thread
  <session_id>`. It skips this when the agent already has a live `local-ipc` endpoint or
  when the thread is not hostable (`inbox.ts:360-369, 519-542`).
- The host's `CodexDaemonClient` connects in one of two ways (`src/relay/codex-client.ts:95-264`):
  - to `CONCORD_CODEX_APP_SERVER_URL` over WebSocket, when the launcher set it;
  - otherwise by spawning `codex app-server proxy` and speaking WebSocket over its stdio.
    That subcommand speaks WebSocket from its first release, 0.125.0, so there is no older
    fallback (`docs/codex.md:58-61`).
- Handshake: `initialize { clientInfo, capabilities: { experimentalApi: true } }`, then the
  `initialized` notification, then `thread/resume { threadId }` (`codex-client.ts:119-139`).
- Busy state: `turn/started` sets `activeTurnId`, and the matching `turn/completed` clears it
  (`:285-288`).
- Busy delivery: `turn/steer { threadId, expectedTurnId, input:[{type:"text"}],
  clientUserMessageId }`. Idle delivery: `turn/start { threadId, input,
  clientUserMessageId }`. The receipt is `turn.id` (`src/relay/adapters.ts:21-83`).
- **Launcher, the fallback** (`concord adapters codex [args]`; `src/cli/commands/adapters.ts:150-196`):
  - It picks a free loopback port and starts `codex app-server --listen ws://127.0.0.1:<port>`,
    forwarding only the `-c/--config` flags; `--profile` stays on the TUI (`:122-148`).
  - It waits for `GET /readyz` (`:88-108`), then runs the TUI as `codex --remote <url> …args`.
  - Both processes get the URL and `cwd = repoRoot`. The app-server owns the MCP children
    and hooks, so the SessionStart host inherits the URL and connects to this exact server
    (`:170-175`).
- **Minimum version:** 0.147.0 for the steering contract (`harness-config.ts:115`). An older
  Codex is reported `unsupported_version` and falls back to pull (`index.ts:237-248`).
- **Plain `codex` and `codex resume`: the main path.** With no launcher involved, the host
  runs `codex app-server proxy`. That speaks WebSocket over stdio to the managed daemon,
  which `concord setup` bootstraps with remote control enabled (`index.ts:742-744`). The
  host then resumes the thread there and starts or steers turns.
  - Owner-confirmed (2026-11-29): Concord woke a plain `codex resume` session it had not
    launched.
  - On the owner's machine the daemon is 0.172.0, with its control socket at
    `~/.codex/app-server-control/app-server-control.sock`.
  - Concord's code never names that path. `codex app-server proxy` finds it on its own
    (**inferred**).
  - So with remote control on, an interactive TUI's thread is served by the daemon, and a
    second client on the same daemon can drive it (**inferred** from the owner's
    observation).
  - This is not the competing-writer case T3 hits. That one happens when a *different*
    app-server owns the thread (`docs/t3-code.md:119-127`).
  - The launcher below is only needed when the daemon or remote control is unavailable.
- **Background terminals don't help.** Codex background terminals and async hooks do not
  start a model turn when they complete, so a `watch` monitor cannot wake idle Codex
  (`docs/codex.md:63-71`; `harness-config.ts:124` `completionStartsTurn: false`).

**Hosts.**
- *Conductor.* It sets `CONDUCTOR_SESSION_ID` and runs its own `codex app-server` over stdio
  as the only writer. Resuming the thread elsewhere fails with "already has an active
  writer". `codexThreadHostable` is false there, and `host-codex` refuses to run, so
  delivery is hooks only and an idle chat waits for its next prompt
  (`src/cli/embedding-host.ts:12-31`, `adapters.ts:309-319`, `docs/conductor.md:66-76`).
- *T3 Code.* It sets no marker, so the host *does* attach: a competing writer whose turns
  T3's UI never shows. The documented workaround is to delete only the SessionStart entry
  from the fence and kill any running `host-codex` (`docs/t3-code.md:119-145, 173-181`).
- *Concord Cloud.* `hostCodexInCloud` long-polls the cloud for messages and hands each to
  the same adapter. A handoff that fails is reported to the sender as not delivered
  (`src/cli/commands/cloud-codex.ts:96-183`). This path has no read tracker (`:158`).

**Receipts.** `CodexReadTracker` (`src/relay/codex-read-tracker.ts:37-109`):
- Read once a `userMessage` item carries the message as `clientId` (or the framed header in
  its text) **and** then either a model item starts in that turn (`agentMessage`,
  `reasoning`, `plan`, `commandExecution`, `fileChange`, `mcpToolCall`, `webSearch`), or the
  turn completes with `status:"completed"`.
- An interrupted or failed turn leaves the message at ✓✓.

**Fails closed and other risks.**
- `unsupported_version` deliberately fails closed until the adapter contract is updated
  (`docs/codex.md:54-56`).
- If the daemon or host probe fails, the endpoint keeps the hook pull fallback and says the
  message is queued (`:50-52`).
- Copilot's doc notes that Codex's app-server, like Copilot's server, listens on loopback
  without authentication (`docs/github-copilot-cli.md:56-59`).

**Axle comparison.**
- Axle's design for `axl codex` (`codex --remote unix://<socket>`, `thread/loaded/list`,
  `turn/start` only, never `turn/steer`) is nearly the same as Concord's launcher. That
  launcher is Concord's fallback, though. The main path is the daemon proxy, which needs no
  launcher and covers sessions the user starts. Concord gives working answers to spike 2:
  - use `thread/resume` with the thread id from the SessionStart payload, not
    `thread/loaded/list`;
  - pass `experimentalApi: true`;
  - send `clientUserMessageId` so receipts are possible;
  - expect the "active writer" refusal when another app owns the thread.
- It also shows a constraint Axle's plan does not mention: under `--remote`, MCP children
  and hooks hang off the app-server, not the TUI. Axle's `<harness-pid>.json` lookup has to
  key on the app-server pid (**inferred**).
- Concord uses `ws://127.0.0.1:<port>`, which is unauthenticated loopback. Axle's planned
  `unix://` socket avoids that exposure, but needs a WebSocket-over-Unix-socket client.

## OpenCode

**Install.**
- `opencode mcp add --global --env CONCORD_AGENT_KIND=opencode concord -- concord-mcp`.
  OpenCode writes its own config, so comments survive (`docs/opencode.md:5-14`).
- The binary is found through `CONCORD_OPENCODE_BIN`, then the desktop app's bundled CLI
  (Windows `APPDATA`), then `PATH` (`src/relay/opencode-api.ts:38-60`).
- There are no hooks and no uninstall: OpenCode's CLI has no `mcp remove`
  (`docs/opencode.md:101-108`).

**Identity.**
- OpenCode's shared background service starts MCP servers, so there is no env identity.
- OpenCode 2 sends `_meta["ai.opencode/sessionID"]` on every MCP request, and Concord
  derives `opencode:<hash>` from it per request (`identity.ts:74-115`,
  `docs/opencode.md:21-35`).

**Busy and idle: launcher only** (`src/cli/commands/opencode-adapter.ts:204-248`).
- The launcher picks `ses_concord<18 hex>` (OpenCode accepts any `ses…` id).
- It creates the session with `POST /api/session { id, title, location:{directory} }`.
- It admits the identity with `POST /api/session/:id/synthetic { text, resume:false }`, which
  does not start a turn (`:96-117`).
- It runs `opencode --session <id> …args` beside a host.
- The host's `OpenCodeServerClient` (`src/relay/opencode-client.ts:33-109`):
  - polls `GET /api/session/active` once a second (busy means the session is listed);
  - delivers with `POST /api/session/:id/prompt { text, delivery: "steer" | "queue" }`;
  - stops after 3 failed polls.
- Every call shells out to `opencode api [--server <url>] [--data <body>] <METHOD> <path>`,
  so the CLI handles auth and Concord stores no credential (`opencode-api.ts:62-85`).
- **Min version:** 2.0.0.

**Fallbacks.**
- The launcher runs plain OpenCode, with a warning, when the version is under 2.0, when the
  user passes `--session/-s/--continue/-c`, or when setup fails (`opencode-adapter.ts:204-243`).
- Plain sessions are identified but only pull through `inspect_work`.

**Caveats.**
- Busy state can lag by about a second.
- Re-running setup drops hand-added `environment` values.
- Global mode does not manage OpenCode.
- Under T3, registration is verified but delivery is not (`docs/t3-code.md:101`).

**Axle comparison.**
- This answers most of spike 3a: auth goes through `opencode api`, so there is no `/api/pair`
  flow and no `~/.axl/opencode.json`. Turn state comes from polling `/api/session/active`.
  Session mapping is solved by choosing the session id up front.
- **Identity gap (inferred).** Axle mints one session per bridge process. OpenCode starts
  one MCP server in a shared service for every session, so today every OpenCode chat on a
  machine is probably one Axle session. The bridge proxies stdio MCP, so it could read
  `_meta["ai.opencode/sessionID"]` off each request, the way Concord does.

## GitHub Copilot CLI

**Install.** Runs when `copilot` 1.0+ is on PATH (`index.ts:769-780`). It writes:
- `~/.copilot/mcp-config.json` (`mcpServers.concord`, `tools:["*"]`);
- `~/.copilot/hooks/concord.json` (version 1: `sessionStart`, `postToolUse`, `agentStop`);
- `.github/mcp.json` and `.github/copilot-instructions.md`.

`COPILOT_HOME` relocates the user files (`docs/github-copilot-cli.md:3-14, 65-97`,
`src/install/copilot-config.ts:48-58`). Invalid JSON is left untouched.

**Identity.** Copilot passes `COPILOT_AGENT_SESSION_ID` to MCP servers and the same id as the
hook field `sessionId` (`identity.ts:46-47`).

**Busy.** postToolUse drains after each tool call. agentStop keeps the turn going when a
message arrived after the last tool call.

**Idle wake: launcher** (`src/cli/commands/copilot-adapter.ts:23-133`).
- `concord adapters copilot` runs `copilot --ui-server --port <free> …args` and exports
  `CONCORD_COPILOT_SERVER_URL=127.0.0.1:<port>`.
- The sessionStart hook inherits it and starts the detached `host-copilot`
  (`copilot-hooks.ts:53-64, 132-136`).
- The client speaks JSON-RPC 2.0 with `Content-Length` framing over loopback TCP
  (`src/relay/copilot-client.ts:7-212`):
  - `connect { token:null, supportedTaskKinds:[] }`, then `session.resume { sessionId }`;
  - delivery is `session.send { sessionId, prompt, mode: "immediate" }` (steer) or
    `"enqueue"` (start a turn);
  - busy comes from `session.event`: `user.message` and `assistant.turn_start` mean busy,
    `session.idle` means idle.
- The host exits when the socket closes, that is, when the TUI exits.
- **Minimum version:** 1.0.100 for `--ui-server`. Older releases start plain with hooks
  only (`copilot-adapter.ts:35-85`).

**Receipts.** The hook payload has no transcript path. Concord reads
`<COPILOT_HOME>/session-state/<sessionId>/events.jsonl` instead (`copilot-hooks.ts:66-87`).

**Caveats.**
- The embedded server is unauthenticated on 127.0.0.1, so on a shared machine use plain
  `copilot`.
- Copilot also runs a project's `.claude/settings.json` hooks. Concord's Claude hook stays
  silent inside Copilot so it does not register a second agent
  (`docs/github-copilot-cli.md:56-63`).
- Hook `TMPDIR` is `/tmp/copilot-<uuid>/`, which can push socket paths past the length
  limit, so Concord falls back to `/tmp` (`src/relay/address.ts:20-30`).

## Gemini CLI

**Install.**
- Links `plugin/gemini/concord-relay` into `~/.gemini/extensions/concord-relay` (`links.ts:56-58`).
- Writes `tools.shell.backgroundCompletionBehavior = "inject"` to `.gemini/settings.json`.
  Status also accepts it in `~/.gemini/settings.json` (`index.ts:262-288`).

**Identity.** The SessionStart hook runs `session-register.mjs`, registers the native session,
and prints an exact, session-bound monitor command (`plugin/gemini/concord-relay/hooks/hooks.json`).

**Busy.**
- `AfterTool` returns `hookSpecificOutput.additionalContext`.
- `AfterAgent` returns `decision:"deny"` with the messages as the reason, so the response is
  rejected once and retried (`pull-inbox.ts:95-105`).

**Idle wake.**
- The agent runs `concord inbox watch --agent gemini:<hash> --provider gemini --once` through
  `run_shell_command` with `is_background:true`.
- When a message arrives, the command prints it and exits. Gemini injects the completion
  into the agent, which answers and starts a fresh monitor (`docs/gemini-cli.md:16-28`).
- The model only acts on its first turn. `concord adapters gemini` therefore starts Gemini
  with `-i "Start the Concord inbox monitor…"`, unless the user supplies `-i/-p`
  (`src/cli/commands/gemini-adapter.ts:5-57`).
- **Minimum version:** 0.55.0.

**Caveats.**
- In the default approval mode, Gemini asks once before running the monitor.
- Hook timeouts are 15 s so they never race Concord's SQLite contention window.
- Only a live monitor advertises idle reachability.

## Cursor

**Install.**
- `.cursor/mcp.json`, pinned with `CONCORD_AGENT_KIND=cursor` and `CONCORD_REPO_ROOT`. Setup
  removes a conflicting global entry unless global mode is on.
- `.cursor/rules/concord.mdc` with `alwaysApply`.
- The extension `~/.cursor/extensions/get-concord-ai.concord-relay`.
- `~/.cursor/hooks.json` with `sessionStart`, `stop` (`loop_limit: 25`) and `sessionEnd`, all
  running `cursor-hook.mjs` with a 15 s timeout (`src/install/cursor-hooks.ts:6-26`,
  `docs/cursor.md:15-54`).

**Identity.** The hook payload's `session_id` or `conversation_id` becomes `cursor:<hash>`. The
sessionStart hook returns `env: { CONCORD_AGENT_ID }` and `additional_context`
(`plugin/cursor/concord-relay/cursor-hook.mjs:23-34, 133-140`).

**Busy.** The stop hook drains and returns `followup_message` (`cursor-hook.mjs:147-173`).

**Idle wake.**
- The agent starts one Cursor-owned background Shell task running `inbox watch … --once`.
  Cursor's background-task completion resumes the agent loop.
- The task must be owned by Cursor, not detached into an ordinary terminal
  (`docs/cursor.md:66-81`).
- **Minimum version:** 3.0.0.
- Cursor 3.13 has a Desktop Bridge (`cursor desktop send`, commands
  `composer.desktopBridge.listThreads` and `sendMessage`, discovery in
  `~/.cursor/desktop-bridge/*.json`). It is feature-gated, and Concord only *probes* it
  (`plugin/cursor/concord-relay/extension.js:7-23`).

**Caveats.**
- If the agent does not re-arm the monitor, the lease expires and senders are told the
  message waits for the next turn.
- T3 drives `cursor-agent`, not `cursor`, so it is unverified there.

## Grok Build

**Install.**
- `grok plugin install <packaged dir> --trust`, skipped if `plugin list --json` already
  shows it (`index.ts:748-756`).
- Plugin hooks: SessionStart `inbox register`, PostToolUse and Stop drains, each with a 5 s
  timeout (`plugin/grok/concord-relay/hooks/hooks.json`).
- MCP goes in a fenced block in `.grok/config.toml` (`mcp-config.ts:48-50`).

**Identity.** `GROK_SESSION_ID` from the environment (`identity.ts:40`). The native `monitor`
does not pass it, so the monitor command carries `--agent` explicitly (`docs/grok-build.md:15-16`).

**Idle wake.**
- Grok's native **persistent** `monitor` tool turns each output line into a conversation
  notification, which can wake a new turn. The agent starts it, because SessionStart output
  never reaches the model.
- When a turn ends with no Concord monitor among `backgroundTasks` and no live receiver
  lease, the Stop hook blocks once with the exact command
  (`src/domain/grok-monitor.ts:36-62`, `inbox.ts:580-598`).
- **Minimum version:** 1.0.0.

**Caveat.** Avoid running two monitors.

## Kiro

**Install.** `.kiro/settings/mcp.json`, `.kiro/steering/concord.md` (`inclusion: always`), and
`.kiro/hooks/concord.json` with v1 hooks whose `action.command` is
`concord hook kiro-session-start` or `kiro-user-prompt-submit`
(`src/install/kiro-config.ts:21-110`). Global mode writes the same files under `~/.kiro`.
Detection uses `kiro-cli` or `kiro` on PATH, or an existing `~/.kiro` or `.kiro`.

**Identity.** Hook stdin `session_id` becomes `kiro:<hash>`. The model must pass it explicitly
on writes, because Kiro does not expose it to MCP (`docs/kiro.md:26-35`).

**Delivery.**
- SessionStart registers the session. UserPromptSubmit drains into the prompt context.
- There is deliberately **no Stop hook**: Kiro defines no way for a turn-end hook to hand
  output back to the model, and a drain there would mark messages delivered that the model
  never sees (`docs/kiro.md:37-54`).
- No idle wake.
- **Minimum version:** Kiro CLI 3.0.0 or IDE 1.0.

**Caveat.** If both the workspace and the user hook files exist, the identity is printed twice.

## Qwen Code

**Install.** MCP server in `.qwen/settings.json`, pinned with `CONCORD_AGENT_KIND=qwen`
(`mcp-config.ts:44, 397`). Status reports `action_required` when the file is missing and
`unreadable` when it cannot be parsed (`src/install/adapters/qwen.ts:14-48`).

**Identity.** Qwen has no entry in `SESSION_SOURCES`, so identity probably falls back to an
operator `CONCORD_AGENT_ID` (**inferred**).

**Delivery.**
- No hooks are installed.
- The changelog says "Qwen supports delivery during a turn". From the code, that means the
  agent pulls with MCP `inspect_work` (**inferred**).
- Idle wake is not verified.
- **Minimum version:** 0.26.4 (`harness-config.ts:322-339`, `CHANGELOG.md:284-286`).

## DeepSeek Harness (`dsh`)

**Install.** A native `@deepseek-ai/dsh-mcp-client` row in `$DSH_HOME/cordis.patch.yml`, with
`cwd` and `CONCORD_REPO_ROOT` set to `!!js process.cwd()`. Other patches and `!!js`
expressions are kept and never evaluated (`docs/deepseek.md:8-45`).

**Identity.** None is derived. The MCP initialisation gives no per-agent session or roots, so
the operator sets a unique `CONCORD_AGENT_ID` per `dsh` host. One host is one agent, because
the global plugin shares a single identity across that host's chats (`:47-71`).

**Delivery.**
- `concord inbox register` / `drain` with a 90-second lease that each drain renews.
- Idle wake is not verified. The capability is `pull, busy`.
- **Minimum version:** 0.2.2-rc.1, which also needs Node 24.9 or later (`:73-104`).

## Hermes Agent

**Install.** `$HERMES_HOME/config.yaml` gets `mcp_servers.concord`
(`CONCORD_AGENT_KIND=hermes` only) and one `hooks.pre_llm_call` shell hook,
`concord hook hermes-pre-llm-call`, with a 30 s timeout (`src/install/hermes-config.ts:22-60`).
Hermes asks the user to approve the hook the first time, or the user starts it once with
`hermes --accept-hooks`.

**Identity.**
- Hermes starts MCP servers once per process, from `$HOME`, before any session exists. One
  gateway serves every session, so the server cannot know a session or a project.
- The hook receives the session id on stdin. Concord looks up the session's working
  directory in Hermes's `state.db` (`hermesSessionCwd`).
- On the first turn the hook prints the `agent_id` and `workspace_id` for the model to pass
  (`src/cli/commands/hermes-hooks.ts:18-152`). `HERMES_SESSION_ID` is set for hooks and
  terminals, never for MCP (`identity.ts:43-45`).

**Delivery.**
- At the start of every turn only: Hermes injects the hook's `context` into the user message.
- No mid-turn or idle delivery.
- **Minimum version:** 0.22.5.

**Fails closed.** A missing session, an unrecorded cwd or an unreachable cloud yields no
output, never a guessed workspace (`hermes-hooks.ts:107-127`).

## OpenClaw

**Install.**
- `mcp.servers.concord` in `$OPENCLAW_CONFIG_PATH` or `<state dir>/openclaw.json`. JSON5 is
  rewritten as JSON, so comments are dropped (`docs/openclaw.md:3-21`,
  `src/install/openclaw-config.ts:44-50`).
- `setup --global` adds identity blocks to each agent's workspace `AGENTS.md`, found through
  `openclaw agents list --json`.

**Identity.** Operator-chosen: `agent_id: "openclaw:<id>"` on every write. `resolveActorId`
throws a specific error when it is missing (`identity.ts:319-321`).

**Idle wake: receiver.** `concord adapters openclaw --agent main`
(`src/cli/commands/openclaw-adapter.ts:92-164`):
- It checks `openclaw gateway call health` at start and every 15 s, and stops when the
  Gateway goes away.
- Every second it registers a pull endpoint and receiver lease, then for each pending message
  calls `openclaw gateway call agent --params {agentId, message, idempotencyKey:
  "concord:<msgid>", deliver:false} --json`. It records the returned `runId` as delivered
  (`:32-55`, `src/relay/openclaw-gateway.ts:10-63`).
- The message is a **pointer**: "A Concord message (<id>) is waiting. Call Concord
  inspect_work …". `isBusy()` is always false, because OpenClaw queues the new turn on the
  session lane.
- One receiver runs per agent, workspace and OpenClaw profile, enforced by a claim file keyed
  on the `OPENCLAW_*` env (`openclaw-adapter.ts:57-66`).
- **Minimum version:** none (0.0.0).

**Receipts.** Read only through `inspect_work` or a reply.

## Antigravity (`agy` CLI, IDE)

**Install.**
- `.agents/mcp_config.json` with `CONCORD_AGENT_KIND=antigravity`.
- `.agents/hooks.json` with SessionStart, PreInvocation and Stop, each running
  `concord hook <event> --client antigravity` (`src/install/antigravity-hooks.ts:8-23`).
- `.agents/rules/concord.md` (`trigger: always_on`) and `AGENTS.md`.
- Global equivalents under `~/.gemini/config/`, kept separate from Gemini CLI's
  `~/.gemini/settings.json` (`docs/antigravity.md:13-33`, `index.ts:685-705`).

**Identity.** `ANTIGRAVITY_CONVERSATION_ID` / `_SESSION_ID` in the IDE, or `conversationId` on
hook stdin for headless `agy` (`identity.ts:48-52`).

**Busy.** PreInvocation drains and injects messages as steps (`src/domain/antigravity-monitor.ts:48`).
Stop continues the turn when a message arrived.

**Idle wake.**
- One agent-run background `inbox watch --once`. Only a background command that *completes*
  wakes an idle `agy`; output from one that keeps running does not.
- PreInvocation asks for the monitor again whenever no receiver lease is live
  (`docs/antigravity.md:47-66`).
- **Minimum version:** 1.0.0.

**Caveat.** Under T3, the provider uses T3's own Antigravity sign-in, so it is unverified there.

## Devin CLI

**Install.**
- `.devin/mcp_config.json` (needs v3000.3 or later), `AGENTS.md`, and `.devin/hooks.v1.json`
  with `SessionStart`, `UserPromptSubmit` and `SessionEnd`, each running
  `concord hook devin-*` (`src/install/devin-hooks.ts:6-68`).
- Global mode uses `~/.config/devin/` and the `hooks` key of the user `config.json`
  (`docs/devin-cli.md:6-26`).

**Identity.** The hook payload's `session_id` becomes `devin:<hash>`. Devin also sets
`DEVIN_PROJECT_DIR`.

**Delivery.** UserPromptSubmit returns `hookSpecificOutput.additionalContext`, so messages
arrive at the next prompt. No idle wake.

**Caveats.**
- Hook firing in `devin -p` and in CI is not checked at runtime.
- Cloud Devin is out of scope. Hand it work with `transfer_work`.

## Goose, OpenHands, Aider, generic MCP

- **Goose.**
  - Install: an `extensions.concord-relay` entry in `~/.config/goose/config.yaml`. The file
    is rewritten as YAML, so comments are lost.
  - Identity: `AGENT_SESSION_ID` (`identity.ts:41`).
  - Messaging is "not currently supported", because Concord cannot register a session
    endpoint (`docs/goose.md:7-11`).
  - Minimum version: 1.52.0.
- **OpenHands Agent Server 1.63.**
  - Install: a custom image that adds the `concord_openhands` Python tool. It sets
    `CONCORD_OPENHANDS_CONVERSATION_ID` per conversation
    (`plugin/openhands/concord_openhands.py:53`, `identity.ts:42`).
  - A conversation fork gets its own identity.
  - Delivery: the agent calls `inspect_work` during a turn. An idle conversation waits
    (`docs/openhands.md:61-67`).
- **Aider.** No MCP client. `concord work` runs the tools in-process, the operator sets
  `CONCORD_AGENT_ID`, and `inbox drain` is pull-only. A drain proves the message reached the
  terminal, not that it was read (`docs/aider.md:124-135`).
- **Generic MCP (VS Code, Windsurf, Zed).** A manual entry with an operator
  `CONCORD_AGENT_ID`, plus CLI `register`/`drain` on a 90 s lease. No push
  (`docs/other-mcp-clients.md:33-170`).

---

## Patterns

Concord's harnesses fall into six shapes.

| Pattern | Harnesses | How wake works | Busy signal | Receipt |
|---|---|---|---|---|
| **1. App-server JSON-RPC controller** | Codex | A host process attaches to the harness's own server, resumes the thread, sends `turn/start` or `turn/steer` | Server notifications (`turn/started`, `turn/completed`) | `turn.id`; read from item notifications |
| **2. Launcher wrapper + remote TUI / embedded server** | Codex (`--listen` + `--remote`), Copilot (`--ui-server`), OpenCode (`--session <chosen id>`) | The launcher starts the harness with a control surface on, and passes its address in env. A hook starts the host | Notifications, event stream, or a 1 s poll | Server message id |
| **3. Push-prompt in-process session** | Copilot, OpenCode (and the Cursor/Gemini/Grok bridges the comments mention) | `pushPrompt(text, steer \| inject)` behind one `isBusy()` | Whatever the client tracks | Optional |
| **4. Gateway RPC, no session process** | OpenClaw | A standalone receiver per agent calls `gateway call agent`; the harness queues it | None (always "idle") | `runId` |
| **5. Agent-run monitor** | Claude (plugin monitor), Grok (persistent), Cursor / Gemini / Antigravity (one-shot) | A harness-owned background process prints and exits, or prints a line; the harness turns that into a turn. Reachability is the receiver lease that process heartbeats | None needed: the harness queues it | Read from later hooks and the transcript |
| **6. Hook-only pull fallback** | Codex in Conductor, Kiro, Devin, Hermes, plus every harness when no receiver is live | A hook drains into PostToolUse / Stop / UserPromptSubmit / `pre_llm_call` | n/a | Read from the next hook's transcript, else ✓✓ |

A seventh, the **asyncRewake waiter** (Claude under the SDK), is pattern 5 armed by a hook
instead of by the agent.

### What Axle's `WakeAdapter` would need

Today the trait is `channel()`, `check()`, `turn_state()` and `poke(text) -> PokeOutcome
{Sent, Held, Refused, Failed}` (`axle:src/bridge/wake.rs:45-57`). It lives inside the bridge,
the MCP stdio child, and is built once per bridge (`axle:src/bridge/adapters/mod.rs:17-27`).
The patterns above need these changes:

1. **A long-lived connection, not a stateless poke.** Patterns 1-3 keep a socket open to
   follow turn state, and they end when the harness exits. Add `async fn run(&self,
   events: Sender<AdapterEvent>)`, or a `start()` that returns a handle. Its events would
   be turn changes, closed, and read evidence. Make `turn_state()` authoritative when the
   adapter has a controller. Today the hooks own turn state, and `/v1/turn` would accept
   the adapter's report as exact.
2. **A busy mode.** `poke` is idle-only: Axle's non-goal is "interrupting a busy turn".
   Concord shows that `turn/steer` with `expectedTurnId` and Copilot `mode:"immediate"` are
   safe primitives. Even if Axle keeps the non-goal, the adapter should expose `deliver(text,
   Mode::{Idle, Steer})`, with the router choosing `Idle` only. The adapter must then report
   `Held("busy")` truthfully instead of racing a turn.
3. **Receipts and read evidence.** Extend `PokeOutcome::Sent` to `Sent { receipt:
   Option<String> }` (turn id, message id, run id), and pass a correlation id into
   `deliver`. For Codex this is `clientUserMessageId`. That lets the server move a wake from
   sent to read without a timing guess, the way Concord's `CodexReadTracker` does.
4. **Where the adapter runs.** Patterns 1-3 need the native session or thread id and the
   controller address before the bridge can act.
   - Codex: thread id from SessionStart stdin. Connect through the daemon proxy, or use
     the launcher's URL from env.
   - Copilot: env `COPILOT_AGENT_SESSION_ID` plus the launcher's port.
   - OpenCode: `_meta` on MCP requests.

   Axle already has the right carrier, `~/.axl/sessions/<pid>.wake.json` written by
   `axl hook session-start`. It should become a typed union per channel (`claude-socket
   {socket, token}`, `codex-app-server {url, thread_id}`, `copilot-ui {addr, session_id}`,
   `opencode-api {server?, session_id}`) instead of the Claude-only shape.
5. **Externally reported reachability for monitors (pattern 5).** The bridge cannot poke a
   monitor. The harness's own `axl watch --once` would subscribe to `WakeRequested` for its
   session, print the framed pointer and exit. Liveness becomes a receiver lease renewed by
   that process, not `check()`. This needs a `WakeChannel::Monitor` variant whose `check()`
   reads the lease, and whose `poke()` is a no-op success when a watcher holds it.
6. **One process, many sessions (patterns 4 and 6 with Hermes, OpenClaw, OpenCode's shared
   service, DeepSeek).** Axle's rule "one bridge is one session" breaks here. Either the
   bridge derives a session per request (OpenCode `_meta`), or a hook hands the model an id
   to pass. Axle forbids that ("identity is never a tool argument"), so these harnesses need
   a per-request identity header from the bridge instead. That is a design change, so they
   are rated L.
7. **Single consumer.** When a live adapter holds a session, its hooks should stop
   surfacing the same mail, or mark it as already shown. Concord's Copilot backend returns
   no messages from hooks while a host is live (`copilot-hooks.ts:119-128`). This matters
   less for Axle, whose wake text is a pointer and not the message body.
8. **Embedding-host guards.** Before any controller attaches, add a `codex_thread_hostable`
   check that refuses under `CONDUCTOR_SESSION_ID`. Add a positive marker or opt-in for T3,
   because T3 sets no marker and Concord's guard misses it.

## Recommended order for Axle

1. **Codex: a daemon-proxy adapter, with an `axl codex` launcher as the fallback (M).**
   - Codex is one of Axle's three installed harnesses, and the one with the largest idle
     gap: wake is `none` today.
   - Concord's host answers spike 2 in code: `codex app-server proxy` to the managed
     daemon, `thread/resume`, `turn/start`, `turn/steer` + `expectedTurnId`,
     `clientUserMessageId`, `experimentalApi`, the 0.147 gate, and the Conductor refusal.
   - The launcher (`--listen` + `--remote`) covers machines where the daemon or remote
     control is off.
   - Ship idle `turn/start` only, to match the non-goal, plus the receipt plumbing (trait
     changes 1, 3 and 4).
2. **OpenCode: launcher + `opencode api` (M), and fix identity from `_meta` (S).**
   - Answers spike 3a without pairing or credentials.
   - The identity fix matters on its own: all OpenCode chats probably share one Axle
     session today (**inferred**).
   - Reuses the push-prompt shape from step 1.
3. **Claude Code fallbacks for Agent SDK hosts (S).**
   - Conductor and T3 run Claude through the SDK. Arm an `asyncRewake` waiter at Stop when
     `CLAUDE_CODE_ENTRYPOINT` is `sdk-ts` or `sdk-py`, if the socket is missing there.
   - Add the `AskUserQuestion` PreToolUse drain.
   - Both are hook-only and cheap. They also give Axle a read signal (prompt and transcript
     evidence) that the socket never returns.
4. **GitHub Copilot CLI (L).**
   - New installer and hooks, then a launcher with `--ui-server` and a Content-Length
     JSON-RPC client. Same shape as step 1, so most of the adapter code is reused.
   - Warn about the unauthenticated loopback port.
5. **The monitor family: Gemini, Cursor, Grok, Antigravity (M each, one shared `axl watch`).**
   - One `axl watch --once` / persistent command plus the receiver-lease channel (trait
     change 5) covers all four. After that, each harness is an installer and a
     hook-format renderer.
6. **Hook-only harnesses: Kiro, Devin (M); Hermes (L).**
   - Kiro and Devin deliver at the next prompt, which needs only installers and a
     UserPromptSubmit-style hook. Copy Concord's choice of no Stop drain for Kiro.
   - Hermes needs per-turn identity from the hook (trait change 6).
7. **MCP-only harnesses: Qwen, Goose, DeepSeek (S).**
   - Install the MCP entry and instructions. Mail is read with `fetch_inbox`.
   - Axle's per-bridge identity means no operator id is needed. DeepSeek's one-host, one-agent
     rule still applies (**inferred**).
8. **Gateway and shared-process harnesses: OpenClaw (M), OpenHands (L).**
   - They need the shared-process identity change and a standalone receiver, and both have
     the fewest Axle users (**inferred**).

**Not to port:**
- Concord Cloud's long-poll Codex host. Axle's bridge already reaches a remote server over
  SSE.
- Concord's local-ipc relay socket. Axle's server → SSE → bridge path does the same job
  with no per-session listener.
