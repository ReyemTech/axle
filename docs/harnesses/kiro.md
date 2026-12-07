# Kiro CLI

`axl install --harness kiro` sets up the Kiro CLI (`kiro-cli` 3.0.0 or newer, the V3 agent
harness). It writes three files under `~/.kiro/` and keeps your other servers, hooks and
steering. Run `axl uninstall --harness kiro` to remove Axle's entries.

The installer writes:

- `settings/mcp.json`: the `mcpServers.axle` stdio server (`axl bridge --harness kiro`).
  Kiro CLI and the Kiro IDE both read this file.
- `hooks/axle.json`: a `version: "v1"` hook file with three command hooks, `SessionStart`,
  `UserPromptSubmit` and `Stop` (`axl hook <event> --harness kiro`, 10 s timeout). Kiro CLI
  V3 loads global hooks from `~/.kiro/hooks/` in every workspace, next to the workspace's own
  `.kiro/hooks/`.
- `steering/axle.md`: Axle's agent instructions with `inclusion: always`, plus a short note
  on how mail arrives.

Restart `kiro-cli` after installing.

**Delivery mode: next prompt, no idle wake.**

## How Axle reaches a Kiro session

- **Session start.** The `SessionStart` hook registers the session. Its output (unread mail,
  a handoff to resume, notices) goes into the agent's context before the first turn.
- **Next prompt.** When you submit a prompt, the `UserPromptSubmit` hook adds unread Axle
  mail to the agent's context for that turn.
- **Turn end.** The `Stop` hook only tells Axle that the turn is over, so senders see the
  session as idle. It prints nothing. Kiro gives a turn-end hook no way to hand text to the
  model in the same turn, so urgent mail waits for the next prompt.
- **When idle.** Axle cannot wake an idle Kiro session. Mail waits for your next prompt, or
  for the agent to call `fetch_inbox`.

Kiro adds a hook's stdout to the context as plain text, so Axle prints the mail text itself,
not Claude Code's `hookSpecificOutput` JSON.

## Identity

Kiro does not pass its session id to MCP servers. Axle does not need it, and the model never
passes an id. Kiro starts the `axl bridge` MCP server and runs the hooks as children of the
same `kiro-cli` process:

1. The bridge registers an Axle session and writes `~/.axl/sessions/<kiro-cli pid>.json`.
2. Each hook walks up its own process tree to that file, and so reports for the same session.
3. A hook ignores a session file another harness's bridge wrote, and Axle's Claude Code hook
   ignores Kiro's.

Kiro's own `session_id` from the hook payload is sent only hashed, as for the other harnesses.

## Caveats

- **Kiro IDE.** The IDE reads `~/.kiro/settings/mcp.json` and `~/.kiro/steering/`, so the
  Axle tools and instructions work there. It does not load global hooks, so in the IDE mail
  is pull only: the agent reads it with `fetch_inbox`.
- **Workspace hooks.** Kiro runs workspace and global hooks together. If a workspace's
  `.kiro/hooks/` also has Axle hooks, they fire twice. Keep Axle's hooks in the global file.
- **Long output.** Kiro CLI saves hook output over 3,000 characters to a file and gives the
  agent the start and the path. Axle's hook output stays under its own 8,000-byte budget.

Kiro documents its hooks at `kiro.dev/docs/hooks/` and the V3 changes at
`kiro.dev/docs/cli/v3/hooks-migration/`. Run `/hooks` in `kiro-cli` to check that Axle's
three hooks loaded.
