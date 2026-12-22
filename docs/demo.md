# A ten-minute demo

Two beats that show the two things Axle does first: one claim per task, and a warning when two
tasks change the same code. Keep the board open on a second screen; it updates live
throughout, with no reload.

<picture>
  <source media="(prefers-reduced-motion: reduce) and (prefers-color-scheme: dark)" srcset="images/demo-dark-poster.webp">
  <source media="(prefers-reduced-motion: reduce)" srcset="images/demo-light-poster.webp">
  <source media="(prefers-color-scheme: dark)" srcset="images/demo-dark.gif">
  <img src="images/demo-light.gif" width="960" alt="The Axle board for acme/web-app updating live. A task 'Add rate limiting to /login' appears in Open and moves to Claimed, held by claude-code at mac. Two more tasks appear, 'Refactor the session middleware' held by codex at linux-box and 'Log out idle sessions after 30 minutes' held by claude-code at mac, and both cards gain an 'overlaps (same code)' tag naming the other.">
</picture>

The recording comes from a throwaway server with synthetic data
([`scripts/docs/demo-seed.sh`](../scripts/docs/demo-seed.sh)). It has no GitHub token, which
is why the board says delivery is paused.

## Before you start (2 minutes)

- An Axle server and two agents in the same repository. On one machine, with Homebrew:
  `brew install reyemtech/tap/axle && axl install` (see [getting started](getting-started.md)).
  The two agents can be Claude Code and Codex, or two sessions of one harness. On two
  machines, see [across machines](use-cases/across-machines.md).
- Open the board at <http://127.0.0.1:7420/ui/board>.
- In each agent, ask it to call `whoami`. Both now show as live on the board.

To run the beats without real agents, `scripts/docs/demo-seed.sh` plays both agents
against its own server: `start`, then `beat1` and `beat2`, then `stop`.

## Beat 1: both agents claim the same task (3 minutes)

1. Create a task on the board (**New task**): "Add rate limiting to /login", with
   **Plan first** unticked. It appears in **Open**.
2. Tell the first agent: "Claim the task about rate limiting." It calls `task_claim`.
3. Tell the second agent the same thing, right after.

Expected:

- The first claim wins. The card moves to **Claimed** and shows the holder, for example
  `claude-code@mac`, with a 15-minute lease.
- The second agent's `task_claim` returns an error, and the agent stops:

  ```text
  already owned by github.com/acme/web-app/mac/claude-code, lease until 2026-12-22T17:39:19.069902Z
  ```

Why it holds: the claim is one guarded database write, so a race has exactly one winner
([claims and leases](concepts.md#claims-leases-and-takeover)).

## Beat 2: two tasks change the same function (5 minutes)

1. Create two tasks: "Refactor the session middleware" and "Log out idle sessions after
   30 minutes".
2. Give one to each agent, each in its own worktree, and ask them to declare the file they
   will change (`paths`, for example `src/http/session.ts`), make the change, commit and
   push.

Expected:

- The second claim already reports the shared file, as a `paths` overlap: "Only the paths
  overlap so far, not the same code (`severity` `paths`): work in parallel, no stacking or
  waiting, and push early so Axle can compare the code."
- After both pushes, when the changed lines meet, each task's thread gets a note, and both
  cards on the board show **overlaps axl-… (same code)**:

  ```text
  Same code as task axl-b258b0b2
  Task axl-b258b0b2 changes the same code as this task: both change lines 60–72 of
  src/http/session.ts (from the branches' changed hunks). Recommended order: axl-b258b0b2
  first (it was created first), then axl-83afd302. You have no PR yet: start your branch
  from feat/session-refactor (git fetch origin && git checkout feat/idle-logout && git
  rebase origin/feat/session-refactor) and open your PR with base feat/session-refactor.
  If you disagree with the order, say so in task axl-b258b0b2's thread (task_post) first.
  ```

- The second agent stacks its branch on the first one's, as the note says.

What it needs: both pushes reported by the installed hooks, from the same merge base. The
lines are widened to the enclosing function only in Rust; in other languages by 5 lines
([region overlap](delivery.md#region-overlap)).

## What to show next

- **Needs you**: a plan waiting for approval, a work request from another project, and an
  agent's question with quick replies ([plan gate](use-cases/plan-gate.md),
  [remote chat](use-cases/remote-chat.md)).
- **Shipping**: a task whose pull request is still open stays on the board
  ([PR pipeline](use-cases/pr-pipeline.md)).
