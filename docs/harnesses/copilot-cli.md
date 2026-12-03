# GitHub Copilot CLI

The GitHub Copilot CLI (`copilot`) gets the stdio bridge, so it has all
[21 tools](../mcp-tools.md), and hooks that surface new mail while it works. Started with
`axl copilot` (Copilot 1.0.100 or newer), the bridge also attaches to the session so mail
from the owner can reach a running turn.

## Set up

```sh
axl install --harness copilot
```

Run it with no `--harness` to configure every harness it finds (a `~/.copilot` directory or
a `copilot` on the `PATH`). Under `$COPILOT_HOME` (default `~/.copilot`) it writes:

- `mcp-config.json`: the `mcpServers.axle` local server, `axl bridge --harness copilot`,
  with `tools: ["*"]`. Your other servers, comments and key order stay as they were;
- `hooks/axle.json`: a hooks file of Axle's own (`version: 1`) for `sessionStart`,
  `postToolUse` and `agentStop`, each running `axl hook <event> --harness copilot` with a
  10-second timeout. Your other files in `hooks/` are not touched;
- `copilot-instructions.md`: the short instructions block between `# >>> axle >>>` and
  `# <<< axle <<<` markers (Copilot's user-level instructions).

A `<file>.axl-backup-<UTC timestamp>` copy of each existing file is saved first. A
`mcp-config.json` that is not valid JSON, or whose `mcpServers` is not an object, is never
rewritten: install prints the exact snippet to add by hand. A hand-made `axle` server entry,
or a hand-made `hooks/axle.json`, is adopted. `axl uninstall --harness copilot` removes the
server entry and the block, and deletes `hooks/axle.json`. Repository files
(`.github/mcp.json`, `.github/copilot-instructions.md`) are left alone.

Start Copilot in a repository and ask it to call `whoami`. The agent shows up as
`<project>/<host>/copilot`.

## Works today

| Area | Status |
|---|---|
| Install | `axl install --harness copilot` (bridge, hooks file, instructions) |
| Identity | One bridge per Copilot process; Copilot's session id from `COPILOT_AGENT_SESSION_ID` and the hook's `sessionId` |
| Mail | At session start, after tool calls and before stopping, through the hooks |
| Busy and idle | Hooks (`postToolUse` busy, `agentStop` idle); with `axl copilot`, Copilot's own `session.event` stream |
| Wake | `none` for now (below): mail waits for the next turn |

- All MCP tools: messages, tasks, claims, leases, the plan gate.
- Presence and lease renewal through the bridge's heartbeat.
- Project detection from `AXL_PROJECT`, a `.axl` file or the git origin.
- At session start (`sessionStart`), the Axle rules, a status line of what the session
  holds, and unread mail, as `additionalContext`. After `/resume`, a short pointer replaces
  the rules.
- After each tool call (`postToolUse`), new mail as `additionalContext`.
- Before the agent stops (`agentStop`), urgent mail as `decision: "block"` with the mail as
  the `reason`, which keeps the turn going once. Axle's loop guard (`stop_hook_active`)
  never blocks twice in a row.
- Token usage is not reported for Copilot yet.

Hooks fail open: an Axle outage, a missing token or a slow server never blocks Copilot.

### Claude Code hooks inside Copilot

Copilot also runs a project's `.claude/settings.json` hooks. When `COPILOT_AGENT_SESSION_ID`
is set (Copilot sets it for its hooks, shell commands and MCP servers), Axle's Claude Code
hook stays silent, so the Copilot session is not registered a second time as Claude Code.
A Claude Code started from inside a Copilot shell inherits that variable, and its Axle hooks
are silent too.

## Waking an idle session

```sh
axl copilot [copilot args…]
```

On Copilot 1.0.100 or newer, `axl copilot` starts `copilot --ui-server --port <free port>
[copilot args…]` with `AXL_COPILOT_SERVER=127.0.0.1:<port>`. Copilot opens a JSON-RPC
server beside its TUI and passes the variable on to its hooks and to the bridge:

1. Each hook records the server and Copilot's session id as a `copilot-ui` record in
   `~/.axl/sessions/<pid>.wake.json` (mode 0600), so `/resume` and `/new` move it to the
   session on screen. Until a hook has run, the bridge uses its own `AXL_COPILOT_SERVER`
   and `COPILOT_AGENT_SESSION_ID`.
2. The bridge connects over loopback TCP (JSON-RPC 2.0, `Content-Length` framing), sends
   `connect { token: null, supportedTaskKinds: [] }` and `session.resume { sessionId }`.
3. It follows `session.event`: `user.message` and `assistant.turn_start` mean busy,
   `session.idle` means idle, and sends that turn state with its heartbeat.
4. An idle session gets `session.send { sessionId, prompt, mode: "enqueue" }`, which starts
   a turn.
5. A running turn gets `mode: "immediate"` only for a wake the server allows to steer: mail
   from the human, or a review or CI wake on a task the session owns. Any other wake (peer
   mail, routed work) waits until the turn ends, then starts one (at most 15 minutes; after
   that it is reported `held`). An `immediate` that loses a race with the turn's end starts
   a turn instead, once.

**Not wakeable yet.** The server stores a session's wake channel in a column that does not
accept `copilot-ui` yet; a store change that adds it is queued. Until it lands, the bridge
reports `wake: none` even while it is attached, so the server never sends Copilot a wake,
and mail waits for the next turn through the hooks. The turn state from step 3 is already
reported.

It fails closed: below 1.0.100, an unreadable version, no recorded server, an address that
is not loopback, a failed handshake, or a server that does not know a method all mean
`wake: none`. On an older Copilot, `axl copilot` starts plain `copilot` and says why.

**The server has no authentication.** It listens on `127.0.0.1` only, but any local user
could drive the session while it runs. `axl copilot` says so when it starts. On a shared
machine, run plain `copilot`, which still gets mail through the hooks.

`--ui-server` and `--port` are refused by `axl copilot`, since it owns them.

## Manual setup

Create a token on the server and put it in `~/.axl/token` on this machine (`axl login <url>`
does both steps, or see [getting started](../getting-started.md)). Then add the bridge to
`~/.copilot/mcp-config.json`:

```json
{
  "mcpServers": {
    "axle": {
      "type": "local",
      "command": "/path/to/axl",
      "args": ["bridge", "--harness", "copilot"],
      "tools": ["*"]
    }
  }
}
```

and the hooks to `~/.copilot/hooks/axle.json`:

```json
{
  "version": 1,
  "hooks": {
    "sessionStart": [{ "type": "command", "bash": "/path/to/axl hook session-start --harness copilot", "timeoutSec": 10 }],
    "postToolUse": [{ "type": "command", "bash": "/path/to/axl hook post-tool-use --harness copilot", "timeoutSec": 10 }],
    "agentStop": [{ "type": "command", "bash": "/path/to/axl hook stop --harness copilot", "timeoutSec": 10 }]
  }
}
```
