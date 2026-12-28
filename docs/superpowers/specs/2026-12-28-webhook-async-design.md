# Webhook B: answer GitHub at once, work the delivery in a job

Task `axl-d150e2e1`, approved as option A. Follows Webhook A (`axl-1c54fd58`), which made the
request cheaper but still did the GitHub reads, task imports and projection before answering.

## Problem

`POST /v1/forge/github/webhook` applied a delivery in the request: binding, dedupe, then
`apply_facts`, `enqueue_hints`, the task source's `observe` (which reads the issue from
GitHub) and the config-sync queue. A slow GitHub or database made the answer slow, and
GitHub gives up on a delivery after 10 seconds and marks it failed. A failure in the work
left only the dedupe claim behind, and a redelivery had to come within the claim window.

## Design

**The queue item is the delivery's existing claim row** in `forge_webhook_deliveries`. No
new table: the table is already scoped, archive-skipped and in the purge list.

One additive migration (`202612281453_webhook_delivery_queue.sql`, both backends) adds
nullable or defaulted columns: `event`, `body` (raw bytes, NULL once done), `hook_project`
(NULL: the App's secret verified it), `attempts` (default 0), `lease_until`, `last_error`,
and a partial index `(scope_id, received_at) WHERE state = 'processing'`. A queued row is
`state = 'processing' AND body IS NOT NULL`; the state CHECK is unchanged, so an older axl
mid-rollout still reads and writes the table.

**In the request** (unchanged up to `parse`): 404/413/429/401/400, the signature, `parse`.
Then per target scope: `unbound` is answered and counted without a claim; `ping` and other
ignored events claim and finish as before (`ignored`); anything else with a delivery id is
one insert (`Store::enqueue_webhook_delivery`) and `202 {"outcome":"queued"}`. A delivery
without `X-GitHub-Delivery` has no key to queue under, so it runs the same work function in
the request.

**Store methods:**

- `enqueue_webhook_delivery`: insert `ON CONFLICT DO UPDATE ... WHERE state = 'processing'
  AND body IS NULL AND claimed_at < now - WEBHOOK_CLAIM_STALE`, so only a legacy claim with
  no body (an older axl's, or one whose worker died) is taken over; otherwise a duplicate.
  The legacy `claim_webhook_delivery` gets the same `body IS NULL` guard.
- `claim_webhook_deliveries(now, limit)`: oldest first, lease unset or over; sets
  `lease_until = now + 2 min`, `claimed_at = now`, `attempts + 1`. Postgres uses
  `UPDATE ... WHERE pk IN (SELECT ... FOR UPDATE SKIP LOCKED)`; SQLite has one writer.
- `settle_webhook_delivery`: done (body NULL), retry (lease to the retry time, `last_error`)
  or dead (done with `last_error`), fenced on `attempts`, so a worker whose lease ran out
  and was re-claimed cannot settle it.

**The worker:** the `webhook-deliveries` job, `JobSpec::looping(..).per_scope()`, on every
replica. A `Notify` on `AppState` wakes it on the receiving replica; it polls every 2 s for
retries and other replicas' deliveries. `forge::drain_webhook_deliveries` claims 4 at a
time and works them at once (a claimed row is always running, never waiting out its lease
in a batch): `parse`, the hook's own-repo check, `apply_facts`,
`enqueue_hints`, `observe`, the config-sync queue, `EngineNudge`, then settle. A failure is
retried after `EffectsService::backoff(attempts)` (5 s doubling to 30 min); the 8th failure,
or a stored body that no longer parses, is dead.

**Prune:** `prune_webhook_log` skips queued rows (`processing` with a body), so a delivery
older than the retention is never dropped before it is worked.

**Health:** bad signature, parse, unbound, duplicate and kind-ignored are counted in the
request as before. A queued delivery's `accepted` or `ignored` is counted by the worker
when its settle lands, in its replica's buffer, stamped with the row's `received_at`.

**Metric:** `axl_webhook_process_seconds{result=done|retry|dead}`, settle time minus
`received_at`.

## Not built

A `failed` health counter or UI row for dead deliveries; moving the install callback's
sync; reusing `effects_queue`.

## Rollout

Additive migration only. During a rollout an old replica still claims and finishes without
a body; a new replica never takes over a row with a body. An old replica that takes over a
queued row waiting out a retry works the delivery itself and marks it done; the body stays,
is never claimed again, and is pruned with the row.
