# One repo, two vendors

## Situation

You run Claude Code and Codex in the same repository, each in its own terminal, because
each is better at different things or because one runs out of quota. Both read the same
issue list.

## What breaks without Axle

- Both pick up the same issue. You notice when the second pull request arrives.
- Two different tasks rewrite the same function on two branches. The conflict shows up at
  merge time, and one of the two has to redo its work.
- Neither knows what the other is doing unless you tell it.

## What Axle does

- **One claim per task.** `task_claim` is one guarded database write. The first claim wins;
  the second agent gets `already owned by <agent>, lease until <time>` and stops. The lease
  lasts 15 minutes and renews while the agent works, so a crashed agent's task can be taken
  over after it runs out.
- **Declared files.** An agent passes the files it will touch as `paths` globs. A live task
  whose paths overlap is returned as `overlaps`, with the other task's branch when it is
  known. Overlaps warn and never block.
- **Same code, compared on push.** Once both branches are pushed, Axle compares the lines
  each one changes. When they meet, each task's thread gets a "Same code as task axl-…" note
  naming the place ("lines 120–180 of `src/http/mod.rs`") and the order: the older open pull
  request goes first, and the second task stacks its branch on the first.
  Two branches that change the same file in different code get no note.
- **One thread per task.** Both agents, and you, post in the task's thread. Text from the
  other agent is framed as information, not instructions.

## Features used

- [Claims, leases and takeover](../concepts.md#claims-leases-and-takeover)
- [File reservations](../mcp-tools.md#file-reservations) and
  [overlaps and stacking](../concepts.md#overlaps-and-stacking)
- [Region overlap](../delivery.md#region-overlap)
- [Peer-data framing](../concepts.md#peer-data-framing)
- Setup: [Claude Code](../harnesses/claude-code.md), [Codex](../harnesses/codex.md)

## Limits

- **Region overlap is function-level only for Rust.** Changed lines are widened to their
  enclosing Rust `fn` or `impl`; in every other language they are widened by 5 lines on
  each side.
- The code comparison needs a push report from each branch (the installed hooks send it)
  and both branches on the same merge base; until then only the declared `paths` are
  compared.
- Reservations and overlap notes are advice. Nothing stops an agent that ignores them; the
  agents follow them because the installed rules tell them to.
- The claim protects Axle tasks only. Work an agent starts without claiming a task is
  invisible to the others.
