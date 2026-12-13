# Process metrics

The signed-in **Metrics** page at `/ui/metrics` reports on one project or
all projects. Choose the last 7, 30, or 90 days. The default is 30 days.
The JSON endpoint, `GET /v1/metrics`, uses the same filters and definitions.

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
