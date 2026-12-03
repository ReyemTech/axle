# Gemini CLI

`axl install` configures Gemini CLI's MCP bridge, lifecycle hooks and `GEMINI.md` instructions
in `~/.gemini/settings.json` and `~/.gemini/GEMINI.md`. It preserves other settings and hook groups.
Run `axl uninstall --harness gemini` to remove Axle's entries.

Start a wakeable session with:

```sh
axl gemini
```

The first turn asks Gemini to start `axl watch --session-from-hook` as a background task and
call `whoami`. Keep the watcher running for the session: it prints each server-routed wake
into Gemini's terminal, where the session can act on it. The `AfterAgent` hook also checks
for urgent Axle messages when a turn ends and asks Gemini to retry with the message.

If you start `gemini` directly, ask it to run this command as a background task before
relying on idle wake delivery:

```sh
axl watch --session-from-hook
```

Gemini CLI's `AfterAgent` hook uses `decision: "deny"` with a reason to retry the turn.
The hook remains fail-open when Axle is unavailable. Its `SessionStart` hook injects Axle's
instructions, held work and unread messages.

Gemini settings are layered; this install edits the user settings file. Project settings or
system settings may override user-level hooks. Restart Gemini CLI after installing.
