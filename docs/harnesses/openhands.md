# OpenHands

OpenHands (Agent Canvas, with its Agent Server, or the OpenHands SDK) connects to Axle's
HTTP [`/mcp`](../http-api.md#mcp) endpoint directly: no bridge, no local `axl` process, no
image changes. It gets all [21 tools](../mcp-tools.md). The agent reads mail with
`fetch_inbox` or `whoami` during a turn. Project hooks can also surface Axle context during
a turn when they can identify a matching bridge session; see [Hooks](#hooks).

Every conversation of one Canvas / Agent Server shares **one** Axle session over HTTP
(live-tested with Agent Server 1.66.0 and Agent Canvas 1.48.0: two conversations showed up
as the same session, not one session per conversation). So mail, task claims and turn state
are shared across those conversations: what one conversation reads with `fetch_inbox` is
read for all of them, and a task one claims is held by all of them. Where that matters, use
one conversation per agent.
Each hook process still receives a distinct `OPENHANDS_SESSION_ID` for its conversation.
Axle does not treat that hook id as the shared HTTP MCP session id.

## Set up

```sh
axl install --harness openhands
```

axl does **not** write OpenHands' settings. It checks them and, until an `axle` server is
there, prints the entry to add (and exits 1, as for any manual step). Once the entry is
there, `axl install` reports OpenHands as already configured and `axl status` lists it as
"configured, pull only".

Why axl does not edit the file: OpenHands keeps MCP servers in
`agent_settings.mcp_config` of `settings.json` in `$OH_PERSISTENCE_DIR` (default
`~/.openhands/`), and that file belongs to the Agent Server. It carries a schema version the
server migrates, the server rewrites it whole on every settings save under its own lock, and
it encrypts every MCP header and env value under `OH_SECRET_KEY` when it saves. An entry axl
wrote could be lost to the next save from a running server, and would come back encrypted,
so axl could not recognise it as its own. The supported ways in are the Canvas and the
Agent Server's API, below.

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

`axl install --harness openhands` prints these values filled in for the server this machine
is connected to, including `X-Axl-Scope` when you chose a scope. With a scope chosen, the
entry must send that header (a token granted several scopes is refused without it); when the
Canvas has encrypted its value, axl cannot compare it and says so. The entry is for the whole
machine, so a repository's `axl scope bind` does not change it; for another server or scope
run `axl --server <name> install --harness openhands` (or `axl --scope <name> …`).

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

## Docker networking

When OpenHands runs in Docker and Axle runs on the host's loopback (`127.0.0.1:7420`, the
default), `127.0.0.1` inside the container is the container itself. Use
`http://host.docker.internal:7420/mcp` as the URL. On Linux, start the container with
`--add-host host.docker.internal:host-gateway`, and bind Axle to an address the container
can reach (`AXL_BIND`, see [configuration](../configuration.md)); Docker Desktop on macOS
and Windows forwards `host.docker.internal` to the host already. `axl install` and
`axl status` accept either URL. `/mcp` has no `Host` allowlist (every request carries a
token), so the different host name is not refused.

## Uninstall

`axl uninstall` leaves OpenHands' settings alone, since axl never wrote them. While an
`axle` server is still there, it says so: delete it in the Canvas (Customize → MCP Servers)
or with `DELETE /api/settings/mcp/axle`. To cut OpenHands off at once, revoke the token it
uses.

## Hooks

OpenHands project hooks can run `axl hook <event> --harness openhands` for `session-start`,
`user-prompt-submit`, `post-tool-use` and `stop`. The adapter translates OpenHands' snake_case
payload and returns `additionalContext` and `decision` in the top-level fields OpenHands
reads. The hooks are configured in the project's `.openhands/hooks.json`; `axl install`
does not edit that file.

In the live Agent Canvas check, SessionStart, PostToolUse and Stop fired. UserPromptSubmit
fired only for follow-up prompts, not the first prompt. Stop supplied
`metadata.reason: "agent_finished"`. PostToolUse fired for `finish`, but not for the MCP
`whoami` call, so it does not provide a reliable signal for MCP tool activity.

The hook selects a bridge session by the exact `OPENHANDS_SESSION_ID`, never by the shared
Agent Server process id. Canvas's HTTP MCP connection currently reuses one Axle session
across conversations, so Axle cannot safely associate that MCP session's activity or mail
with the per-conversation hook id. The hook will not guess or bind to whichever conversation
ran most recently. **With the recommended HTTP-only setup, hooks cannot surface session mail:**
there is no matching local per-conversation bridge session. Hooks can surface mail only when
such a bridge session exists. A per-conversation stdio bridge may provide that mapping, but
the bridge path has not been tested and is not currently documented as working. OpenHands
has no wake path, so idle conversations are not woken; use `fetch_inbox` during a turn.

## Support

| Install | Hooks | Wake | Delivery | Minimum version |
|---|---|---|---|---|
| `axle` server in the Canvas or `mcp_config`, over HTTP `/mcp` (added by hand) | project hooks run, but HTTP-only hooks cannot surface mail | none | `fetch_inbox` inside a turn | Agent Server / SDK 1.63 |

## Not verified

The hook events and payload fields above were checked in Agent Canvas 1.48.0 with
Agent Server / SDK 1.66.0. The stdio bridge path and per-conversation hook-to-MCP session
mapping remain unverified. The settings format, `${AXL_TOKEN}` expansion and API routes
come from the OpenHands source (Agent Canvas and `software-agent-sdk`, read 2026-12-06).
