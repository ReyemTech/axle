# Process metrics

The signed-in dashboard at `/ui/metrics` and the authenticated JSON endpoint
at `/v1/metrics` use one service. Omit `project` or use `project=all` to include
all projects in the authenticated scope. Select a project by its key or ID.
`days` accepts 7, 30 or 90 and defaults to 30. A report has one UTC snapshot
time. Historical observations use an inclusive window ending at that time.

## Measures

- Cycle time runs from task creation to its recorded completion. Stage
  intervals are creation to first claim, first claim to In PR, In PR to
  Merged, and Merged to Released. Both ends of a
  completed stage interval must have been recorded, with implied delivery
  stages excluded. The interval is attributed to the date it ended.
  Aggregate counts and average whole seconds show sample sizes. Open
  intervals are aggregated separately as age at the snapshot, including
  work that started before the historical window. A task currently past
  an implied boundary has no age sample for that boundary.
- Review rounds count positive increases in distinct reviewed Codex heads
  observed by Axle, grouped by PR for observation and summed in the selected
  window. One poll can discover several reviewed heads.
  An unfulfilled request has no reviewed head. Records are attributed to the
  time Axle first observed the head. Relinking a PR retains that history.
  Existing PR totals do not backfill history.
- CI observations record the linked repository, PR number, head SHA,
  observation time, CI state, and the distinct failing names received from
  the GitHub poller with their count. The poller supplies up to five names.
  The causes table counts the state or failing-set changes that include each
  name, with repeated equal sets on one head collapsed. Pending and no-check
  observations leave a failure episode open. A passing observation closes one
  previously failing episode on the same PR and head SHA. A failure on a
  different head followed by a pass is not a flake. The failure episode count
  includes episodes that began or passed within the period. The flake rate uses
  passes in the period, even when the failure preceded it.
  These are Axle-observed episodes. GitHub rerun counts are unavailable.
- The current stall snapshot lists claimed tasks idle beyond their current
  effective project threshold. Activity is the latest of task update,
  holder's last tool call, task events except Needs you bookkeeping, and
  thread posts. The project selector applies and the period does not.
  Refused wake log entries appear as a separate historical count, including
  taskless entries for all projects and task-attributed entries for a selected
  project. The period uses retained log data. Historical stall minutes cannot
  be recovered from current settings and retained logs.

## Implementation

Read each report with a fixed number of set-based queries and use shared
service models for the API and UI. Resolve settings in bulk. Store the CI and
review observations in one scoped append-only table, independent of task-event
history and PR relinking. Keep observations tied to the task and repository
identity captured at the time. Apply normal scope isolation and purge
ordering. Keep route access identical to corresponding signed-in UI and v1
views. Reuse Axle's existing UI components in both themes.

## Delivery health

The follow-up rate (merges reverted or fixed forward within 7 days, per 1,000
merges) is designed in [Delivery follow-up rate](2026-12-14-delivery-followup-rate-design.md).
