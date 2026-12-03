# Cursor

`axl install --harness cursor` configures Cursor's user-level MCP server and command hooks,
plus an always-applied rule file under `~/.cursor/`. It preserves other MCP servers, hook
events, and rules.
Run `axl uninstall --harness cursor` to remove Axle's entries.

The installer writes:

- `mcp.json` with the `axle` stdio server (`axl bridge --harness cursor`);
- `hooks.json` with `sessionStart`, `stop`, and `sessionEnd` command hooks;
- `rules/axle.mdc` with an `alwaysApply: true` rule that contains Axle's agent instructions.

Restart Cursor after installing. On the first turn, ask the agent to start this command as a
Cursor background Shell task:

```sh
axl watch --session-from-hook --once
```

Cursor must own the background task so its completion can continue the agent loop. After a
watcher returns a message, ask the agent to start the same one-shot watcher again. The watcher
lease prevents duplicate active receivers. Until the agent starts its first watcher, senders see
the session as unreachable and messages wait for its next turn.

Cursor hook payloads identify a conversation with `conversation_id`; Axle uses it as the
session id and takes the first `workspace_roots` entry as the workspace. The `stop` hook maps an
Axle wake to Cursor's `followup_message`, which continues the conversation. Cursor's hook
`loop_limit` is set to 25. Hooks fail open when Axle is unavailable.

Cursor documents `.cursor/rules/*.mdc` as workspace-scoped rules. The installed file is under
your home directory, so check that Cursor applies it to your workspace. For a repository outside
your home directory, place the rule in that repository's `.cursor/rules/` directory or copy its
contents into Cursor's User Rules in Settings.

Cursor documents command hooks and their input/output JSON schemas in the
[Hooks reference](https://cursor.com/docs/hooks). The user-level hook file is watched for
changes; if hooks do not load, restart Cursor and check the Hooks output channel.
