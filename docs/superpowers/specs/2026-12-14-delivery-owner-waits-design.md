# Delivery owner waits

Delivery metrics 2/4 (Axle task `axl-fe0a179b`, under the parent task "Metrics: reverts
and fix-forwards per 1,000 merges"). It adds **Time waiting for you** to the Delivery
health section of [Process metrics](2026-12-09-process-metrics-design.md), after the
[follow-up rate](2026-12-14-delivery-followup-rate-design.md). User-facing definitions are
in `docs/process-metrics.md`; this document records how the facts are collected and why.

## Goal

Report, per project or for all projects and over the selected 7, 30 or 90 days, how long
work waited on the owner: p50, p90 and the sample count for three kinds of wait, against
the previous period and over the last 12 weeks.

- **Ready to merge:** from the start of the last unbroken Ready stretch until the merge.
  A push or red CI (any blocker) ends the stretch with no sample. Auto-merged PRs are
  excluded.
- **Plan approval:** from submitted until approved or changes requested.
- **Blocked on you:** from blocked waiting on the human until unblocked or changed.

Percentiles are exact (nearest rank) over the samples, computed on read: the windows are
bounded, so no rollup is needed (phase 4 benchmarks this).

## Facts

Migration `202612142058_delivery_waits.sql` (same name for SQLite and Postgres) adds one
scoped table, `delivery_waits`: an episode per row with `task_id`, `kind`
(`ready_to_merge`, `plan_approval`, `blocked_on_you`), `started_at`, `ended_at` (NULL
while open), `outcome` (`answered` is a sample; `broken`, `auto_merged` and `dropped` are
not) and, for a merge, the PR's `repo` and `number`. A partial unique index keeps at most
one open episode per task and kind, so racing writers leave one.

The table carries `scope_id NOT NULL` with the scope triggers on SQLite, forced row-level
security, the `axl_scope` policy and `scope_id`-leading indexes on Postgres. It is in
`PURGE_ORDER`, the archive export (ready stretches cannot be recomputed) and the
project-merge remap by `task_id`. There is no foreign key; the reader joins `tasks`, so a
deleted task's episodes are not counted.

## Writers

The shared rules are pure functions in `store::delivery_waits`.

- **Ready to merge.** `Projector::project`, after it wrote an open PR's rows, calls
  `delivery::engine::waits::reading`: the board badge's own rule
  (`service::delivery::readiness::merge_readiness` over the task's `task_prs`, only for a
  `delivering` task, as `ShipTag::with_readiness` does), dated by the clock when it is
  judged, since it reads the rows as they stand then, not the snapshot. Readings are read,
  judged, dated and written under one in-process lock (the server is a single replica),
  which a merged or closed PR's step also holds through its row update: a reading written
  later is never older than one before, and none is judged on a row a merge is moving. A
  stack with no open PR left reads Not ready. Unknown (merge
  state not read yet) changes nothing. A merged or closed PR ends the stretch in
  `DeliveryService::apply_change` (`waits::terminal`), before the row moves, on every path
  that moves it (the engine, a merge from the task page): once the row says merged or
  closed nothing projects the PR again, so a step that failed after would be lost. The
  write names the PR, and the store finds the task holding it by repo and number while its
  row is still open, in the write's transaction, so a row already merged or closed changes
  nothing and a re-read never ends a later stretch. Unlinking or relinking a PR
  (`pr_unlinked`, `pr_relinked`) drops the open stretch in the event's transaction.
  `Store::record_ready_wait` applies `ready_step` in one transaction (on Postgres under the
  task's row lock): Ready opens an episode when none is open and the reading is not older
  than the task's latest episode change, or notes its time (`seen_at`) on the open one; Not
  ready ends the open one as `broken` unless it is older than `seen_at`; a merge ends it at
  the merge time (never before its start) as `answered`, or `auto_merged` when Axle's
  records say its auto-merge merged it (the same lookup as
  `delivery_merges.merged_by_kind`). A store error fails the projection, so it is retried.
- **Plan approval and blocked on you.** `insert_event` (both backends) runs
  `follow_task_event` in the event's transaction for every event that can move a task's
  status, plan or wait (`follows_event`). It reads the task row as the event leaves it and
  applies `task_wait_changes`: a plan waits while `plan_state = 'submitted'` on a task
  that is not done or cancelled, and is answered when it leaves for `approved` or
  `changes_requested` (else dropped); a block waits while `status = 'blocked'` and
  `waiting_kind = 'human'`, and any way out of it answers it. The row, not the event kind,
  decides, so a block update that keeps the wait keeps the episode.

## Backfill

The migration reads `task_events` per scope. A `plan_submitted` followed by
`plan_approved` or `plan_changes_requested` (before another submission, a cancel or done)
is an answered episode; a `blocked` event with `waiting_on.human` is answered by the next
event that leaves the block (`unblocked`, `claimed`, `done`, `cancelled`, `released`, …) or
a `block_updated` that moves the wait elsewhere. A submission or block with no such event
on a task still in that state opens an episode, keyed by the event's id. Ready stretches
were never stored, so they start with the engine's next observation.

## Output

`service::process_metrics` reads `delivery_wait_samples` (answered episodes that ended in
the window, filtered by the task's project or one merged into it) once, and returns
`delivery.owner_waits` on `GET /v1/metrics`: one entry per kind with `current`,
`previous` and 12 `weeks`, each with `samples`, `p50_seconds` and `p90_seconds`. The page
shows a table (p50, p90, samples, the previous period) and a 12-week p50 strip.

## Known limits

- A Ready stretch starts at the first observation that reads it Ready; a blocker that
  appears and clears between two observations is not seen. Review-round marks written by
  the rules between observations are read at the next one.
- The badge's review-thread rule is covered by the `delivering` status, as on the board.
- Merging one PR of a stack ends the stretch; the remaining PRs start a new one at their
  next Ready reading.
- A block on the human set by a `block_updated` is backfilled only from a `blocked` event;
  the live writer follows both.
