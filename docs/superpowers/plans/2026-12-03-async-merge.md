# GitHub asynchronous merge — implementation plan

> Implementation plan for the cross-layer protocol in
> `docs/superpowers/specs/2026-12-03-async-merge-design.md`.

**Goal:** Let the task page submit merge-queue-compatible requests to GitHub, track accepted
UUIDs durably across restarts, and safely reconcile results after GitHub's 24-hour retention.

**Architecture:** The GitHub client owns API requests and typed outcomes. The delivery service
owns readiness, per-task serialization, persistence, and event/note recording. A pending row
identifies the original PR and submitted head. Both stores use UUID-guarded writes. On expired
result `404`, the service freshly reads PR state and, for an open PR, its merge-queue entry
before clearing the row. GHES uses synchronous merge for clean PRs without a queue; blocked
PRs with a confirmed base queue use GraphQL `enqueuePullRequest` guarded by `expectedHeadOid`.

## Tasks

### 1. GitHub async endpoint and typed result

- Add the async merge request and result endpoints to `GithubClient`.
- Validate result UUIDs before constructing paths; classify expected refusals without exposing
  token or GitHub error text.
- Decode direct merge, queue, failed and pending states.
- Test accepted `202`, existing-request `409`, terminal results, malformed responses, and HTTP
  failures with the local stub.

### 2. Durable pending request

- Add shared `PendingPrMerge` state and `start_pr_merge`, `pending_pr_merge`, and
  `finish_pr_merge` store operations.
- Implement both SQLite and PostgreSQL with matching semantics and conditional UUID deletion.
- Include pending rows in task archive export/import and wrapper stores.
- Add store-matrix coverage for idempotent completion, wrong UUID preservation, and archive
  behavior.

### 3. Service and task-page flow

- Serialize merge presses per task and persist an accepted UUID before checking the result.
- Resume pending work against the stored PR URL after reload or restart; never select a stack
  successor while that request remains pending.
- Record merge, queue, and failure outcomes through the same task event and thread-note path.
- Expose pending state to the task page and keep it actionable for status checks.
- Test readiness, no duplicate submission, restart recovery, and each terminal outcome.

### 4. Expired result recovery

- On result `404`, freshly read and apply the original PR snapshot; if it remains open, read its queue entry.
- If merged, record the merge. If open, read the current queue entry and record an enqueue when
  present. Clear the UUID as failed only after successful reads prove neither outcome happened.
- Preserve pending state on PR/queue read errors. Do not send a second merge `PUT` during
  reconciliation.
- Test merged, queued, open-without-queue, and failed-reconciliation cases.

### 5. User documentation and verification

- Document endpoint behavior, durable pending state, the 24-hour result retention, and expiry
  recovery in `docs/delivery.md`.
- Run focused client, delivery, store, and archive tests; then formatting and the repository's
  documented checks as appropriate for the change.
