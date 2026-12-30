# Process metrics

The signed-in **Metrics** page at `/ui/metrics` reports on one project or
all projects. Choose the last 7, 30, or 90 days. The default is 30 days.
The JSON endpoint, `GET /v1/metrics`, uses the same filters and definitions.

## Delivery health

The **Delivery health** section, at the top of the page, reports what happened
after merges: how many were reverted or fixed forward within a week.

- A **merge** is a pull request merged into its repository's default branch.
  Release pull requests (source branch `release-plz-*`) are not merges.
- A **revert** is a merged pull request whose title starts with `Revert "` or
  matches `^revert(\(.+\))?!?:` (`revert:`, `revert!:`, `revert(scope):`), or
  whose description contains `This reverts commit <sha>` (at least 7 hex
  characters) or `Reverts <owner>/<repo>#N` (the same repository). It follows up
  the merge whose merge commit is `<sha>`, or whose number is `N`.
- A **fix-forward** is a merged pull request that is not a revert, whose title
  starts with `fix` in any case (`fix:`, `fix(ui):`, `Fix the …`), and that is
  linked to an earlier merge in the same repository. It follows up the most
  recent merge it is linked to, checked in this order:
  - its description names the merge: `Fixes #N`, `Closes #N`, `Resolves #N` or
    `Follow-up to #N` (any case; `<owner>/<repo>#N` for the same repository);
  - its task is a subtask of the task holding the merge, or has a `follow-up`
    link to it;
  - it changes lines the merge changed: in the same file, a line range the fix
    changed, as numbered before the fix, overlaps a range the merge changed, as
    numbered after the merge (a *hunk* link). Ranges are inclusive, so a range
    ending on line 12 overlaps one starting on line 12, but not one starting on
    line 13. A pure insertion covers the lines on both sides of it. Both merges
    need recorded ranges: Axle reads them from the merge commit's patch, and a
    merge without them (recorded before ranges were read, or a patch over 300
    files or 20,000 changed lines) gets no hunk link. Lines are compared as
    numbered, so merges in between that shift lines can hide or create an
    overlap.

  A fix that only shares a changed file with an earlier merge is a *possible*
  follow-up: it is recorded but not counted. Lockfiles (`Cargo.lock`,
  `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`, `go.sum`,
  `Gemfile.lock`, `poetry.lock`, `uv.lock` and similar) and `CHANGELOG.md` are
  ignored for that match.
- Planned work is not a follow-up: a fix whose task is a subtask or `follow-up`
  of the merge's task, but was created at or before that merge, never follows
  that merge up.
- Either one counts when it merged within 7 days after the merge it follows up
  (exactly 7 days still counts). Merges are ordered by merge time, then number.
- The **linked follow-up rate** is the number of distinct merges in the period that
  were reverted or fixed forward, per 1,000 merges in the period. A merge with
  both counts once in the rate and once in each of **Merges reverted** and
  **Merges fixed forward**.
- Follow-ups are dated by the merge they follow up, not by when the revert or
  fix merged. Merges from the last 7 days can still be followed up, so their
  numbers are provisional, and the page says so.

The table compares the selected period with the one before it. Percent change
is shown only when the previous period has at least 20 merges and recorded file
history; otherwise it says **not enough history**. File-only matches appear
separately as **Possible follow-ups** and do not affect the linked rate.
**Fixed forward by changed lines** counts the merges fixed forward by a fix with
a hunk link; they are also counted in **Merges fixed forward**. Below
it, a strip shows the last 12 weeks (each ending at the snapshot), with each
week's linked rate, follow-ups and merges.

Axle records each merged pull request the delivery engine observes, whether a
task holds it or not, with who merged it: from the task page, by auto-merge,
or anyone else. On upgrade, merged pull requests already seen are backfilled
from stored snapshots and linked pull request rows. Those carry no
description, so a backfilled revert is recognised by its title but not linked
to the merge it reverts. An untracked pull request is recorded when the engine
reads it merged (a webhook, for example); one that only disappears from the
open list is not read again. A merge counts in the project of the task that
holds it, else in the project whose repository it is; once a task links it, it
counts in the task's project. Fix-forwards compare up
to 300 changed file paths per pull request; a larger pull request is compared
on its first 300.

Merges recorded before fix-forward links existed carry no link, so their
fix-forwards are only possible follow-ups and the rate for those weeks counts
reverts alone. A task linked to a pull request after its merge was recorded is
picked up the next time a merge within a week of it is recorded.

### Time waiting for you

Below the follow-up rate, **Time waiting for you** reports how long work waited
on the owner, as the median (p50), the 90th percentile (p90) and the number of
samples, for the selected period and the one before it. A strip shows each
kind's p50 and samples for the last 12 weeks. Percentiles use the nearest rank:
p90 of three waits is the longest. Each wait is dated by when it was answered.

- **Ready to merge** runs from the start of the last unbroken stretch in which
  the board showed the task's pull request stack **Ready to merge** until a
  pull request of the stack merged. Axle uses the badge's own rule: the task is
  delivering, and every open pull request of the stack has passing CI, a review
  on its current head, no change request, merge state clean and is not in the
  merge queue. A push, red CI, a conflict or any other blocker ends the stretch
  with no sample; the next Ready reading starts a new one. A pull request that
  Axle auto-merged is left out, and so is one closed without merging.
- **Plan approval** runs from a plan's submission until you approved it or
  asked for changes. A plan resubmitted after changes is a new sample. A plan
  still waiting when its task is cancelled or done is not a sample.
- **Blocked on you** runs from a block waiting on you until the task was
  unblocked, resumed, finished or cancelled, or its wait moved to a task or to
  something outside Axle. Updating the block's reason keeps the wait.

The delivery engine reads the stack each time it observes one of its pull
requests, so a Ready stretch starts at the first observation that reads it
Ready, and a blocker that comes and goes between two observations is not seen.
On upgrade, plan approvals and blocks on you are backfilled from task history;
Ready stretches were never recorded, so they start with the next observation.
A wait counts in the project of its task.

### First push to deployed

Below the waits, **First push to deployed** reports how long a change took from
its first push until it was deployed: the p50, p90 and number of samples for
the selected period and the one before it, and a strip with each of the last 12
weeks' p50 and samples. Each sample is dated by its deployment.

- The **first push** is the earliest of when one of the task's pull requests was
  opened on GitHub (its `createdAt`) and when one was linked to the task. A pull
  request opened before it was linked counts from its opening.
- The change is **deployed** when the task reaches its Deployed stage. A task
  that reaching Released finished (Released was its project's last enabled
  stage then) counts as deployed at Released, and keeps that sample if
  Deployed is enabled later. A project whose stages end before Released has no
  samples.

The same span is also a row of the cycle-time table
(averages and in-progress ages). On upgrade, the first push and deployment of
existing tasks are backfilled from their pull request links, the stored pull
request reads and their stages; a pull request Axle has not read since it
started reading `createdAt` counts from its link. A sample counts in the project
of its task.

### How Delivery health is read

Delivery health reads its facts directly (merges, wait episodes and the task-flow
first push and deployment). There is no rollup table, so every count and percentile
is exact:

- **Follow-ups** are counted in the database by whole day before the snapshot: at most
  180 rows, not one per merge. Every window the page shows (the period, the one before
  it and each of the 12 weeks) starts and ends a whole number of days before the
  snapshot, so adding up its days gives exactly the per-merge count.
- **Owner waits and first push to deployed** read their samples in the window, so the
  p50 and p90 are exact. A log-bucketed histogram rollup would only approximate them.

Measured with `tests/bench_stats.rs` (`delivery_health`) at full scale in a release
build: 200,000 merges, 100,000 owner waits and 50,000 tasks over 400 days.

| Read | Postgres | SQLite |
|---|---|---|
| The three reads, 12-week window (84 days) | 19–36 ms | 60–111 ms |
| The three reads, 90-day period and the one before (180 days) | 39–61 ms | 124–242 ms |
| Whole metrics report, 30 days | 127–151 ms | 233–278 ms |
| Whole metrics report, 90 days | 194–203 ms | 318–407 ms |
| Home's delivery line | 11–14 ms | 25–39 ms |

The SQLite ranges come from a machine running other builds at the same time. A
rollup is worth adding only if these miss their targets on a real server: under
100 ms for the three reads and under 300 ms for the page.

### What the page costs

`/ui/metrics` makes 10 store calls whatever the history (the session, the process
report's four reads, run at once, and velocity's five), pinned by
`query_count::metrics_calls_do_not_grow_with_history`. None of its statements reads
more than its window: the follow-up days check each merge's changed files by key and
count possible follow-ups only from the window, the feature flow aggregates each tree
once, and the guardrail rules read the `checked` events through their own partial
index (`task_events_checked`).

`tests/bench_ui.rs` (`metrics_page`) GETs the page over 30 and 90 days, for every
project and for one, on `Seeder::metrics`' history (feature trees, six spans per
task, two `checked` events per task, eight files per merge, merge-queue events and
releases), and on Postgres prints the plans of its heaviest statements:

```sh
AXL_BENCH_SCALE=1 AXL_TEST_PG_URL=… cargo test --release --features pg-tests --test misc bench_ui::metrics_page -- --ignored --nocapture
```

At full scale (5,000 tasks, 200,000 merges, 1.6 million merge files), best of five in
a release build on a machine running other builds:

| Page | Postgres before | Postgres after | SQLite before | SQLite after |
|---|---|---|---|---|
| 30 days | 858 ms | 225 ms | 52.8 s | 262 ms |
| 90 days | 1,150 ms | 586 ms | not run | 486 ms |
| 30 days, one project | 831 ms | 585 ms | not run | 193 ms |
| 90 days, one project | 1,254 ms | 941 ms | not run | 423 ms |

The SQLite page spent almost all of its 52.8 seconds counting possible follow-ups: the
planner sought the repository's merges by time instead of the follow-up index, so each
merge read every later merge of its repository. A one-project page still spends most of
its time choosing the window's merges of that project (`delivery_followup_days` and
`velocity_merges` on Postgres).

## Cycle time

The page shows the number of samples and the average duration for each interval.
Completed samples ended within the selected period. In-progress age is measured
at the report's snapshot time and can include tasks that started before the
selected period.

The intervals use task creation, first claim, and recorded In PR, Merged and
Released milestones; the last row is [first push to deployed](#first-push-to-deployed). An inferred delivery milestone is excluded
when calculating durations. The created-to-done row includes tasks that finish
without a pull request. Each interval uses the task's first traversal of its
milestones, so a release and reclaim do not start a new sample.

Completed samples are read from an hourly rollup that Axle keeps up to date as tasks
change, so the page costs the same however much history the server holds. A reopened
task's earlier completion leaves the created-to-done row until it is done again.
`axl stats rebuild --domain task_flow` recomputes the rollup if it ever drifts (see
[the CLI](cli.md)).

## Reviews and CI

**Review rounds by pull request** counts newly observed Codex-reviewed heads
within the period. A poll can discover more than one review round, and a pending
review request does not count. Review totals and the report window use Axle's
observation times. Relinking a pull request keeps earlier observations and
counts each reviewed head once. Under the table, the **95th percentile** of those per-PR
counts (nearest rank) says how many rounds most pull requests needed in the period.

**CI failures by check** counts observations of each reported failing check
name. Axle retains up to five check names per observation. Repeating the same
state and set on the same pull request head adds no observation. A new failing
set may include a check that was already failing.

**Episode-level flake rate** is the share of observed failure episodes that
ended in a pass on the same pull request and head SHA during the period.
The denominator includes episodes that began or passed during the period. A
passing result on a newer head does not close an older head's episode.
Pending and missing results leave the episode open. Axle observes state
changes and does not have GitHub's rerun counts. Review and CI observations
start when this feature begins collecting them. Existing PR snapshots do
not backfill the history.

For all projects, the episodes are kept as Axle records each CI observation, so the flake
rate costs the same however much CI history the server holds; `axl stats rebuild --domain
ci_episodes` recomputes them if they ever drift. A single-project report reads that
project's own observations.

## Velocity and feature flow

These numbers are shown on the [Metrics page](web-ui.md#metrics). Each one reads a
window (a project or all, a start and an end) and never calls GitHub. Weeks and days are
trailing: the latest week is the 7 days before the snapshot, the latest day the 24 hours
before it. Percentiles are nearest rank (p50 is the middle value, p90 the value at or
above 90% of them).

- **Merged PRs by type** counts each week's non-release merges into the default branch by
  the conventional type of the title: `feat`, `fix`, `perf`, `refactor`, `docs`, `test`,
  `chore`, `revert` (GitHub's `Revert "…"` titles too), else `other`.
- **PR lead time** is opened to merged, p50 and p90 per week. **PR size** is the lines
  added plus deleted in the PR's counted files (lockfiles and `CHANGELOG.md` left out, as
  for follow-ups), p50 and p90 per week. Both are recorded with each merge since this
  release, and backfilled from the PR snapshots Axle still holds (30 days); an older merge
  reads "not recorded" and is left out of the percentiles. Merges recorded before this
  release whose file list Axle read while the PR was open (nearly every one) had no line
  counts captured and recorded zero lines; they now read "not recorded" for size.
- **Feature cycle time** is, for each feature done in the window, its tree's first claim to
  the feature's done. A feature is a top-level task that is done and has at least one PR on
  itself or any of its subtasks. **Steps per feature** counts its subtasks at any depth
  that were not cancelled.
- **Where feature time goes** splits a feature's cycle time into buckets: agents working,
  blocked on another task or outside party, waiting on your plan approval, blocked on you,
  ready to merge, in review or delivering, and merged, waiting for release. Merged, waiting
  for release runs from the tree's last merge until that task was released, and is taken
  out of in review or delivering; it is shown only when a week has some (the project has
  the Released stage). A merged stage Axle filled in at release time counts 0, and a
  released stage filled in at deploy time counts merged to deployed. A bucket is the union
  of its stretches on every task of the tree, so two subtasks worked at once count that time
  once.
- **WIP by status** counts, for each day, the tasks that spent any time claimed (or
  planning), blocked (on anything, you included), in review or delivering that day; a task
  counts once per status per day. Review and delivering stretches are recorded since this
  release and rebuilt from task history by the timeline backfill; a done task that became
  delivering because a PR was linked to it later is rebuilt only when Axle resumed it.
- **Release cadence** is the number of versions released in the window and the time
  between a project's consecutive releases (p50, p90); **release lag** is merged to released
  for each task released in the window.
- **Merge-queue health** counts merge groups formed, merged and invalidated (from GitHub's
  `merge_group` webhook) and PRs dequeued without merging (from the webhook and Axle's reads
  of the queue, which carry the reason). **Queue failure rate** is the dequeues for failed
  checks over merged plus dequeued. This history starts when the server is upgraded to this
  release: GitHub keeps none to backfill.

## Guardrail rules

**Guardrail rules** (`guardrail_rules` in `GET /v1/metrics`: `rule`, `blocked`,
`overridden`) counts, per rule id, the [`axl check`](guardrails.md) runs recorded in the
period where the rule blocked (failed, no reason) and where it was overridden (failed, with
a reason). Every run counts once, even when it was recorded on several tasks the session
holds on the branch; checking the same head twice counts twice. Passed
and skipped outcomes are not counted. Rows are sorted by blocks, then overrides. A rule
overridden as often as it blocks is marked as likely too strict.

## Current stalls and refused wakes

**Stalled tasks now** lists claimed tasks whose idle age reaches the project's
current `work.stall_minutes`. Axle measures activity using the task's latest
update, holder tool call, task event or thread post. Needs you snoozes and
dismissals do not refresh activity. The period selector does not change this
snapshot.

**Refused wakes** counts retained refused wake attempts within the selected
period. A project report counts attempts associated with that project's tasks.
An all-project report includes taskless wake attempts. The wake log can be
pruned. Axle cannot reconstruct historical stall time from the log and current
stall settings.
