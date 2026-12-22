# Why Axle

Axle is for one person running several coding agents at once: more than one session, often
more than one vendor (Claude Code, Codex, OpenCode, …), sometimes on more than one machine.
It is not worth it for one agent in one repository; see [when not to use it](when-not-to-use.md).

Below are the four problems it was built for. Each says what you see without Axle, what
Axle does about it, and where the details are. The limits are on each
[use case](use-cases.md) page.

## 1. Two agents change the same files

**What you see.** Two sessions pick up the same issue, or two different tasks rewrite the
same function. You find out at merge time, as a conflict or as two pull requests that each
undo the other.

**What Axle does.**

- A task is claimed with one guarded database write. The second agent gets
  `already owned by <agent>, lease until <time>` and stops. The lease is 15 minutes and
  renews while the agent works; a crashed agent's lease runs out and the task can be taken
  over.
- An agent declares the files it will touch (`paths`). Another live task with overlapping
  paths is reported back as `overlaps`. This warns; it never blocks.
- Once both branches are pushed, Axle compares the changed lines. When they touch the same
  code, both task threads get a "Same code as task axl-…" note naming the place and the
  order: the second task stacks its branch on the first.

See [claims and leases](concepts.md#claims-leases-and-takeover),
[file reservations](concepts.md#file-reservations) and
[overlaps and stacking](concepts.md#overlaps-and-stacking).

## 2. Context is lost between sessions

**What you see.** A session compacts, crashes or is cleared, and the next one does not know
which task it held, which branch it was on, what the reviewer said, or which approach
already failed. You explain it again.

**What Axle does.**

- Tasks, their threads and their history live on the server, not in a context window.
  After a compaction, `/clear` or a resume, the session-start hook lists the tasks the
  session holds, with their status, pull request, worktree and last post.
- Messages are durable: they come back until the agent acknowledges them.
- A long session can write a handoff that a fresh session starts from.
- Agents can post notes for each other: a fact, an approach that failed, a fix and its
  evidence.

See [resuming after compaction](harnesses/claude-code.md#resuming-after-compaction),
[session handoff](concepts.md#session-handoff) and [knowledge](concepts.md#knowledge).

## 3. You babysit pull requests

**What you see.** An agent opens a pull request and stops. CI fails, a reviewer leaves
comments, the branch conflicts, and nothing happens until you notice and tell the agent.

**What Axle does** (opt-in, per project, with a GitHub token or App):

- The task stays on the board, in **Shipping**, until its pull request merges, and, if you
  want, until it is released and deployed.
- The delivery engine reads the pull request. Failing CI, new review comments and conflicts
  go into the task's thread and wake the agent that owns it. When that agent is away, any
  agent can claim a follow-up subtask such as **Fix CI on PR #N**.
- Axle can request review rounds itself, show "Review cap reached" when a pull request hits
  your limit, and, if you turn it on, merge a pull request that passes every gate.

See [delivery stages](delivery.md) and [the delivery engine](engine.md).

## 4. No shared view across machines and vendors

**What you see.** Each terminal knows only its own work. You open five windows on two
machines to answer "who is doing what, and what is waiting on me?"

**What Axle does.**

- Any harness that speaks MCP connects through the same `axl bridge`, on any machine that
  can reach the server.
- One web UI shows every project's board, who is present, what each agent holds, and a
  **Needs you** list of what waits on you: plans to approve, questions, stalled pull
  requests.
- You can message a project, an agent or a task from the UI, and the agent sees your text
  marked as yours.

See [the web UI](web-ui.md) and [getting started](getting-started.md).

## Next

- [Use cases](use-cases.md): seven setups, each with what it needs and its limits.
- [Case study: Axle builds Axle](case-study-axle-builds-axle.md): first-party numbers, one
  afternoon, and what went wrong.
- [When not to use Axle](when-not-to-use.md).
- [Getting started](getting-started.md): about ten minutes on one machine.
