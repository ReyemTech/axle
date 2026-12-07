# Antigravity

`axl install --harness antigravity` sets up Google Antigravity: the Antigravity CLI (`agy`
1.5.6 or newer) and the Antigravity App (verified with 2.38). Both read the same global
configuration under `~/.gemini/config/`. The installer writes three files there and keeps
your other servers, hooks and rules. Run `axl uninstall --harness antigravity` to remove
Axle's entries.

The installer writes:

- `mcp_config.json`: the `mcpServers.axle` stdio server
  (`axl bridge --harness antigravity`).
- `hooks.json`: one hook entry named `axle`, with three command hooks: `SessionStart`,
  `PreInvocation` and `Stop` (`axl hook <event> --harness antigravity`, 10 s timeout). Your
  other named entries stay as they are. If an `axle` entry is already there and is not
  Axle's, install records it and uninstall puts it back.
- `rules/axle.md`: Axle's agent instructions as an always-on global rule
  (`trigger: always_on`), plus a short note on the wake watcher.

Restart `agy` or the App after installing.

Antigravity is detected when `agy` is on your `PATH`, the App is in `/Applications`, or
`~/.gemini/antigravity`, `~/.gemini/antigravity-cli` or `~/.gemini/antigravity-ide`
exists. A `~/.gemini` folder alone belongs to Gemini CLI and does not count.

## How Axle reaches an Antigravity conversation

- **Session start.** The `SessionStart` hook registers the conversation and prints nothing.
  Antigravity already loads the rule, and every injected step stays in the conversation, so
  Axle does not repeat the instructions there.
- **During a turn.** `PreInvocation` runs before every model call. When there is unread
  Axle mail the conversation has not seen, the hook injects it as one system message. It
  injects nothing when there is nothing new, so the context does not fill with repeats.
- **Turn end.** When urgent mail is waiting, the `Stop` hook continues the turn once with
  `{"decision": "continue"}` and names the message. It never does so on a stop that ends a
  continuation (`continuationActive`), so it cannot loop.
- **When idle.** Antigravity wakes the agent when a background `run_command` that is not a
  daemon completes. Axle uses that with `axl watch --once --session <id>`, which exits on
  the first wake for the conversation.
- **Starting the watcher.** When no watcher holds the conversation's receiver lease, the
  next `PreInvocation` asks the agent once to start one. The message carries the exact
  command with the session id. Once a watcher has been seen, the next gap (after a wake
  completes the `--once` watcher) asks again. The rule tells the agent the same. Until a
  watcher runs, senders see the conversation as unreachable and messages wait for its next
  turn.

The receiver lease means only one watcher serves a session; a second exits at once.

Antigravity reads hook output only in its own shapes. Axle injects
`{"injectSteps": [{"systemMessage": {"systemMessage": "…"}}]}`; a flat `systemMessage`
string is silently ignored, so Axle never prints one.

## Identity

The model never passes an id. Antigravity starts the `axl bridge` MCP server and runs the
hooks under the same Antigravity process:

1. The bridge registers an Axle session and writes `~/.axl/sessions/<antigravity pid>.json`.
   When its environment has `ANTIGRAVITY_CONVERSATION_ID`, it records that conversation in
   the file too.
2. Each hook walks up its own process tree to that file. Antigravity gives every hook the
   conversation's id (`conversationId` on stdin, `ANTIGRAVITY_CONVERSATION_ID` in the
   environment). A hook keeps the file it found unless that bridge recorded another
   conversation.
3. When the process tree leads to no bridge, or to one serving another conversation, the
   hook uses the live Antigravity bridge that recorded its conversation (or its root
   conversation). With neither, the hook stays silent rather than report for the wrong
   session.

Hooks do not send the conversation id to the Axle server; it only picks the local session file.

## Gemini CLI on the same machine

Antigravity also reads `~/.gemini/GEMINI.md`, where the Gemini CLI install puts Axle's
instructions. That block holds only the shared instructions, nothing Gemini-CLI-specific,
so an Antigravity agent can follow it as is. With both installed, an Antigravity agent sees
the instructions twice (the block and the rule); they agree.

Antigravity does not run Gemini CLI's hooks from `~/.gemini/settings.json`. Should it ever
run Axle's Claude Code or Gemini CLI hooks, they detect Antigravity
(`ANTIGRAVITY_CONVERSATION_ID` in their environment) and stay silent, so a conversation is
never registered as another harness.

## Caveats

- **Antigravity IDE.** The standalone IDE reads the same `~/.gemini/config/hooks.json`, so
  Axle's setup may work there too. It is unverified.
- **Workspace files.** Antigravity also loads a project's `.agents/hooks.json` and
  `.agents/mcp_config.json`. If a project adds Axle there as well, its hooks fire twice.
  Keep Axle in the global files.
- **Shared App process.** If the App serves several conversations from one process and its
  MCP servers do not get `ANTIGRAVITY_CONVERSATION_ID`, those conversations share one Axle
  session.
- **Nested agents.** A harness started from inside an Antigravity command may inherit
  `ANTIGRAVITY_CONVERSATION_ID`. Axle's Claude Code and Gemini CLI hooks then stay silent
  there.

Antigravity documents its hooks in the Antigravity hooks reference. Run `/hooks` in `agy`
to check that Axle's three hooks loaded.
