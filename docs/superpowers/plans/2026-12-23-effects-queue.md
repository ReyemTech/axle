# Durable effects queue implementation plan

## PR 1: expand and switch

1. Add paired UTC-timestamped `effects_queue` migrations and shared Store operations for
   enqueue, kind-aware due claim, lease renewal, token-fenced completion/retry, hold,
   cancellation, dead-letter, and manual dead retry. Cover SQLite and Postgres with
   `store_matrix!` tests.
2. Add the shared scheduling service and capped backoff policy. Preserve scoped stable keys,
   keep network calls outside transactions, and retain each kind's domain handler and safety
   checks.
3. Add an owner-only, audited UI and CLI view of stuck/dead work. Show only safe error classes
   and identity references; use CSRF for the UI action.
4. Backfill active work and install transactional enqueue mirrors. Switch task-source and
   review-job claim, lease, retry, completion, and cancellation paths to the effects queue.
   Keep legacy rows synchronized in each transaction. Add matrix cases for expiry, stale-token
   fencing, retry exhaustion, and manual retry.
5. Migrate pending wakes, delivery-engine sends, event sinks, and config sync after checking
   current implementation and ownership. Preserve wake coalescing/reservations, delivery
   send keys and fresh PR decisions, ordered sink cursors and reapproval rules, and config
   binding/generation fences. Coordinate any exact-file overlap before editing.
6. Verify migration parity and kind/domain state parity. Run formatting, clippy, SQLite tests,
   and Postgres tests when the host build environment allows it. Do not open PR 1 until every
   supported kind has one scheduler and the compatibility rollback path is covered.

## PR 2: contract after release

After PR 1 is released and a verification window shows the queue owns dispatch for all
supported kinds, add paired migrations to remove legacy scheduler columns and compatibility
writes. Preserve domain history and receipts. Verify upgrades from pre-expand and expanded
databases. Do not include this cleanup before the first release.
