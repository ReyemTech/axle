# OpenHands

`axl install --harness openhands` writes an Axle plugin into OpenHands' plugin folder.
OpenHands (Agent Canvas with its Agent Server, or the OpenHands SDK) loads it into every
conversation. Each conversation gets:

- **Its own Axle session.** The plugin's stdio MCP server, `axl bridge --harness openhands`,
  starts once per conversation as its own process. All [MCP tools](../mcp-tools.md) work.
- **Mail through hooks.** SessionStart, UserPromptSubmit and Stop run
  `axl hook <event> --harness openhands`. They put new mail in front of the agent at a
  follow-up prompt and when a turn ends.
- **Axle's instructions** as the `axle` skill.

OpenHands has no wake path, so an idle conversation is not woken. Mail waits for the next
prompt or the end of the next turn. `axl status` lists OpenHands as "configured, mail through
its hooks (never woken when idle)".

## Set up

```sh
axl install --harness openhands
```

A plain `axl install` does the same when it finds `~/.openhands`, `agent-canvas` or
`openhands`. Then start a new conversation. A conversation that is already running loads
plugins only when it starts.

The plugin goes to `~/.openhands/plugins/axle/`, or to `$OH_PERSISTENCE_DIR/plugins/axle/`
when that variable is set:

| File | What it holds |
|---|---|
| `.plugin/plugin.json` | name `axle`, version = the axl version |
| `.mcp.json` | the stdio server `axle`: the `axl` path, `bridge --harness openhands` |
| `hooks/hooks.json` | SessionStart, UserPromptSubmit and Stop, each `axl hook <event> --harness openhands` |
| `skills/axle/SKILL.md` | Axle's instructions |
| `.plugin/axl-written.json` | a hash of what axl last wrote to each file above, so axl can tell your edits from its own |

All five files are recorded in the install manifest. `axl upgrade`, or
`axl install --refresh`, rewrites them in the folder they were installed to, even if
`$OH_PERSISTENCE_DIR` has changed since. A file whose content still matches the hash axl recorded is
rewritten without a backup. A file you changed is first copied to
`axle-plugin.axl-backup-<time>/`, beside `plugins/`. OpenHands loads every folder under
`plugins/`, so axl never leaves a backup there.

axl never writes OpenHands' `settings.json`. When it finds the [HTTP fallback](#http-fallback)
`axle` entry there as well, install prints a note and `axl status` adds "an HTTP `axle` entry
is also in settings.json". With both in place, each conversation sees two Axle servers:
its own session and one session shared over HTTP. Remove the HTTP entry unless you need it.

## Sessions and hooks

The Agent Server starts the plugin's MCP server once per conversation, with the
conversation's workspace as its working folder. So every conversation is its own Axle
session, with its own inbox, task claims and turn state.

The hooks do not run as children of that MCP server. They run under the Agent Server
itself, so the usual rule (a hook finds its bridge among its parent processes) does not
work. They get `OPENHANDS_SESSION_ID` (the conversation id) and `OPENHANDS_PROJECT_DIR`. The
MCP server gets neither: its environment names no conversation. So the two are paired by
workspace.

### The pairing rule

- **The bridge** (`--harness openhands`) records its canonical working folder in its
  session file (`~/.axl/sessions/<pid>.json`, field `workspace`). Unlike other harnesses,
  `<pid>` is the bridge's own pid, not its parent's: one parent may start the bridges of
  several conversations, and each keeps its own file and companions.
- **The first hook of a conversation** (its SessionStart) leaves a marker,
  `~/.axl/sessions/openhands/<conversation id>.first`, listing the conversation's
  workspaces. Its time is when the conversation began. OpenHands runs SessionStart while it
  loads plugins, before the agent and its MCP server start, so the conversation's own bridge
  always starts after the marker. A SessionStart of a conversation that no live bridge is
  bound to (a conversation resumed after its bridge went away) writes the marker again.
  Markers are pruned after 30 days.
- **Each hook** then looks at the live `openhands` session files, in this order:
  1. **Already pinned.** A bridge pinned to this conversation id is used. A bridge pins to
     a conversation in one of two ways: an earlier hook pinned it, or the bridge recorded the
     id from its own environment. If two bridges are pinned to the same id, the hook cannot
     choose.
  2. **One free bridge.** The hook looks for bridges that are pinned to nothing, are in this
     conversation's workspace (`OPENHANDS_PROJECT_DIR` or the hook's own working folder,
     canonicalized), and started at or after the conversation's marker. If there is exactly
     one, and no other conversation could own it, the hook pins it to this conversation and
     uses it. Another conversation could own the bridge when its marker lists the bridge's
     workspace, it is bound to no live bridge, and its marker was written at or before the
     bridge started and less than 15 minutes before. The pin is the file
     `<pid>.<session>.openhands-pin`, created exclusively, so only one conversation can win
     it, and it is final.
  3. **Otherwise nothing.** If no bridge matches, or more than one does, the hook prints
     nothing and exits 0. That conversation reads mail with `fetch_inbox` instead.

In practice:

- SessionStart is always silent, because the bridge is not up yet. The first hook to pin is
  usually the Stop at the end of the first turn.
- A second conversation opened later in the same workspace pairs with its own bridge. The
  first conversation's bridge is already pinned, and it started before the second
  conversation's marker.
- Two conversations opened in the same workspace close together (the second begins before
  the first's bridge is up) could each own the first bridge. Neither takes it, so both stay
  silent while those bridges run (a new conversation pairs normally). Each still has its
  own session and reads mail with `fetch_inbox`.
- A conversation that ended before its bridge came up does not block bridges that start
  more than 15 minutes after it began.
- The hook never takes identity from a tool argument. It only reads the files above and its
  own environment.

The adapter translates OpenHands' snake_case payload (`event_type`, `session_id`,
`working_dir`, `metadata.reason`). It returns `additionalContext`, `decision` and `reason`
in the top-level fields OpenHands reads.

### Claude Code as the Canvas agent

When the Canvas agent is Claude Code over ACP, Claude Code loads your own Claude Code
config. If you installed Axle for Claude Code, its hooks fire inside the conversation too.
The Agent Server sets `OH_INTERNAL_SERVER_URL` in its environment at startup, and every
process it starts inherits it, including the ACP agent and that agent's hooks.

So a Claude Code hook that sees `OH_INTERNAL_SERVER_URL` stays silent while the OpenHands
plugin is installed (`plugins/axle/.plugin/plugin.json` exists). The plugin's hooks deliver
the mail, so it is not shown twice. Without the plugin, the Claude Code hook keeps working,
because it is then the only way mail is delivered.

Claude Code's own `axle` MCP server can still start in that conversation. The agent then
sees two `axle` tool sets: the plugin's and Claude Code's. Each is its own Axle session.
Prefer the plugin's tools, or turn off the Claude Code plugin for the account the Canvas
runs. The asyncRewake waiter of Claude Code's Stop hook is not silenced: it can only wake
the Claude Code session, not the OpenHands one.

## HTTP fallback

Use this when `axl` cannot run where the Agent Server runs: a remote Agent Server, or one in
Docker without `axl` in the image. OpenHands then connects to Axle's HTTP
[`/mcp`](../http-api.md#mcp) endpoint directly. It has no bridge, no hooks and no local
`axl` process.

Over HTTP, every conversation of one Agent Server shares **one** Axle session. This was
live-tested with Agent Server 1.66.0 and Agent Canvas 1.48.0: two conversations showed up as
the same session. So mail, task claims and turn state are shared: what one conversation reads
with `fetch_inbox` is read for all of them. The fallback is pull only.

axl does not write this entry. OpenHands keeps MCP servers in `agent_settings.mcp_config`
of `settings.json`, and that file belongs to the Agent Server:

- it carries a schema version that the server migrates;
- the server rewrites the whole file on every settings save, under its own lock;
- on save, it encrypts every MCP header and env value under `OH_SECRET_KEY`.

An entry axl wrote could be lost to the next save from a running server. It would also come
back encrypted, so axl could not tell it was its own. Add it in the Canvas or through the
Agent Server's API instead, as described below. `axl status` lists OpenHands as configured
as soon as the plugin is installed. It never requires the HTTP entry.

### In Agent Canvas

1. **Customize → MCP Servers → add a custom server.** Name it `axle`.
2. Server type **SHTTP**, URL `<your Axle server>/mcp`, for example
   `http://127.0.0.1:7420/mcp`.
3. Auth **Header**, with these headers (one `Name=value` per line):

   ```text
   Authorization=Bearer ${AXL_TOKEN}
   X-Axl-Harness=openhands
   X-Axl-Host=<this machine's name>
   ```

4. Save this machine's Axle token as an OpenHands **secret** named `AXL_TOKEN`. The token is
   the contents of `~/.axl/token` (`~/.axl/tokens/<server>` for a named server); copy it from
   the file yourself, axl never prints it.

At the start of each conversation the Agent Server replaces `${AXL_TOKEN}` with the
conversation's secret of that name, else with `AXL_TOKEN` from its own environment. So
setting `AXL_TOKEN` in the Agent Server's environment works too, and the token never sits in
the MCP entry itself.

Use the URL of the server this machine is connected to (`axl status` shows it). If you
chose a scope, also send `X-Axl-Scope=<scope>`: a token granted several scopes is refused
without it. The entry is for the whole Agent Server, so a repository's `axl scope bind` does
not change it.

Optional headers: `X-Axl-Project: <project key>` (such as `github.com/acme/web`) pins
OpenHands to one project, as `AXL_PROJECT` does for the bridge. See the
[identity headers](../http-api.md#identity-headers).

### Through the Agent Server API

```sh
curl -X POST "$AGENT_SERVER/api/settings/mcp/axle" \
  -H 'Content-Type: application/json' \
  -H "X-Session-API-Key: $OH_SESSION_API_KEY" \
  -d '{"transport": "streamable-http",
       "url": "http://127.0.0.1:7420/mcp",
       "headers": {"Authorization": "Bearer ${AXL_TOKEN}",
                   "X-Axl-Harness": "openhands",
                   "X-Axl-Host": "my-mac"}}'
```

Leave out `X-Session-API-Key` when the Agent Server has no session keys. The single quotes
keep `${AXL_TOKEN}` literal for OpenHands to expand. Add the secret the same way
(`PUT /api/settings/secrets`) or in the Canvas.

### With the SDK

```python
mcp_config = {"mcpServers": {"axle": {
    "transport": "streamable-http",
    "url": "http://127.0.0.1:7420/mcp",
    "headers": {"Authorization": "Bearer ${AXL_TOKEN}", "X-Axl-Harness": "openhands"},
}}}
```

### Docker networking

When OpenHands runs in Docker and Axle runs on the host's loopback (`127.0.0.1:7420`, the
default), `127.0.0.1` inside the container is the container itself. Use
`http://host.docker.internal:7420/mcp` as the URL. On Linux, start the container with
`--add-host host.docker.internal:host-gateway`, and bind Axle to an address the container
can reach (`AXL_BIND`, see [configuration](../configuration.md)); Docker Desktop on macOS
and Windows forwards `host.docker.internal` to the host already. `/mcp` has no `Host`
allowlist (every request carries a token), so the different host name is not refused.

## Uninstall

`axl uninstall` deletes the plugin's files and then its folder. If you changed a file,
it is first copied to `axle-plugin.axl-backup-<time>/` beside `plugins/`. A folder that still
holds files of your own stays.

The HTTP fallback entry in `settings.json` is left alone, since axl never wrote it. While it
is there, uninstall says so. Delete it in the Canvas (Customize → MCP Servers) or with
`DELETE /api/settings/mcp/axle`.

## Support

| Install | Hooks | Wake | Delivery | Minimum version |
|---|---|---|---|---|
| Plugin in `~/.openhands/plugins/axle/` (`axl install`) | SessionStart, UserPromptSubmit, Stop; paired with the conversation's bridge by workspace | none | the hooks, at a follow-up prompt and at the end of a turn; `fetch_inbox` | Agent Server / SDK 1.66, Agent Canvas 1.48 (as tested) |
| HTTP fallback: an `axle` server in `mcp_config`, added by hand | none | none | `fetch_inbox` inside a turn | Agent Server / SDK 1.63 |

The plugin needs the SDK's local plugin discovery (`openhands.sdk.plugin.discovery`). It
loads every folder in `~/.agents/plugins` and `<persistence dir>/plugins`, plus the
workspace's `.agents/plugins` and `.openhands/plugins`. The SDK source does not say which
release introduced it. 1.66 is the oldest version tested.

## What was verified

These were checked live with Agent Canvas 1.48.0 and Agent Server / SDK 1.66.0, with the
Canvas agent being **Claude Code over ACP**, using a probe plugin in the same layout:

- a local plugin loads from the plugin folder;
- its stdio MCP server starts once per conversation, as a separate process, in the
  conversation's workspace, with no conversation id in its environment;
- hooks run under the Agent Server, with `OPENHANDS_SESSION_ID`, `OPENHANDS_PROJECT_DIR` and
  `PLUGIN_ROOT`;
- SessionStart runs before the MCP server starts;
- UserPromptSubmit fires on follow-up prompts, but not on the first one;
- top-level `additionalContext` reaches the agent;
- Stop carries `metadata.reason`.

**Not verified:**

- the native OpenHands agent, which is not an ACP agent;
- the Axle plugin itself, end to end, in a live Canvas;
- a Docker or remote Agent Server with the plugin.

The settings format, the `${AXL_TOKEN}` expansion and the API routes of the HTTP fallback
come from the OpenHands source (Agent Canvas and `software-agent-sdk`, read 2026-12-06).
