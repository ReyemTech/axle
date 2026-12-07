# OpenClaw

The OpenClaw gateway connects to Axle through one `mcp.servers.axle` stdio entry and gets all
[21 tools](../mcp-tools.md). It is **pull only**: no hooks, no wake-up. The agent reads mail
with `fetch_inbox` or `whoami` during a turn.

## Set up

```sh
axl install --harness openclaw
```

It adds `mcp.servers.axle` to the gateway's config file:

- `$OPENCLAW_CONFIG_PATH`, when set;
- otherwise `openclaw.json` in the state directory: `$OPENCLAW_STATE_DIR`, else
  `~/.openclaw` (`~/.openclaw-<profile>` under `$OPENCLAW_PROFILE`, with `$OPENCLAW_HOME` in
  place of your home directory when it is set).

`axl install` finds OpenClaw when that folder exists or `openclaw` is on your `PATH`. A
refresh (`axl install --refresh`) and `axl uninstall` use the file an earlier install
recorded, even if the `OPENCLAW_*` variables changed since.

The file is JSON5. axl edits it in place, so comments, unquoted keys, single quotes and
trailing commas outside the `axle` entry are kept as you wrote them. A
`<file>.axl-backup-<UTC timestamp>` copy is saved before the first change. If the file does
not parse, or its `mcp` or `mcp.servers` is not an object, axl leaves it untouched and
prints the entry to add by hand. An `axle` entry you made yourself is adopted, and
`axl uninstall --harness openclaw` puts it back; otherwise uninstall removes the entry, and
the `mcp` and `servers` objects too when install created them and they are now empty.

The gateway watches `openclaw.json` and reloads it, so a new OpenClaw session picks Axle up.
Axle adds no block to the agents' `AGENTS.md`: the agent gets Axle's instructions from the
MCP server itself.

## Why pull only

OpenClaw's gateway serves every agent. It starts a stdio MCP process per OpenClaw session,
but nothing tells that process which agent or session it serves: there is no per-request
session id in MCP requests and no session variable in its environment. The gateway also
gives Axle no way to start a turn in an idle session. So each bridge is one Axle process
session, and OpenClaw is **pull only**: nothing reserves or wakes it, and mail is read with
`fetch_inbox` inside a turn. `axl status` lists it as "configured, pull only".

Revisit if OpenClaw adds a per-request session id. The gateway call another tool uses to
queue a turn (`openclaw gateway call agent` with a pointer message and an idempotency key)
is recorded in the harness research, but Axle does not build it until then.

## Support

| Install | Hooks | Wake | Delivery | Minimum version |
|---|---|---|---|---|
| `mcp.servers.axle` in `openclaw.json` | none | none (pull only) | `fetch_inbox` inside a turn | none stated |

## Manual setup

```json5
{
  mcp: {
    servers: {
      axle: {
        command: "axl",
        args: ["bridge", "--harness", "openclaw"],
      },
    },
  },
}
```

## Not verified

The working directory the gateway starts the bridge in (which decides the project; set
`AXL_PROJECT` in the gateway's environment if it is wrong) and a live turn reading mail with
`fetch_inbox` have not been checked against a real OpenClaw gateway.
