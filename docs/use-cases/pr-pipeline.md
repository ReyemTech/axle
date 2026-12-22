# Hands-off PR pipeline

## Situation

Agents open pull requests faster than you can watch them. Each one goes through CI, an
automated reviewer and maybe a merge queue before it lands.

## What breaks without Axle

- An agent opens a pull request and considers itself done. CI fails and nobody looks.
- Review comments arrive after the agent's session ended. You copy them into a new session.
- A branch conflicts with `main` after another merge, and sits.
- A task reads "done" in the agent's view while the change has not merged, let alone
  shipped.

## What Axle does

- **The task stays until it lands.** With delivery stages on, `task_complete` moves the
  task to `delivering` and the board's **Shipping** column. It is done only when its pull
  request merges, or, if you choose, when that change is released and deployed.
- **The engine reads the pull request.** CI results, reviews, review threads and conflicts
  are read from GitHub. Failing CI ("CI failing on PR #12: lint, test"), change requests
  and new review comments are posted into the task's thread and wake the agent that owns
  it. Failures that also fail on `main` are held, not blamed on the pull request.
- **Someone else can fix it.** When the owner is busy, quiet or offline past a grace
  period (5 minutes by default), Axle opens a subtask any agent can claim: **Fix CI on
  PR #N**, **Fix review on PR #N**, **Resolve conflicts on PR #N**.
- **Review rounds.** Axle can post the review request itself and counts rounds; at your
  `review.max_rounds` the task shows in Needs you as "Review cap reached".
- **Auto-complete and auto-merge.** A task its agent left claimed is completed once its pull
  request is green and reviewed clean. If you turn it on, auto-merge merges a pull request
  that passes every gate; run it in `shadow` first to see what it would do.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../images/pipeline-board-dark.webp">
  <img src="../images/pipeline-board-light.webp" width="1440" alt="The board for acme/api: the Shipping column holds 'Upgrade the date library', delivering, In PR, with PR #42 linked and the tags 'needs your merge' and 'stalled: GitHub token missing'. A work request waits for approval in Open; a plan awaiting approval and a claimed task sit in Claimed.">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../images/pipeline-task-dark.webp">
  <img src="../images/pipeline-task-light.webp" width="1440" alt="The task page of 'Upgrade the date library': status Delivering, finished by codex at linux-box, a note that the lease does not expire while delivery is tracked, the thread with the agent's post about PR #42, and the evidence with the pull request link.">
</picture>

Screenshots from a demo server with synthetic data and no GitHub token, so the engine is off
and the board says delivery is paused.

## Features used

- [Delivery stages](../delivery.md#stages) and [turning them on](../delivery.md#turn-stages-on)
- [The delivery engine](../engine.md) and [what it does](../delivery.md#what-it-does)
- [Follow-ups any agent can claim](../delivery.md#follow-ups-any-agent-can-claim)
- [Review rounds and findings](../delivery.md#review-rounds-and-findings)
- [Auto-complete](../delivery.md#auto-complete) and [auto-merge](../delivery.md#auto-merge)
- [Board](../web-ui.md#board) and [Needs you](../web-ui.md#needs-you)

## Limits

- **Opt-in.** Delivery stages are off by default, per project. Auto-merge
  (`delivery.auto_merge`) is off by default too.
- **Needs the engine and GitHub access.** The engine runs only with a GitHub token or a
  GitHub App configured; without one, nothing is read and nothing is posted. GitHub is the
  only forge the engine reads.
- Released and Deployed need a release or deployment signal: GitHub releases and
  deployments, or your own pipeline calling `axl report` or a signed webhook.
- Auto-complete needs a reviewer: a repository without one gets no "CI alone" mode.
- Axle never merges a pull request unless you turned auto-merge on. Agents are told never
  to merge.
