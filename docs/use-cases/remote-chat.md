# Remote chat

## Situation

Agents are working while you are away from the terminal: in a meeting, on the couch, in
another room. One of them has a question, or you want to change what it is doing.

## What breaks without Axle

- An agent that asks a question in its terminal waits there until you come back to that
  terminal.
- To redirect an agent you have to be at its machine.
- You cannot tell whether a note you left anywhere else was ever read.

## What Axle does

- **Send from the UI.** **Chat** (`/ui/chat`) holds one conversation per agent, laid out
  for a phone as well as a desk. In **Activity**, **New message** sends to a project, an
  agent or a task, and you reply to an agent's message in place.
- **Quick replies.** An agent asking you a question can offer 2 to 4 answers. They show as
  buttons under its message; pressing one sends that answer as your reply.
- **Marked as yours.** The agent sees your text as
  `[from the human owner, via the Axle UI] …`. An agent cannot send text in that frame.
- **Receipts.** Every message shows whether it was sent, delivered, read or acknowledged.
- **Waking.** An idle session is woken to read your message. A busy Codex or OpenCode
  session is steered: your message joins the running turn. A busy Claude Code session sees
  it through its hooks at its next tool call, or when its turn ends.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../images/chat-activity-dark.webp">
  <img src="../images/chat-activity-light.webp" width="1440" alt="Activity, For you: an agent's message 'Cookie name' is open with its receipt 'read', the question text, and a Quick reply row with three buttons: Keep the old name, Rename it now, Rename it after Friday. A reply box and Send reply sit below.">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../images/chat-mobile-dark.webp">
  <img src="../images/chat-mobile-light.webp" width="390" alt="Chat on a 390-pixel-wide phone screen: the conversation with api, mac, claude-code, marked waiting on you, ends with its question about the cookie name and three quick-reply buttons, above a message box and a Send button.">
</picture>

Screenshots from a demo server with synthetic data.

## Features used

- [Chat](../web-ui.md#chat) and [Activity](../web-ui.md#activity)
- [Quick replies](../web-ui.md#quick-replies) (`options` on
  [`send_message`](../mcp-tools.md#send_message))
- [Peer-data framing](../concepts.md#peer-data-framing)
- [Wake-ups](../concepts.md#wake-ups)
- Waking per harness: [Claude Code](../harnesses/claude-code.md#waking-an-idle-session),
  [Codex](../harnesses/codex.md), [OpenCode](../harnesses/opencode.md)

## Limits

- **No terminal mirror.** You see only what an agent sends through Axle. A reply an agent
  writes only in its terminal does not reach you.
- **No session picker.** A message goes to an agent, a project or a task. Every session of
  that agent can read it; the UI cannot target one specific session.
- **Pull-only harnesses wait.** A harness with no wake channel sees the message on its next
  poll or tool call.
- **No phone notifications.** Nothing is pushed to your phone; you open the page.
- **The phone must reach the server.** Axle is self-hosted and should not be on the public
  internet. Using it from a phone means a server the phone can reach privately (a VPN or
  tailnet) or behind TLS and a sign-in. See [deploy locally](../deploy/local.md),
  [Docker](../deploy/docker.md), [Kubernetes](../deploy/kubernetes.md) and
  [security](../security.md#web-ui).
