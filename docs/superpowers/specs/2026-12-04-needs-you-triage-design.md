# Needs you: only real decisions, a compact strip, snooze and dismiss

Task: axl-e8cf9449. Status: design, awaiting the owner's approval.

## Why

"Needs you" is the strip of attention cards at the top of the Board and Overview. It is
meant to hold what only the human can do. In practice it piles up and pushes the board off
the screen. On 2026-12-04 it held 12 cards:

| Cards | Kind | Real decision for the human? |
|---|---|---|
| 6 | Merged elsewhere (#124, #137, #143, #151, #154, #156) | No. Five merged into their stack parent's branch, which is the normal end of a stacked PR. #137 merged into `main`, but the task's stage never moved past In PR (the stuck-delivery bug PR #159 fixes). |
| 1 | CI failing (#159) | No. Green again minutes later; its agent was already told. |
| 1 | Blocked on you (iac migration) | Duplicate. It waits on the plan card next to it. |
| 3 | Review (sail ×2, iac) | Mostly agent hygiene: agents that never complete their own reviewed work. |
| 1 | Approve plan (iac monitors) | Yes. |

Each card is tall: full plan text, reply boxes and actions inline, four to a row. So even a
handful of cards fills the viewport.

The "waiting" time is also misleading: delivery cards use `pr.checked_at`, which the poller
updates every cycle, so a two-day-old problem reads "waiting 1m".

The owner chose all three remedies: **A** stop false cards at the source, **B** a compact
strip, **C** per-card snooze and dismiss.

## Goals

1. A card appears only for something the human must decide or do, or for an agent-side
   problem that outlived a grace period.
2. The strip never takes more than one line of the board unless the human opens it.
3. The human can push a card out of the way (snooze for a while, or dismiss for good), and it
   comes back by itself when its situation changes.
4. "Waiting" means how long the human has actually been waited on.

## Non-goals

- No change to how agents are told about problems (wakes, system mail). They are already
  told at once; this design only changes when the human is told.
- No notification channels (email, push). Needs you stays an in-UI surface.
- No per-user state. Axle has one human owner; snoozes and dismissals are global.

## Anti-goals

- A real decision hidden or delayed: plans, work requests, blocked-on-human and questions
  with quick replies must show at once and are never auto-deferred.
- A card that silently disappears while the problem persists. Snoozed and dismissed cards stay
  countable and findable on the full page.

## Approaches considered

| | Approach | Trade-off |
|---|---|---|
| A | Fix the sources: stacked merges, missed merges, agent-first grace period, folding duplicates | Removes the noise itself. Touches delivery logic and every card kind. |
| B | Compact strip plus a full Needs you page | Small and safe. On its own it hides noise rather than removing it. |
| C | Per-card snooze and dismiss | Cheap escape hatch. On its own it makes the human do the clean-up. |

The owner picked **A + B + C**: A for volume, B so a bad day can never take over the board,
C for what is left.

## Design

### Card classes

Every card kind belongs to one of two classes:

- **Decision** (shown at once, never deferred): Approve plan, Work request, Blocked on you,
  No progress, Reply (a human-due message at or above `needs_you.min_importance`, or one
  with quick replies), Handoff ready, Handoff loaded, Review cap reached.
- **Problem** (agent first, human after a grace period): CI failing, PR closed unmerged,
  Merged elsewhere, PR conflict, PR overlap, Stalled, Review.

A **Problem** card shows only once it has lasted its project's
`needs_you.escalate_after_hours`. This generalises `needs_you.conflict_after_hours`, which
today applies to PR conflict and PR overlap only:

- New setting `needs_you.escalate_after_hours`, integer hours, default **6**, 0 means "show
  at once". It is a project setting, like the others in `needs_you.*`, so it shows in
  Settings automatically.
- `needs_you.conflict_after_hours` is kept, and still wins for conflict and overlap when it is
  set for a project. When it is unset, those kinds use `escalate_after_hours`. (Builder: read
  it through one helper, `escalate_after(kind)`.)
- **Stalled** keeps its own trigger (`work.stall_minutes`) and then also waits
  `escalate_after_hours`. Builder's call if that double delay proves too long in tests; the
  default for stalled may instead be "the stall trigger only". Say which in the plan.
- **Review** escalates after the grace period, measured from when the task entered `review`.
  A review requested by the human (task created by `human`) is a Decision and shows at once.

### Problem start times ("since")

A grace period needs a stable start, not `checked_at`:

- **CI failing:** when the PR's CI state last changed to failing. Record it as a column on
  `task_prs` (`ci_failing_since`), set by the poller when it writes `failing` from any other
  state, and cleared when CI leaves `failing`.
- **PR closed unmerged / Merged elsewhere:** the PR's `closed_at` / `merged_at` from GitHub,
  stored when the poller sees the transition (columns, or the existing PR event if one
  already carries the time; builder checks).
- **PR conflict / overlap:** unchanged (the conflict event's time).
- **Stalled:** unchanged (last activity).
- **Review:** the task's `review` status event time.

The card's "waiting" shows time since that start, so a two-day-old problem reads "2d".

### Fix: stacked merges are not "merged elsewhere"

PR #150 records a PR's stack parent (`task_prs.stacked_on_task`, `stacked_on_number`).

- A PR merged into a branch that is the head branch of its recorded stack parent (an open or
  merged PR of another task, or an earlier PR of the same task) is **merged into its stack**,
  not a stall. Its task waits at In PR with the note "Merged into #N's branch; follows #N".
- When the parent PR merges into the default branch, the child's stage moves to Merged too,
  and on through Released like any other merged PR. If the parent itself merged into its own
  parent, follow the chain to the root.
- If the parent PR is closed unmerged, the child becomes a real "PR closed unmerged"
  Problem card (the work never reached the default branch).
- The stack record must survive the merge: the poller must not clear `stacked_on_*` when a
  child merges into its parent's branch. (Builder checks the current clear-on-base-change
  rule.)
- "Merged elsewhere" remains for a merge into an unrelated non-default branch.

### Fix: a merge into the default branch is never a card

If a delivering task's PR is merged into the repo's default branch but its stage is still
before Merged, that is Axle's own lag (PR #159's subject). The card builder treats it as no
card; the poller's reconciliation (from #159) moves the stage. This design depends on #159
landing first and stacks on it.

### Fold duplicates

A "Blocked on you" card whose task `waiting_on` names another task that itself has a
Decision card (typically an Approve plan) is not shown on its own. The other card gets a
line: "Also unblocks: <task title>". Same for blocked-on-human tasks whose unblock text
names a plan task id. Builder: folding uses `waiting_on.task` only; text matching is out of
scope.

### Compact strip (B)

On the Board and Overview, Needs you becomes one line:

```
◉ Needs you 4  ·  1 plan  ·  1 work request  ·  2 CI failing        Open ▸   (2 snoozed)
```

- The counts are by kind, in the card order (Decision kinds first), with each kind's label in
  words (PRODUCT.md: no glyph or colour carries meaning alone).
- **Open** expands, in place, a compact list: one row per card with the kind, title (link),
  project, agent, waiting time and a primary action. For example: Approve (plan), Approve
  (request), Reply (blocked, opens the reply box inline), Open PR (CI failing). Each row also
  has a small Snooze menu and Dismiss (C).
- No plan text and no reply boxes in the strip, except a reply box opened from a row.
- The expanded state is remembered per browser (`localStorage`, wrapped in try/catch), so a
  human who wants it open keeps it open.
- When there are no cards the line is hidden, as today.
- The top bar's "N need you" count stays and links to the full page.

### Full page (B)

`/ui/needs` is a new full page (`/ui/needs-you` stays the strip's fragment route
for htmx). The page:

- shows today's full cards (plan text, reply boxes, all actions), grouped by kind;
- has a **Snoozed** and a **Dismissed** section, collapsed, with Unsnooze / Restore;
- is in the main nav as "Needs you" with the count.

### Snooze and dismiss (C)

- **Snooze:** 1 hour, 4 hours, until tomorrow 09:00 (server's configured time zone, or UTC),
  1 week. The card is hidden until then.
- **Dismiss:** hidden until its situation changes.
- **Comes back when its situation changes**, for both: each card has a *fingerprint*, a short
  hash of the fields that define its situation. A snooze or dismissal stores the fingerprint
  it was made for, and stops applying when the card's current fingerprint differs.
  Fingerprints by kind (builder may refine):
  - Approve plan: the plan message id (a new plan brings it back).
  - Blocked on you / No progress: the block reason and `since`.
  - Reply: the message id (each message is its own card).
  - Work request: the task version.
  - CI failing: head SHA plus the failing check names.
  - PR conflict / overlap / closed / merged elsewhere: PR number plus head SHA.
  - Stalled: the last activity time.
  - Review: the time the task entered review.
  - Review cap: PR number plus the round count.
  - Handoffs: the handoff id.
- Store: one table, `needs_you_hides` (`card_key TEXT PRIMARY KEY`, `fingerprint TEXT`,
  `until TIMESTAMP NULL` (NULL means dismissed), `created_at`). `card_key` is `kind:subject`
  (for example `ci-failing:<task id>`, `reply:<message id>`). Migration
  `YYYYMMDDHHMM_needs_you_hides.sql` in both backends; store methods per AGENTS.md (trait,
  both backends, metered and pausing-store delegates); `store_matrix!` tests.
- Rows whose card no longer exists are pruned lazily (on read, or by the existing cleanup
  tick; builder's call).
- Snoozed and dismissed cards are not counted in the strip's or top bar's number; the strip
  shows "(N snoozed)" as a link to the full page's section.
- Each hide and unhide is recorded as an event in the history for the card's task, when
  the card is about a task (history is append-only).

## Order of delivery (each its own PR and subtask)

1. **Stacked merges and the merged-to-default rule.** Delivery and poller, stacked on #159.
   Removes the bulk of today's false cards.
2. **Grace period for Problem cards.** `needs_you.escalate_after_hours`, stable start times (migration),
   honest "waiting", folding duplicates.
3. **Compact strip and full page.** Templates, CSS, routes, UI tests.
4. **Snooze and dismiss.** Migration, store, actions, page sections, UI tests.

Each PR updates `docs/web-ui.md` and `docs/configuration.md` where the user sees a change.

## Left to the builder

- Exact column names and where start times live (new columns vs. existing events).
- Whether Stalled gets the double delay (say which in the plan).
- Fragment route naming and how the strip and page share card-building code.
- The row layout within DESIGN.md's tokens and components.

## Answers to the builder check

1. **Base and scope of PR 1.** Branch it from #159's branch (`feat/axl-a48b951d-delivery-state`).
   #150 records `stacked_on_*` and retargets children when a parent merges. Neither #150 nor
   #159 makes a child that merged into its parent's branch follow the parent to Merged; that
   is new work in PR 1, in the poller's stage transitions as well as in the card builder.
2. **Default branch.** It is already known: `default_branch` comes with each PR's base repo
   from GitHub (`src/service/delivery/github.rs`) and is stored (`src/store/github.rs`).
   `stall()` gains a check: merged into the default branch means no stall.
3. **Start times for rows that already exist.** The migration that adds them is part of PR 2,
   not PR 4. Existing problems get their start set to when PR 2 deploys. So they stay hidden
   for one grace period, then show, which matches the intent: the agent gets a chance first.
4. **CI failing start versus fingerprint.** These are two different things. The grace period
   runs from when the PR first went red and stays running across new pushes while it stays
   red; it resets only once CI passes. The snooze fingerprint (head SHA plus failing checks)
   only decides whether a snoozed card comes back: a new push that still fails brings it back.
5. **Existing dismiss actions.** A Reply card's Dismiss keeps archiving the message; that is
   its own meaning, so Reply gets Snooze but no second Dismiss. The Stalled card's dismissal
   moves onto `needs_you_hides`: migrate existing stall dismissals into it, then drop the old
   route; one Dismiss per card.
6. **Counts.** The strip and top-bar counts include only cards that are shown: past their
   grace period, and not snoozed or dismissed. "(N snoozed)" counts snoozed or dismissed
   cards that have passed their grace period. Problems still in their grace period are not
   counted anywhere.
7. **Human-created reviews.** `created_by == Actor::Human` only.
8. **Zero values.** Each setting keeps its own meaning of 0: `conflict_after_hours` 0 means
   never, and `escalate_after_hours` 0 means at once. "Unset" means not set for the project or
   globally, so the built-in default applies; conflict and overlap use
   `conflict_after_hours` only when it is set somewhere.
9. **Routes.** Keep `/ui/needs-you` as the fragment, so existing htmx callers and tests are
   unchanged. The full page is `/ui/needs`.

## Decisions made by the coordinator (owner may override)

- Default grace period 6 h, reusing the conflict setting's precedent.
- Review cards are Problems, not Decisions, unless the human created the task.
- Snooze presets: 1 h, 4 h, tomorrow 09:00, 1 week.
- Global (not per-user) hides, since Axle has one owner.
- Strip expanded state per browser, not stored server-side.
