# Needs you, step 2: a grace period for agent-side problems — implementation plan

> Step 2 of 4 of `docs/superpowers/specs/2026-12-04-needs-you-triage-design.md`
> (task axl-13aaa703). Stacked on step 1 (PR #163, `feat/axl-c99065e5-stacked-merges`).

**Goal:** Needs you shows a decision at once and an agent-side problem only once it has lasted
its project's grace period. "Waiting" counts from when the problem started. A blocked task
that waits on a task with a decision card folds into that card.

**Architecture:** Every card kind has a class (`Need::class`): Decision or Problem. One
helper, `escalate_after(settings, kind)`, says how long a kind waits before it shows (`None`:
never). Each Problem builder computes the problem's start and drops the card when it is
younger than that. Because hidden cards are never built, the strip's count and the top bar's
count (both `needs_you(..).len()`) only count cards that are shown.

**Builder's calls (spec "Left to the builder"):**

- **Stalled waits the stall trigger only, not the grace period on top.** `work.stall_minutes`
  is already the project's grace period for a quiet agent, tuned in minutes; adding 6 hours
  would hide a dead session for most of a working day. `escalate_after(Stalled)` is zero.
- **Start times live in two new `task_prs` columns:** `ci_failing_since` and `closed_at`
  (when Axle first saw the PR leave `open`, merged or not). GitHub's `closed_at` is not read
  by the poller today; `merged_at` is, and seeds `closed_at` for a merge. One column for both
  ends, so the backfill gives every existing closed or merged PR the same start.
- **Folding:** a "Blocked on you" task waits on the human, so it has no `waiting_on.task`
  (the field is one of human, task or external). Folding therefore covers the blocked tasks
  that wait on a task (`waiting_on.task`): they never had a card of their own, and now each
  appears on its task's Decision card as "Also unblocks: <title>".

## Tasks (tests first in each)

### 1. Setting and classes (unit tests in `src/ui/needs.rs`, `src/settings.rs`)

- Tests: `needs_you.escalate_after_hours` validates 0–168 per project, default 6;
  `escalate_after` gives zero for every Decision kind and for Stalled, the escalate hours for
  the other Problems, 0 hours for the setting at 0; conflict and overlap use
  `conflict_after_hours` only when it is set (project or owner), where 0 is never.
- `KeySpec` for the new key; `Effective::escalate_after_hours`,
  `Effective::conflict_after_hours_set`; `Need::class`, `escalate_after`. Settings UI words:
  "At once" for 0.

### 2. Store: start times (`store_matrix!`, `tests/store_delivery_github.rs`)

- Tests: `set_ci` to failing sets `ci_failing_since`; failing again on a new head keeps it;
  pending keeps it; passing clears it. A snapshot that closes or merges the PR sets
  `closed_at` (from `merged_at` for a merge), a later snapshot keeps it, a reopen clears it.
- Migration `YYYYMMDDHHMM_needs_you_since.sql` (both backends): the two columns; backfill
  `ci_failing_since` for PRs failing now and `closed_at` for PRs not open, to the migration
  time.
- `TaskPr` fields, `pr_cols!`/`pr_from` in both backends, the guarded writes in `set_ci` and
  `update_pr_snapshot`. No new trait method, so no new metered or pausing delegates.

### 3. Poller (`tests/github_poller.rs`)

- Test: a PR whose CI goes red gets `ci_failing_since`; a push still red keeps it; green
  clears it.

### 4. Cards (`tests/ui/needs.rs`)

- Tests: CI failing hidden inside the grace period and not counted in the top bar; shown
  once past it with "waiting" from `ci_failing_since`; shown at once with the setting at 0;
  a review of a task the human created shows at once, an agent's waits; folding.
- `delivery_needs`, `conflict_needs`, `overlap_needs`, the review cards: start times and the
  grace check. Fold pass after all cards are built; template line "Also unblocks".

### 5. Docs

- `docs/configuration.md` (the new key, the conflict key's fallback), `docs/web-ui.md`
  (classes, grace period, waiting, folding).

### 6. Verify

- Targeted tests, `cargo test --test migrations`, `cargo fmt --check`, clippy with
  `pg-tests`, Postgres run of the store tests.
