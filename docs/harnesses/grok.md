# Grok Build

`axl install --harness grok` sets up Grok Build, xAI's `grok` CLI (1.0.0 or newer). It writes
three files under `~/.grok/` and keeps your other settings, hooks and rules.
Run `axl uninstall --harness grok` to remove Axle's entries.

The installer writes:

- `config.toml`: the `[mcp_servers.axle]` stdio server (`axl bridge --harness grok`). Grok
  also loads MCP servers from `~/.claude.json` and `~/.cursor/mcp.json`. A `config.toml`
  entry takes priority over theirs, so Grok's `axle` server is always the Grok bridge.
- `hooks/axle.json`: `SessionStart`, `PostToolUse` and `Stop` command hooks
  (`axl hook <event> --harness grok`, 10 s timeout). Grok always trusts global hook files.
- `rules/axle.md`: Axle's agent instructions, plus a short note on the wake monitor. Grok
  loads `~/.grok/rules/*.md` in every project.

Restart Grok after installing.

## How Axle reaches a Grok session

- **During a turn.** The `PostToolUse` hook adds unread Axle mail to the model's context.
  The `Stop` hook blocks the end of a turn once when urgent mail is waiting.
- **When idle.** Grok's persistent `monitor` tool wakes the agent each time the monitored
  command prints a line. Axle uses it with `axl watch --session <id>`, the watcher with no
  mode flag, which prints each wake and keeps running.
- **Starting the monitor.** When a turn ends, no `axl watch` monitor is among the turn's
  background tasks, and the server has no live watcher for the session, the `Stop` hook asks
  the agent once to start one. Its message carries the exact command, with the session id
  filled in. The agent starts it with `persistent: true` and the description `axl watch`.
  Until then, senders see the session as unreachable and messages wait for its next turn.

You can also ask the agent to start the monitor yourself. Use the command the Stop hook
printed, or this one, which finds the session from Grok's process tree:

```sh
axl watch --session-from-hook
```

The receiver lease means only one watcher serves a session; a second exits at once.

## Identity

Grok's hook payload carries `sessionId`. Axle reads it, along with `cwd` and Grok's tool
names (`run_terminal_command` counts as a shell command, `search_replace` as an edit), and
maps them to the shape its hooks share with the other harnesses.

Grok never passes `SessionStart` output to the model, so Axle's `SessionStart` hook only
registers the session and prints nothing. Unread mail shows up in the first `PostToolUse`,
and the rules file tells the agent to call `whoami` at session start. Grok also fires `Stop`
once more when the session ends (`reason` other than `end_turn`). Axle ignores that one.

## Other harnesses' hooks under Grok

By default Grok also runs the hooks in `~/.claude/settings.json` and `~/.cursor/hooks.json`.
Axle's Claude Code and Cursor hooks detect Grok (`GROK_HOOK_EVENT` in their environment) and
stay silent there, so a Grok session is never registered as Claude Code or Cursor.

## Caveats

- **Leader mode.** With `grok --leader` (or `[cli] use_leader = true`), several sessions
  share one Grok process. Axle tells sessions apart by the harness process, so a shared
  leader is not supported. It is off by default.
- **`GROK_HOOK_EVENT` without a Grok install.** Under Grok, the Claude Code and Cursor hooks
  stay silent even when Grok itself is not installed. A Grok session that reaches Axle
  through another harness's MCP entry is then pull-only.
- **`GROK_HOME`.** The installer writes to `~/.grok` even when `GROK_HOME` points
  elsewhere.

Grok documents its hook schema in the Grok Build hooks guide
(`docs.grok.com/build/features/hooks`). Run `/hooks` in Grok to check that Axle's three hooks
loaded.
