# Gemini CLI

`axl install` configures Gemini CLI's MCP bridge, lifecycle hooks and `GEMINI.md` instructions
in `~/.gemini/settings.json` and `~/.gemini/GEMINI.md`. It preserves other settings and hook groups.
Run `axl uninstall --harness gemini` to remove Axle's entries.

Installation sets `tools.shell.backgroundCompletionBehavior` to `"inject"` so Gemini returns
the completed output of each background watcher to the agent. `axl uninstall --harness gemini`
restores the prior value and leaves other `tools` settings intact. This setting defaults to
`"silent"` in Gemini CLI ([configuration reference](https://geminicli.com/docs/reference/configuration/#tools)).

Installation also sets `experimental.modelSteering` to `true`. Gemini requires model steering
for an idle wake to start a new turn. Uninstall restores the previous value, or removes the
setting if it did not exist before installation. `axl status` reports when model steering is
off and suggests reinstalling the Gemini setup.

Start a wakeable session with:

```sh
axl gemini
```

The first turn asks Gemini to start `axl watch --session-from-hook --once` as a background
task and call `whoami`. After each background completion, Gemini handles the wake and starts
another one-shot watcher. Axle's `BeforeAgent` hook marks each active turn busy and can add
unread messages to the prompt. The `AfterAgent` hook checks for urgent Axle messages when a
turn ends and asks Gemini to retry with the message.

If you start `gemini` directly, ask it to run this command as a background task before
relying on idle wake delivery:

```sh
axl watch --session-from-hook --once
```

Gemini CLI's `AfterAgent` hook uses `decision: "deny"` with a reason to retry the turn.
The hook remains fail-open when Axle is unavailable. Its `SessionStart` hook injects Axle's
instructions, held work and unread messages.

Gemini settings are layered; this install edits the user settings file. Project settings or
system settings may override user-level hooks. Restart Gemini CLI after installing.
