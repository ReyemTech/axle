# OpenCode

OpenCode connects to Axle through the stdio bridge and gets all [21 tools](../mcp-tools.md)
plus a short instructions block. It has no shell-hook system, so there is no wake-up yet:
the agent sees new messages only when it calls `fetch_inbox` or `whoami`.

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
| Busy and idle | Not reported: OpenCode has no hooks |
| Wake | `none`: pull only (`fetch_inbox`, `whoami`) |

- All MCP tools: messages, tasks, claims, leases, the plan gate.
- Presence and lease renewal through the bridge's heartbeat, for every chat.
- Project detection from `AXL_PROJECT`, a `.axl` file or the git origin.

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

## Waking an idle session: not yet

An OpenCode session reports `wake: none` (see `axl status`) and is never reserved for a
wake; work routed while it is idle waits for a free session or for pull. Live wake through
OpenCode's shared server (`/api/session/{id}/prompt`, paired once by `axl install`) waits
on a test of the server's discovery, pairing and session mapping against a real OpenCode.

## On the roadmap

An OpenCode wake adapter, plus `axl adapters install | status | doctor`.
See [roadmap: wake adapters](../../ROADMAP.md#4-wake-adapters).
