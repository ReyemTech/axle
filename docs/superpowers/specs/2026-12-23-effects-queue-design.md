# Durable effects queue

Axle task `axl-5fa96474` consolidates background retry scheduling into one scoped store queue.
Each effect keeps its domain handler and domain payload; the queue owns eligibility, attempts,
lease fencing, backoff state, and dead-letter state.

## Goals

- Give every migrated effect kind the same durable claim, lease, retry, and dead-letter rules.
- Keep idempotency keys stable and keep domain records, receipts, and successful history intact.
- Make enqueue and scheduling-state mirrors transactional with the domain write during the
  expand phase, so old binaries can still see domain rows and rollback does not lose work.
- Keep external I/O outside database transactions and recheck the current domain generation
  before a handler performs a side effect.
- Expose scoped stuck/dead effects to the owner with an audited manual retry.

## Queue record

`effects_queue` is scoped by `scope_id` and deduplicates `(scope_id, kind, effect_key)`. Each
row has a stable UUID, kind, domain payload reference, state (`pending`, `leased`, `done`,
`cancelled`, or `dead`), attempts and limit, next due time, lease token and expiry, safe error
class, and timestamps. Claims use Rust-provided time. A completion or retry must present the
current unexpired token. Holds do not consume an attempt. Retry uses capped exponential
backoff; the current task-source and review-job adapters cap at eight attempts.

The queue stores scheduling metadata only. Domain payloads and immutable receipts remain in
their existing tables. Scope isolation, existing stable keys, reviewer exclusion, wake
coalescing, delivery rechecks, event-sink approval checks, and config binding fences remain
domain rules.

## Expand and compatibility

The first release adds the queue and paired migrations, backfills active legacy work, and
installs transactional enqueue mirrors. Each migrated worker selects its kind from the shared
queue and changes its legacy scheduling row in the same transaction for rollback compatibility.
Only one scheduler may claim an effect at a time. Expired exhausted leases become dead rather
than being delivered again. A handler completion is fenced by the queue token; stale workers
cannot settle a reclaimed effect.

The owner retry action resets a dead queue row only after authorization and audit. The kind
handler still checks current domain state before dispatch. Kinds with extra restart conditions,
such as a stopped event sink needing renewed approval, must enforce that condition in their
handler before doing external work.

## Contract

After the expand release has been observed and queue/domain parity and dispatch metrics show
that all supported kinds use the shared scheduler, a later release removes legacy scheduling
columns and compatibility writes with new paired migrations. Domain records, receipts,
history, and idempotency data remain. The contract release is not compatible with binaries
that predate the expand migration; recovery is a forward fix or coordinated backup restore.

## Operations

`GET /ui/effects`, `axl effects list`, and the owner API show kind, stable identity, attempts,
due or expired lease, safe error class, and dead state. Manual retries are owner-only, audited,
and protected by the UI's CSRF rules. Logs and views never show raw error strings or payloads.
