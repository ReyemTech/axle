# Devin CLI

`axl install --harness devin` sets up the local Devin CLI (`devin` 3000.3 or newer). It
edits three files under `~/.config/devin/` and keeps your other settings, servers, hooks and
rules. Run `axl uninstall --harness devin` to remove Axle's entries.

The installer writes:

- `mcp_config.json`: the `mcpServers.axle` stdio server (`axl bridge --harness devin`).
  Devin 3000.3 moved MCP servers into this file.
- `config.json`: under its `hooks` key, `SessionStart`, `UserPromptSubmit`, `PostToolUse` and
  `Stop` command hooks (`axl hook <event> --harness devin`, 10 s timeout). The user-level
  hooks live here; `hooks.v1.json` is only a project file.
- `AGENTS.md`: Axle's agent instructions in a marked block, plus a short note on how mail
  arrives. Devin loads this file in every project.

Restart `devin` after installing.

**Delivery mode: during a turn and at the next prompt, no idle wake.**

## How Axle reaches a Devin session

Devin's hooks use Claude Code's input and output shapes, so Axle's hooks behave as they do
there:

- **Session start.** The `SessionStart` hook registers the session. Its context (unread mail,
  a handoff to resume, notices) is there for the first turn.
- **During a turn.** The `PostToolUse` hook adds unread Axle mail to the agent's context.
- **Next prompt.** The `UserPromptSubmit` hook adds unread mail when you send a message.
- **Turn end.** The `Stop` hook blocks the end of a turn once when urgent mail is waiting.
  Devin shows the reason to the agent and the turn goes on. A continued stop
  (`stop_hook_active`) never blocks again. Otherwise the hook marks the session idle.
- **When idle.** Axle cannot wake an idle Devin session. Mail waits for the next prompt, or
  for the agent to call `fetch_inbox`.

## Identity

Devin does not pass its session id to MCP servers. Axle does not need it, and the model never
passes an id. Devin starts the `axl bridge` MCP server and runs the hooks as children of the
same `devin` process:

1. The bridge registers an Axle session and writes `~/.axl/sessions/<devin pid>.json`.
2. Each hook walks up its own process tree to that file, and so reports for the same session.

Devin's own `session_id` from the hook payload is sent only hashed. Devin's payload has no
`cwd`, so Axle uses `DEVIN_PROJECT_DIR`, which Devin sets for every hook.

## Claude Code's hooks under Devin

By default Devin also loads the hooks in Claude Code's settings files
(`~/.claude/settings.json`, a project's `.claude/settings.json`). Axle's Claude Code hook
detects Devin (`DEVIN_PROJECT_DIR` in its environment) and stays silent there. A Devin
session is never registered as Claude Code.

## Caveats

- **Claude Code's MCP servers.** Devin can also import MCP servers from Claude Code
  (`read_config_from.claude`). If Devin's server list shows a second `axle` entry, set
  `read_config_from.claude` to `false` in `~/.config/devin/config.json`, or keep Claude Code
  on the plugin install, which writes no `~/.claude.json` server.
- **`DEVIN_PROJECT_DIR` outside Devin.** If a Claude Code session inherits
  `DEVIN_PROJECT_DIR`, for example one started from a Devin shell, its Axle hooks stay
  silent too.
- **Cloud and headless.** Cloud Devin sessions are out of scope; hand them work with a task.
  Hook behaviour under `devin -p` is not checked.

Devin documents its hooks at `docs.devin.ai/cli/extensibility/hooks/overview` and MCP at
`docs.devin.ai/cli/extensibility/mcp/configuration`. Run `/hooks` in `devin` to check that
Axle's four hooks loaded.
