# Auto-complete a claimed task once its PR is clean

Task `axl-fb5a9cfe`. Approved by the owner on 2026-11-30.

## Problem

An agent opens a PR, asks for a review, and then often stops: its session ends or goes idle
before the review lands. The task stays `claimed` with a green, reviewed PR until a human
notices. The GitHub poller already reads CI, reviews and review comments for every linked PR,
so it can see when the PR is done and finish the task itself.

## Behaviour

The poller completes a **claimed** task (moves it to `delivering`, exactly as `task_complete`
does) once all of these hold on the linked PR's **current head SHA**:

1. **CI is green.** The stored CI word for the PR is `passing`. The store keeps one CI word
   per head (`update_pr_snapshot` resets it to `none` when the head moves, `set_ci` writes
   only for the stored head), so `passing` always means passing on that head.
2. **The head was reviewed.** At least one of:
   - a PR review (`APPROVED` or `COMMENTED`) whose commit is the head, by someone other than
     the PR's author (an author's reply to a thread is a `COMMENTED` review too);
   - a bot's review receipt for the head in the PR conversation. Codex reports a clean review
     as an issue comment, not a review: `Reviewed commit: `<sha prefix>`` in its
     `codex-review-receipt` comment, or `"commit_sha": "<sha>"` with `"status": "completed"`
     in the `codex-review-state` summary. Only a bot author counts (a GitHub login cannot
     hold `[bot]`; GraphQL reports the author as `Bot`), so an agent cannot fake one.
3. **No unresolved review threads.** Every review thread on the PR is resolved, outdated ones
   included. More threads than one read covers counts as not clean.

Also: the PR is open, not a draft, its head is the stored head, and no reviewer's latest
decision is `CHANGES_REQUESTED`.

When it completes the task it posts a system note in the task thread, "Auto-completed: review
clean, CI green", naming the PR and the head, and records the `done` event with a summary that
links the PR. The completion runs through `Store::complete_task`, so delivery tracking (merge,
release, deploy) carries on as for any completion. The event's actor is the human/system
actor, as for every other GitHub-driven move; the owner is kept as the record of who did it.

### Merged PR (added by the owner, 2026-11-30)

A task still `claimed` when its linked PR is merged into the default branch used to stay
claimed: the stage read Merged, the board kept it in Claimed and showed it as stalled. Now,
when the poller records the merge, a `claimed` **or `blocked`** task is completed the same way
(into `delivering` at Merged, or `done` when Merged is the project's last stage), with the
note "Auto-completed: PR merged". The review does not matter: a merge is the owner's decision.
A blocked task completes too, because the merge resolves the work it was blocked on; its block
detail is cleared by the completion as for any completion. `review`, `planning` and other
statuses are left alone. A merge never triggers the reverse path (the reverse path needs an
open PR before Merged). The same setting gates it.

### Reverse path

If a later review on a **delivering** task, before merge, adds unresolved findings on the
head, the task goes back to `claimed` for its previous owner (same session, a fresh lease),
with a high-importance note in the thread and the existing review wake
(`WakeTrigger::ReviewActivity`). "Later" and "on the head": a review thread that is not
resolved, not outdated, and whose first comment was written after the task entered
`delivering` (the newest `done` event that completed it into `delivering`). Threads that were
already open when the task was completed never reopen it, so a deliberate manual completion is
not bounced back for findings its agent chose to leave.

This applies to any delivering task in a project with the setting on, not only to tasks Axle
completed itself.

### Guards

- Only `claimed` tasks complete; only `delivering` tasks before Merged reopen. `blocked`,
  `planning`, `review`, `requested` and `open` tasks are never touched.
- Head SHA only: the GraphQL read returns the PR's head, which must equal the stored head
  whose CI was read. A new push resets everything (new CI word, no review on the new head).
- Idempotent: both moves are guarded store writes (status, owner session and `version` in
  the `WHERE`), so a race or a second poll of the same state has one winner or none. After a
  completion the task is `delivering`, which the claimed rule ignores; after a reopen the
  thread is still unresolved, which the clean rule refuses.

## Conflict wake (added by the owner, 2026-11-30)

A PR that conflicts with its base gets almost no CI (only the CLA check), so the CI-failing
wake never fires and nobody hears of the conflict. When the single-PR read
(`mergeable_state`) first sees a `claimed` or `delivering` task's open PR as `dirty`, Axle
posts "PR #N conflicts with <base>" (high importance: "rebase onto it, never merge <base>
in") and wakes the owner with the new `WakeTrigger::PrConflict`, through the same routing as
review and CI wakes. Once per head SHA and conflict episode, kept in the task's history as
`pr_conflict` events (`conflicting: true` / `false`, `head_sha`): the same state polled again
does nothing; a known non-conflicting word ends the episode; `unknown` (GitHub still
computing) and the PR list (no word) are no information. A conflicting PR (stored `dirty`, or
GraphQL `mergeable: CONFLICTING`) is never clean for auto-complete. Not gated by
`delivery.auto_complete`: it is a wake, like the CI and review wakes, which have no setting.

## Setting

`delivery.auto_complete` (renamed from the brief's `delivery.auto_complete_on_clean_pr` once
it also covered merges; still one setting), a per-project bool, default **on**, defined in the
settings registry like `delivery.allow_ui_merge`, listed on the Settings page and validated
as a bool. Off: the poller neither completes nor reopens tasks in that project.

No "CI green alone" mode: a repo without a reviewer turns the setting off. A CI-only mode
would complete a task the moment CI passes, before anyone asked for a review, which is the
opposite of what the setting is for.

## Reading the review state

The REST reads the poller makes cannot tell whether a review thread is resolved. One GraphQL
query (`POST {api}/graphql`, or `/api/graphql` on GitHub Enterprise) per candidate PR reads
everything the verdict needs at one point in time:

```graphql
pullRequest(number: $number) {
  state isDraft headRefOid author { login }
  reviews(last: 100) { nodes { state author { login } commit { oid } } }
  comments(last: 50) { nodes { author { __typename login } body } }
  reviewThreads(first: 100) {
    totalCount pageInfo { hasNextPage }
    nodes { isResolved isOutdated comments(first: 1) { nodes { createdAt } } }
  }
}
```

It is a new poller work kind (`Verdict`, one request), planned under the same cycle cap:

- for a `claimed` task whose open PR's stored CI is `passing` and whose review state is not
  `changes_requested`, every cycle (thread resolution leaves no trace in the REST reads);
- for a `delivering` task before Merged, only when its head or review cursors moved since the
  last verdict (and once after a restart), so a PR waiting days for a merge costs nothing.

It runs after the cycle's CI and reviews are applied, re-reads the task and PR rows, checks
the setting, and only then sends the query. A GraphQL failure skips that verdict (a `404`
never marks the repo as inaccessible); a rejected token or rate limit pauses the poller as
for any request.

## Store

No new store method. Completion is `complete_task` with the owner session and `version` as
guards. The reopen is `transition_task` from `delivering` to `claimed`, guarded by status,
owner session and `version` (any stage move, a merge included, bumps `version`, so a merge
racing the reopen wins), keeping the owner and delivery stage, setting a lease, and appending
a new `reopened` event with the note in the same transaction. History stays append-only.
`store_matrix!` tests pin both writes in both backends.
