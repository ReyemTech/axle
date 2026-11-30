# Qwen Code

Qwen Code connects to Axle through the stdio bridge and gets all [21 tools](../mcp-tools.md)
plus a short instructions block. It is **pull only**: there are no hooks and no wake-up, so
the agent sees new messages only when it calls `fetch_inbox` or `whoami` during a turn.

## Set up

```sh
axl install --harness qwen
```

It adds the `mcpServers.axle` server to `~/.qwen/settings.json` and the instructions block
to `~/.qwen/QWEN.md`, keeping your comments and key order. If it cannot edit the file
safely it prints the exact snippet to add by hand instead. A
`<file>.axl-backup-<UTC timestamp>` copy is saved first, and `axl uninstall --harness qwen`
reverses it. See the [CLI reference](../cli.md#axl-install).

Start Qwen Code in a repository and ask it to call `whoami`. The agent shows up as
`<project>/<host>/qwen`.

## Identity

Qwen starts one bridge process per session, so each chat is its own Axle session (inferred
from the harness, not yet confirmed against a real Qwen; see "Not verified").

## Support

| Install | Hooks | Wake | Delivery | Minimum version |
|---|---|---|---|---|
| `~/.qwen/settings.json` | none | none (pull only) | `fetch_inbox` inside a turn | Qwen Code 0.26.4 |

## Manual setup

```json
{
  "mcpServers": {
    "axle": { "command": "axl", "args": ["bridge", "--harness", "qwen"] }
  }
}
```

Add the instructions as for Codex; see [Codex: manual setup](codex.md#manual-setup).

## Not verified

Live smoke tests (a Qwen turn reading mail with `fetch_inbox`, and one bridge per chat) have
not been run yet.
