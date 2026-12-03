# GitHub asynchronous merge — design

Status: implemented on the async merge branch; review round 2 follow-up.

## Why

GitHub's synchronous pull request merge endpoint cannot submit PRs protected by a merge
queue. Axle therefore uses GitHub's asynchronous merge endpoint for **Merge PR**, which lets
GitHub either merge directly or enqueue the PR under its branch rules. GitHub returns a UUID
for accepted background work; the result endpoint retains that result for only 24 hours.

The owner must be able to leave the server offline, restart it, or return later without
submitting the same merge again. The protocol must preserve accepted work, distinguish
terminal outcomes, and recover safely after GitHub expires a result.

## Scope and success

- A new merge checks project settings, credentials, stored readiness, GitHub's live PR head,
  draft and mergeable state, and the repository's allowed merge methods.
- Axle sends the tested head SHA and `merge_action: default` to
  `PUT /pulls/{number}/merge-async`.
- On GitHub Enterprise Server (`/api/v3`), where the async endpoint is unavailable, clean PRs
  without a queue keep the synchronous merge path. A blocked PR is enqueued through GraphQL
  only after the base branch's queue is confirmed; a sync `405` triggers enqueue only when
  GitHub's response explicitly says the merge queue is required. Enqueue uses
  `expectedHeadOid` with the head Axle checked.
- A `202` or a `409` identifying an existing request supplies a UUID. Axle persists that UUID
  against the task, PR URL, head SHA and method before reading its result.
- On `202`, Axle uses any accepted `merge_method` and `expected_head_sha` returned by GitHub,
  falling back to the attempted values only when those response fields are omitted. On `409`,
  GitHub's existing request options are authoritative: both fields must be present and valid,
  and Axle persists those returned values rather than its current attempted options.
- A pending request is resumed by UUID after a reload or server restart. No new merge request
  is sent while that persisted request is unresolved.
- A terminal merge or enqueue is recorded once in task history and clears the matching UUID;
  a terminal failure is recorded and clears it as well.
- A result endpoint `404` is treated as an expired result, not proof that the merge failed.
  Axle first freshly reads the PR and reads its merge-queue entry if it remains open. It
  records a merge or enqueue if GitHub's current state shows one. It clears the UUID as failed
  only after the necessary reads succeed and show the PR is neither merged nor in a queue.
  Any read failure or unrecognized PR state leaves the UUID persisted.
- Results belonging to another pending UUID cannot clear the current request.

## Boundaries and state

The GitHub client owns HTTP details, UUID validation, response decoding, and safe error
classification. It exposes the async merge result as `Pending { uuid }`, `Merged`, `Enqueued`,
or `Failed`; a result `404` is classified as `GhError::NotFound` and handled by the service
because reconciliation crosses REST and GraphQL reads.

`DeliveryService::merge_from_ui` owns policy and outcome recording. Its per-task async lock
serializes button presses in one server process. The durable `pending_pr_merges` row is the
restart boundary and stores the original PR, request UUID, submitted head SHA and merge method.
Both SQLite and PostgreSQL implement the same guarded `start_pr_merge` and
`finish_pr_merge` semantics. `finish_pr_merge` removes a request only when its UUID matches.

The UI reads pending state from the store and keeps **Merge PR** available to check that same
request. The normal poller may update the PR snapshot while background work runs, so a pending
request always resolves its original PR URL rather than selecting another PR in the task's
stack.

## Expiry reconciliation

On result `404`, Axle performs an unconditional REST read of the original PR and applies that
snapshot. If the PR remains open, Axle checks its current merge-queue entry:

| Current GitHub state | Action |
|---|---|
| `merged_at` is set | Record `merged_from_ui`, refresh the PR snapshot, clear this UUID. |
| PR open and a queue entry exists | Record `queued_from_ui`, clear this UUID. |
| PR closed without a merge, or open with no queue entry | After the applicable reads succeed, record `merge_failed_from_ui`, clear this UUID; a later click may submit again. |
| PR or queue read fails | Keep this UUID and return an error; do not submit another request. |

This ordering prevents a stale UUID from becoming a duplicate merge when GitHub has already
merged or enqueued the PR. The merge queue read is only needed for an open PR. The result
endpoint's `404` never directly deletes persisted state.

## Failure handling and safety

- A failure before GitHub accepts a request leaves no pending row.
- A failure to persist an accepted UUID returns an error; Axle does not claim that the merge
  was tracked. GitHub's existing-request response makes a later operator retry recoverable.
- Network, authorization, rate-limit, decode, PR-read, and GraphQL errors preserve a pending
  row so a transient failure cannot make Axle submit another request.
- A terminal outcome uses the existing event and note path. Store writes are conditional on
  the UUID, so a stale result cannot remove a newer request.
- GitHub-owned text remains unrendered; Axle reports its own error descriptions.
- The merge token is used only for the merge request and its result endpoint. The regular
  token reads PR state and queue state.

## Verification

Service tests use the scripted local GitHub server. They cover initial pending responses,
restart recovery, terminal merge/enqueue/failure, transient result errors, expired-result
reconciliation for merged and queued PRs, failure to reconcile without deleting pending state,
and the invariant that reconciliation never sends a second `PUT` for the accepted request.
Store-matrix tests cover matching-UUID removal and preservation of another pending request.
