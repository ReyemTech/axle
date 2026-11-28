# Waking idle agents: harness spikes

Findings for the open questions in `2026-11-28-wake-up-design.md`. Checked 2026-11-28
against local Claude Code 2.1.329, codex-cli 0.172.0 and OpenCode 2.3.2. No harness
configuration was changed, and no signed-in session was started.

## Spike 1: the Claude Code inbox socket

**Verdict: `socket`, from the documentation and the binary. The live idle-session test is
still to be run by the owner (steps below).**

What is documented (https://code.claude.com/docs/en/cross-session-messaging, "The session's
inbox socket", and …/env-vars):

- Claude Code 2.1.224+ on macOS and Linux binds a per-session Unix socket, restricted to
  the OS user, and exports its path to hooks and Bash commands as
  `CLAUDE_CODE_MESSAGING_SOCKET`, before any hook runs (SessionStart included). Bare mode
  binds no socket.
- From 2.1.228 it also exports `CLAUDE_CODE_MESSAGING_TOKEN`. The first line of a
  connection may be `{"type":"auth","token":"<token>"}`. It is optional on macOS and Linux,
  and it proves the sender is the session's own child after that child has exited (macOS).
- The connection is newline-delimited JSON. Claude Code closes a connection that sends no
  complete line within 30 s.
- When the session is idle, an arriving message starts a new turn. During a turn it is read
  between tool calls.
- Inbound controls: `crossSessionInbound` `accept | hold | refuse`. With no value set, a
  session's own child processes are delivered to. Otherwise a session that bypasses
  permission prompts holds peer messages for approval.

What the docs leave out is the message line. Claude Code's own `--debug` log prints it
(the string is in the 2.1.329 binary):

```text
[uds-messaging] Inject messages (auth line REQUIRED here): { echo '{"type":"auth","token":"'"$CLAUDE_CODE_MESSAGING_TOKEN"'"}'; echo '{"type":"user","message":{"role":"user","content":"hello"}}'; } | socat - UNIX-CONNECT:<socket>
```

So the exact bytes a wake sends are:

```text
{"type":"auth","token":"<token>"}
{"type":"user","message":{"role":"user","content":"<wake text>"}}
```

Other strings in the binary show that the socket sends receipts (hold receipts, idle
notices) only to a sender's reply address. A raw sender gets no reply, so the adapter
cannot tell delivered, held and refused apart. It reports `sent` once the lines are
written. The reservation's 2-minute expiry covers a wake the policy held.

The bridge is an MCP server child of the session, and it is alive when it pokes. That makes
it an own child under Claude Code's rule.

**Owner runs** (to confirm the pass criterion: an idle session starts a turn within 5 s,
3 of 3). In a scratch directory, start `claude` as usual and leave it idle. Run `/status`
and copy the `Peer address` path (without `uds:`). From another terminal:

```sh
printf '%s\n' '{"type":"user","message":{"role":"user","content":"[axl wake] spike test, reply with the word pong"}}' \
  | nc -U <socket path>
```

The fallbacks (`monitor`, `async-rewake`) were not built, since the socket is documented.

## Spike 3a: the OpenCode v2 shared server

**Not run. OpenCode stays at `wake: none` in this change.**

What is documented (https://opencode.ai/docs/server/): `GET /api/info` (identity, URLs,
readiness), `POST /api/pair` plus `GET /auth/connect/{code}` (gives a session token to use
as the password), `GET /api/session` (with a `directory` filter), `GET /api/session/active`
(sessions not listed are idle), and `POST /api/session/{id}/prompt` (queues a user message
and starts the agent). The page does not give the default port, how a client finds the
server, the SSE path for `session.execution.*` events, or the request body. A process that
is a child of the TUI has no documented way to learn its own session id.

To settle these, start an isolated server with scratch `XDG_CONFIG_HOME` / `XDG_DATA_HOME`,
pair it, and prompt a TUI session. That run needs a model provider and should be done
against the owner's OpenCode.

## Spike 2: Codex app-server thread sharing

**Not run. Codex stays at `wake: none`, and `axl codex` is not shipped in this change.**

What is documented (https://learn.chatgpt.com/docs/app-server): `codex app-server --listen
unix://[PATH]` serves WebSocket connections over a Unix socket, one JSON-RPC message per
text frame, with no `"jsonrpc"` field. The handshake is `initialize` (`clientInfo`), then the
`initialized` notification. Other methods are `thread/loaded/list` → `{ data: [threadId] }`,
`turn/start { threadId, input: [{type:"text", text}] }`, and the `turn/started` and
`turn/completed` notifications. The TUI attaches with `codex --remote unix://<socket>`.
Subscriptions are per connection. Whether a second client can start a turn on a thread the
TUI loaded, and whether the TUI renders that turn, is not documented. That is the spike's
question, and it needs the owner's signed-in Codex. The adapter would also need a WebSocket
client over a Unix socket, which is a new dependency.
