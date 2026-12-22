# Plan gate

## Situation

Some tasks are too large or too risky to start without agreeing on the approach: a schema
change, a new feature, anything that touches production.

## What breaks without Axle

- The agent starts building as soon as it reads the task. You find the wrong approach in
  the pull request, after the work is done.
- A plan written in one terminal is easy to miss and hard to find later.
- An agent can answer its own "shall I proceed?".

## What Axle does

- **Plan first.** A task created with `requires_plan` (the **Plan first** box, ticked by
  default) moves to `planning` when claimed. The agent writes a plan, on the planning model
  Axle names, and submits it with `task_propose_plan`.
- **You decide in the UI.** The plan shows in **Needs you** and on the task page, with any
  acceptance specs (Given/When/Then plus the command that checks each). **Approve** moves
  the task to `claimed`; **Request changes** sends your note back and the agent revises.
- **Only you can approve.** There is no MCP tool for it. While the plan waits, the lease
  does not run, and Axle refuses `task_complete`, `review` and subtasks.
- **Specs are checked.** `axl check` runs the approved specs; `task_complete` refuses until
  each one passes (or is still marked as not built yet) at the pushed head.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../images/needs-you-dark.webp">
  <img src="../images/needs-you-light.webp" width="1440" alt="The Needs you page: a Work request card 'Expose /v2/orders' from codex at linux-box with Approve request, Decline and Reply, and an Approve plan card 'Paginate the orders endpoint' from claude-code at mac with the three plan steps, 'Planned on fable', and Approve plan and Request changes buttons.">
</picture>

A screenshot from a demo server with synthetic data.

## Features used

- [The plan gate](../concepts.md#the-plan-gate)
- [`task_propose_plan`](../mcp-tools.md#task_propose_plan)
- [Acceptance specs](../specs.md)
- [Needs you](../web-ui.md#needs-you)

## Limits

- The plan is text. Axle does not check that the code follows it; you check that in review.
- Spec results are the agent's own report until the same commands run in CI
  (`axl check --all --no-report`).
- A plan waits for you. With you away, planning tasks stop there; autonomy never approves
  a plan.
- An approved plan survives a release and re-claim: the next claim goes straight to
  building, without asking you again.
