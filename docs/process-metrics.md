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
  starts with `fix` in any case (`fix:`, `fix(ui):`, `Fix the …`), and that
  shares at least one changed file with an earlier merge in the same
  repository. Lockfiles (`Cargo.lock`, `package-lock.json`, `yarn.lock`,
  `pnpm-lock.yaml`, `go.sum`, `Gemfile.lock`, `poetry.lock`, `uv.lock` and
  similar) and `CHANGELOG.md` are ignored. It follows up only the most recent
  such merge.
- Either one counts when it merged within 7 days after the merge it follows up
  (exactly 7 days still counts). Merges are ordered by merge time, then number.
- The **follow-up rate** is the number of distinct merges in the period that
  were reverted or fixed forward, per 1,000 merges in the period. A merge with
  both counts once in the rate and once in each of **Merges reverted** and
  **Merges fixed forward**.
- Follow-ups are dated by the merge they follow up, not by when the revert or
  fix merged. Merges from the last 7 days can still be followed up, so their
  numbers are provisional, and the page says so.

The table compares the selected period with the one before it, and the change
is written out (`up 12% (worse)`, `down 5% (better)`, `up 2`). Below it, a
strip shows the last 12 weeks (each ending at the snapshot), with each week's
rate, follow-ups and merges.

Axle records each merged pull request the delivery engine observes, whether a
task holds it or not, with who merged it: from the task page, by auto-merge,
or anyone else. On upgrade, merged pull requests already seen are backfilled
from stored snapshots and linked pull request rows. Those carry no
description, so a backfilled revert is recognised by its title but not linked
to the merge it reverts. An untracked pull request is recorded when the engine
reads it merged (a webhook, for example); one that only disappears from the
open list is not read again. A merge counts in the project of the task that
holds it, else in the project whose repository it is; once a task links it, it
moves to the task's project the next time it is read. Fix-forwards compare up
to 300 changed file paths per pull request; a larger pull request is compared
on its first 300.

## Cycle time

The page shows the number of samples and the average duration for each interval.
Completed samples ended within the selected period. In-progress age is measured
at the report's snapshot time and can include tasks that started before the
selected period.

The intervals use task creation, first claim, and recorded In PR, Merged and
Released milestones. An inferred delivery milestone is excluded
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
counts each reviewed head once.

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
