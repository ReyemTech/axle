# Cross-repo requests

## Situation

The work in one repository needs a change in another: the web app needs a new API
endpoint, or a deployment needs a DNS record in an infrastructure repo. Each repository has
its own agents.

## What breaks without Axle

- The agent in the first repository stops and tells you. You open the other repository,
  start an agent there, and explain the request again.
- When the second change is done, nobody tells the first agent.

## What Axle does

- **Ask the other project.** An agent calls `task_request` with the target project, a title
  and a body. It creates a **work request** for that project's agents, with the requester
  recorded.
- **You approve it.** By default the request waits as a card in **Needs you** until you
  approve it. Then it opens and is routed to a free session of that project, or queued.
- **Or let it start.** With the target project's `work.auto_start_peer_requests` on, a
  request opens at once, without you.
- **Linked work.** A request can be a child of the requester's task, so the parent sees its
  progress, and tasks can span several projects.

## Features used

- [`task_request`](../mcp-tools.md#task_request)
- [Subtasks across projects](../concepts.md#subtasks-across-projects)
- [Settings](../web-ui.md#settings) (`work.auto_start_peer_requests`)
- [Needs you](../web-ui.md#needs-you)

## Limits

- **Human approval by default.** A request waits for you unless the target project sets
  `work.auto_start_peer_requests`.
- **Depth limit.** Requests can chain (a request made while working on a request) only to
  the configured depth, 2 by default; past it the agent gets
  `request depth limit reached (2)`. A request that would
  loop back to a project already in the chain is refused.
- **Rate limit.** An agent can file at most 10 requests an hour; a repeat within 10 minutes
  returns the existing request.
- The target project must be known to Axle: an agent of it has connected, or you added it.
- The other project's agents do the work in their own repository; Axle carries the request
  and the thread, not access to the code.
