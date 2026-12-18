# Task timeline: spans and zoomable chart

**Status:** design for implementation steps 2–5; this document is step 1 only.

## Goal

Show the elapsed history of one task, or a parent and its children, as named lanes and
intervals. The timeline is explanatory: task events and delivery records remain authoritative.
The page must still convey the same sequence when JavaScript is disabled.

## Existing sources and assumptions

- `task_events` is append-only and records status transitions such as `claimed`, `blocked`,
  `unblocked`, `released`, `review`, `delivering`, and `done`. Event ordering is
  `(created_at, id)`; timestamps alone can tie.
- `delivery_waits` already models plan approval, human blocks, and ready-to-merge episodes.
  Its open rows have `ended_at = NULL`; ready-to-merge history begins only when observed by
  the delivery engine. Metrics owner-wait uses this table, including its `outcome` rules.
- `delegations` records hook-observed child work, and `task_prs` records a task's linked PRs.
  Neither is a complete push/review/CI history.
- Assumption: use UTC RFC3339 timestamps consistently, and use source identifiers in `ref`
  to make imported/written spans idempotent. A PR number alone is not globally unique; refs
  include repository identity. Do not infer exact events where the source stores only current
  state; mark the span as observed or estimated in its label.

## Read model

Add a scoped `task_spans` table, with one row per interval or point event:

| Column | Meaning |
| --- | --- |
| `scope_id`, `task_id` | Required tenant and owning task; task FK is scoped. |
| `lane` | One of `owner`, `agent`, `ci`, `review`, `delivery`, `delegation`, `push`. |
| `kind` | Stable event/interval kind, e.g. `claimed`, `blocked`, `push`, `ci_episode`. |
| `started_at` | Required UTC timestamp; point events have equal start and end. |
| `ended_at` | Nullable only for a live interval. |
| `ref` | Nullable source identity: event id, delegation id, or repo/PR/head/round key. |
| `label` | Short, safe-to-render display text; never executable markup. |

Use primary key `(scope_id, id)` with generated `id`; add a unique source key for non-null
`ref` (scope, task, lane, kind, ref) and indexes on `(scope_id, task_id, started_at, id)`
and `(scope_id, task_id, lane, started_at)`. Enforce scope immutability and Postgres RLS as
for other scoped data. Keep rows append-oriented: closing an open interval only sets
`ended_at`; do not rewrite its start or source identity. Same-time ordering is stable by `id`.

Lanes are visual grouping, not mutually exclusive task states. Owner waits and agent work may
overlap. A point event is a thin mark; an interval spans its start and end. A child task's
spans remain owned by that child; parent reads add a child identity to each returned span.

## Writers and interval rules

Span writes share the transaction that records the source transition when practical. They use
source identity as an idempotency key and must tolerate replay. All state-derived interval
closures are guarded so only the matching open span is ended.

- **Claims and agent work (`agent`):** on `claimed`, start `work` for the claim/lease epoch;
  close it on `blocked`, `review`, release, force release, reopen, done, cancellation, or a
  new claim. Renewals do not split work. Claim event id / lease epoch identifies the span.
- **Blocks (`owner` or `agent`):** every `blocked` transition creates a point `blocked` marker.
  If `waiting_on.human`, open `owner_wait`; close on the next event that leaves/changes that
  wait. If the task is blocked on another task or external party, use `agent` lane `blocked`
  interval and label its wait kind. Do not label all blocked time as owner time.
- **Delegations (`delegation`):** hook/service writes start and stop intervals keyed by
  delegation id, using captured start/stop times. If a stop was not observed, leave open and
  label it as live/unknown; do not synthesize a stop from task completion.
- **Pushes (`push`):** record every distinct observed head update as a point span with repo,
  PR number, and full head SHA in `ref` or source key. Never upsert a task's latest push over
  its earlier pushes. Duplicate webhook/poller observations of the same head dedupe.
- **Review rounds (`review`):** open a round interval when Axle issues/records a review
  request; close it when the corresponding review result arrives or the request is superseded
  by a new head. Identify it by PR, head, and round/request mark. Store result in `kind` or
  `label`; don't treat a review comment as a completed round without a paired request.
- **CI episodes (`ci`):** start on first observed pending/failing/running state for a PR head;
  close when checks settle to pass/fail or a newer head supersedes it. Key by repo/PR/head and
  episode ordinal. Poller repeats update the same open episode, not create rows.
- **Delivery stages (`delivery`):** record each first transition to `in_pr`, `merged`,
  `released`, and `deployed` as a point span, sourced from the task event/merge record and
  stage transition. Keep each stage observation; do not derive earlier timestamps from the
  current `tasks.delivery_stage` value.

Where a source event does not carry a definitive end (especially externally observed PR
state), the implementation must document its closing rule and preserve an open span when no
end has been observed.

## Idempotent backfill

Backfill in bounded batches after creating the table; rerunning it is safe through the unique
source key and `ON CONFLICT DO NOTHING` (or guarded update for an open span's end).

1. Read `task_events` in `(created_at, id)` order. Convert claims, blocks, releases, reviews,
   delivery transitions and available push/head events into point spans and matched intervals.
   Use adjacent relevant events to close intervals, matching the same task and claim epoch;
   preserve unmatched starts as open only when the current state still supports them.
2. Copy `delivery_waits` directly to owner/delivery spans using its `id`, timestamps, kind,
   outcome and PR ref. Preserve its incomplete-history caveat for ready-to-merge waits.
3. Convert `delegations` start/stop timestamps to delegation spans, keyed by delegation id;
   retain missing-stop rows as open.
4. Use `task_prs` to identify PR/repo association and current stage only. Do not invent historic
   pushes, CI episodes, or review rounds from the latest PR row. Import any per-head history
   only from an existing durable source, with its original source key.

A backfill may be implemented as a resumable service job or migration, but it must not block
startup on a full-table scan. Report progress and keep writes tenant-scoped. New live writers
must be enabled before or alongside the backfill; the source-key constraint resolves races.

## Read API

Add a read-only store/service operation taking `task_id`, optional lane filter, and optional
window. Single-task reads return all matching spans ordered by `(started_at, id)`, plus the task
identity and whether any intervals remain open. Parent reads include the parent and all
currently linked descendants (one level is insufficient; recurse), returning spans with
`task_id`, parent-relative child path/depth, and the same global ordering. Scope filtering is
mandatory; unknown or out-of-scope task ids follow existing not-found behavior.

Expose this through the task detail read path (preferred: add `timeline` to the existing task
read response) and a UI fragment endpoint for bounded refreshes. Cap results and return a
cursor for older history; do not load an unbounded task tree into the board render. The UI can
request one task or a parent rollup without changing task status or creating events.

## Chart and interaction

Choose a small hand-written SVG module in the existing static JavaScript. A custom renderer
fits Axle's no-framework/no-build setup and avoids adding a large vendored dependency for one
chart. Keep the module local and versioned in the repository; no external requests. Strict CSP
continues to allow only same-origin scripts/styles. If implementation later chooses a library,
it must be pinned, vendored, registered in `static/vendor.json`, and pass the same CSP checks.

Server-render an HTML timeline table/list first: each row names the task and lane, gives the
span label and exact start/end/duration, and uses a CSS bar where possible. With scripts off,
this remains the complete usable fallback. SVG is an enhancement over that content, not its
only representation. Use text labels alongside color; include a visible legend and do not
encode lane or status by color alone. Use theme tokens/current color and `prefers-color-scheme`
so both light and dark themes retain contrast.

The chart has a labeled time axis and explicit controls: Zoom in, Zoom out, Pan earlier,
Pan later, and Reset. Each is a real keyboard-focusable button with an accessible name; arrow
keys may pan only while the chart region is focused and must not trap normal page navigation.
Expose the current visible time range as text and keep every span's label available to screen
readers. Respect reduced motion; zoom and pan update immediately without animation. No
pointer-only gestures are required.

## Retention, purge, and Metrics

Spans are derived history and follow task retention: purge them when their task is purged, in
child-before-parent order, with scope indexes, RLS, purge catalogue and both SQLite/Postgres
implementations updated together. Do not delete spans merely because they are old while their
task remains available; the timeline's value depends on complete history. If a future retention
policy trims spans, make it explicit and preserve a clear “history starts at …” boundary.

Metrics owner-wait reports continue to read `delivery_waits`, not `task_spans`. Its answered
sample/outcome semantics (including exclusion of broken, auto-merged and dropped waits) must
not change when spans are added, rebuilt, or purged. Timeline retention must never purge a
`delivery_waits` row still needed by Metrics. If task purge removes both, Metrics naturally
loses that task under the existing purge semantics; any independent Metrics retention change
requires a separate design and aggregate-preservation rule.

## Deferred implementation

This step defines the model and behavior only. Schema migration, store methods/backends,
transactional writers, idempotent backfill job, API/UI wiring, keyboard interaction tests, and
performance/retention verification belong to steps 2–5 and start only after the owner accepts
this spec.
