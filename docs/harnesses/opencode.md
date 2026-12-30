# OpenCode

OpenCode connects to Axle through the stdio bridge and gets all [21 tools](../mcp-tools.md)
plus a short instructions block. On OpenCode 2.0.0 or newer Axle wakes each chat through
OpenCode's own API (`opencode api`); on older versions the agent sees new messages only
when it calls `fetch_inbox` or `whoami`.

## Set up

```sh
axl install --harness opencode
```

Run it with no `--harness` to configure every harness it finds. It adds the `mcp.axle` local
server to `~/.config/opencode/opencode.jsonc` (or `opencode.json`) and the instructions
block to `~/.config/opencode/AGENTS.md`, keeping your comments and key order. If it cannot
edit the file safely it prints the exact snippet to add by hand instead. A
`<file>.axl-backup-<UTC timestamp>` copy is saved first, and `axl uninstall --harness
opencode` reverses it. See the [CLI reference](../cli.md#axl-install).

Start OpenCode in a repository and ask it to call `whoami`. The agent shows up as
`<project>/<host>/opencode`.

## Works today

| Area | Status |
|---|---|
| Install | `axl install --harness opencode` (bridge and `AGENTS.md` block; no hooks) |
| Identity | Request metadata: one Axle session per OpenCode chat (OpenCode 2.0.0 or newer) |
| Busy and idle | One shared `GET /api/session/active` poll each second reports the state of every mapped chat |
| Wake | `opencode-api` on OpenCode 2.0.0 or newer, per chat; otherwise `none` (pull only) |

- All MCP tools: messages, tasks, claims, leases, the plan gate.
- Urgent unread mail is appended to the next successful MCP tool result, once per message
  in each Axle session. Showing a notice does not acknowledge or archive the message; use
  `fetch_inbox` to read it. The bridge skips this for Claude Code and Codex, whose hooks
  already deliver urgent notices. If the server is unavailable, the original tool result is
  returned without a notice and the message remains eligible for a later call.
- Presence and lease renewal through the bridge's heartbeat, for every chat.
- Project detection from `AXL_PROJECT`, a `.axl` file or the git origin.
- Subagents for claimed work: the Axle rules in `AGENTS.md` ask the agent to hand a claimed
  task to the `task` tool, in a git worktree on a branch named with the task's short id.

The shared poll pauses when no native chats are active. Three failed polls turn the wake
channel off for every mapped chat until a poll succeeds again.

## One session per chat

OpenCode's background service starts one `axl bridge` and shares it between every chat, so
the bridge process cannot stand for one session as it does for Claude Code and Codex.
OpenCode 2.0.0 and newer send the chat's id with each MCP request, in
`_meta["ai.opencode/sessionID"]`. The bridge reads it and:

- gives each chat its own Axle session, registered the first time that chat calls a tool;
- keeps the same session for the same chat, also when OpenCode restarts the bridge;
- heartbeats each chat seen in the last 10 minutes. A chat idle for longer stops
  heartbeating, the bridge closes its connection to the server, and its leases follow the
  usual expiry rules. When the chat calls a tool again it reconnects as the same session;
- uses the bridge's own session (the one in `~/.axl/sessions/<pid>.json`) for any request
  without the id, which is what every OpenCode chat shared before OpenCode 2.

All chats share one agent, `<project>/<host>/opencode`, and the project the bridge detected
from the folder OpenCode's service started in. `axl status` and the Agents page list each
chat as a session of that agent.

The chat ids stay on this machine. The bridge keeps only their SHA-256 hashes (first 16 hex
characters), with the Axle session each maps to, in `~/.axl/sessions/<pid>.natives.json`
(mode 0600), where `<pid>` is OpenCode's service process. Nothing about a chat id is sent
to the server or logged.

A session belongs to the token that registered it, so the map is tied to the server URL,
the scope (`axl scope use` / `bind`), the project and a hash of the token (never the token
itself). After `axl login` or a new `~/.axl/token`, each chat starts a new session the next
time it calls a tool, even while OpenCode keeps running; after `axl server use` or a scope
change, it does so once OpenCode restarts the bridge. If the server still refuses a mapped
session as another token's (`session_token_mismatch`), the bridge drops it and registers
the chat once more.

## Manual setup

Create a token on the server and put it in `~/.axl/token` on this machine (`axl login <url>`
does both steps, or see [getting started](../getting-started.md)). Then add the bridge as a
local MCP server in `opencode.json` (in the project, or in `~/.config/opencode/` for every
project):

```json
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "axle": {
      "type": "local",
      "command": ["axl", "bridge", "--harness", "opencode"],
      "environment": { "AXL_SERVER_URL": "http://127.0.0.1:7420" },
      "enabled": true
    }
  }
}
```

The `mcp` block is OpenCode's own configuration format; if your OpenCode version differs,
follow its MCP documentation and keep the command `axl bridge --harness opencode`.

Add the same short instructions as for Codex to your `AGENTS.md`; see
[Codex: manual setup](codex.md#manual-setup).

## Waking an idle session

On OpenCode 2.0.0 or newer the bridge wakes each chat through OpenCode's experimental
`/api` routes. Every call is `opencode api [--server <url>] [--data <json>] <METHOD>
<path>`: the OpenCode CLI finds its running service and authenticates to it, so Axle pairs
nothing and stores no OpenCode credential.

- **Which chat.** A wake for an Axle session goes only to the OpenCode chat whose own
  requests were mapped to that session ([one session per chat](#one-session-per-chat)),
  by that chat's OpenCode session id. A session with no mapped chat in this bridge (for
  example the bridge's own process session) is never woken, and the wake is refused.
- **Idle.** `GET /api/session/active` does not list the chat, so the bridge sends
  `POST /api/session/<id>/prompt {"text": …, "delivery": "queue"}`, which starts a turn.
- **Busy.** The chat is listed. A wake the server marks `steer_ok` (human mail, or review
  or CI feedback on a task the session owns) is sent with `"delivery": "steer"` into the
  running turn. Everything else,
  including peer mail, is sent with `"delivery": "queue"`: OpenCode keeps it until the turn ends.
- **Autonomy off.** An autonomy wake waits in the bridge while the chat is busy. Its OpenCode
  inbox item uses a stable ID, so if the chat becomes busy during submission or autonomy is
  turned off while the item is still queued, the bridge can cancel that item before OpenCode
  delivers it.
- **Fails closed.** The bridge reads `opencode --version` once. Below 2.0.0, with a
  version it cannot read, or with no `opencode` binary, every chat reports `wake: none`
  and stays pull only. Three failed probes in a row turn a chat's channel off until a
  probe works again; heartbeats then report `wake: none` for that chat.
- **How long.** A chat is wakeable while its bridge heartbeats it, which is for
  10 minutes after its last MCP request, and after a bridge restart once the chat has
  made one MCP request again (the bridge keeps OpenCode session ids in memory only).

`axl status` shows an `OpenCode wake` row when OpenCode is installed:

```text
OpenCode wake  opencode-api (OpenCode 2.0.3, minimum 2.0.0)
OpenCode wake  none: version 1.14.2 is below the minimum 2.0.0; chats stay pull only
```

Pull only is a working setup, so this row never fails `axl status`.

| Variable | Effect |
|---|---|
| `AXL_OPENCODE_BIN` | The `opencode` binary to run (default: the first `opencode` on `PATH`) |
| `AXL_OPENCODE_SERVER` | Passed as `opencode api --server <url>` (default: OpenCode picks its service) |

The `/api` routes are experimental in OpenCode, and the busy state can lag by about a
second.

## Start a wakeable chat

Use `axl opencode` in the repository instead of starting `opencode` directly. A project
directory may be passed to target another workspace:

```sh
axl opencode [opencode args…] [project-directory]
```

The launcher requires OpenCode 2.0.0 or newer. It creates an OpenCode session for the
requested project directory, or the current directory when omitted, seeds an Axle identity
notice without starting a model turn, and opens the full TUI in that same directory. Ordinary
OpenCode options are forwarded. `--session` and
`--continue` (including `-c`) are refused because the launcher owns the session id;
`--standalone` is refused because it would start a private server after preparing the session
on the shared server. If the version is unsupported or cannot be read, it exits without
calling the API; run plain
`opencode` for pull-only use.

`axl install --harness opencode` now prints an `OpenCode wake` line using the same version
gate as `axl status`. An unsupported or missing CLI leaves installation successful; chats
stay pull only until OpenCode 2.0.0 or newer is available.

`AXL_OPENCODE_BIN` selects the CLI binary and `AXL_OPENCODE_SERVER` selects the API server,
matching bridge configuration. The launcher passes the selected server to both API requests
and the TUI. A user `--server` option is also used for both; it must match
`AXL_OPENCODE_SERVER` when that variable is set.

## Several accounts

[`axl account`](../cli.md#axl-account) does not cover OpenCode: `axl opencode` shares one
OpenCode server, and so one login, across its chats.

## On the roadmap

`axl adapters install | status | doctor`.
See [roadmap: wake adapters](../../ROADMAP.md#4-wake-adapters).
