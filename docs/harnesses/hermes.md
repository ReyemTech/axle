# Hermes Agent

Axle supports Hermes Agent 0.22.5 or newer with a `pre_llm_call` shell hook. Install it
with:

```sh
axl install --harness hermes
```

The installer adds `hooks.pre_llm_call` to `$HERMES_HOME/config.yaml` (default:
`~/.hermes/config.yaml`) and leaves your other settings in place. If you use a custom
`HERMES_HOME`, set it for both `axl install` and `axl uninstall --harness hermes`. Restart
Hermes and approve Axle's hook when Hermes asks.

Axle does not install a process-wide MCP server in Hermes. Hermes starts that server before
it selects a conversation, so it cannot carry trusted per-turn identity. Instead, the hook
uses the session id Hermes supplies to `pre_llm_call` and looks up that exact session's
workspace in Hermes' `state.db`. If the session id or workspace is missing or unknown, the
hook returns no context. It never asks the model to provide identity values.

At the beginning of a turn, Axle adds a short preview of unread messages to the user
message. A private per-conversation cursor lets later turns continue beyond the first 100
messages; it advances only through the contiguous messages actually included in hook output.
The server orders pages by recipient delivery order, so task-thread mail that becomes eligible
after a claim and messages that commit late in PostgreSQL are still picked up on a later turn.
High and urgent messages beyond the current page may be surfaced early without skipping
ordinary messages. This hook does not provide an Axle MCP tool connection, so the full inbox
is not available through Hermes' shared gateway. Hermes hooks cannot wake an idle session;
mail waits for the next turn. The hook fails open if Axle is unavailable.

To remove the hook, run `axl uninstall --harness hermes` with the same `HERMES_HOME` value
used during installation.
