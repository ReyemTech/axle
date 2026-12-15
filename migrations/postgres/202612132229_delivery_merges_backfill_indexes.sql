-- The `auto_merged` events, for the `delivery_merges` backfill (the next migration,
-- 202612132230). For each merged PR it asks whether an `auto_merged` event of its repo's
-- tasks names it (`(payload -> 'numbers') @> to_jsonb(number)`, `numbers` being the JSON
-- array of the PRs one auto-merge merged). Without these indexes each of those questions
-- read every event of the scope, quadratic in the merges: 13 s at 4,000 merges and 208 s at
-- 16,000 as superuser, 16 s at 4,000 under row-level security.
--
-- - `task_events_auto_merged_numbers` finds the events naming a number: 0.3 s at 4,000 and
--   1.4 s at 16,000. Only a migrator that bypasses row-level security can use it: `@>` is
--   not leakproof, so under the `axl_scope` policy it is checked row by row after it.
-- - `task_events_auto_merged_scope` is the way in under row-level security: it reads the
--   scope's `auto_merged` events only, not all its events: 2.3 s at 4,000, 34 s at 16,000.
--
-- Both are partial: no other kind carries `numbers`, and lease renewals and the rest of a
-- task's history stay out of them. Stamped a minute before that backfill so a database that
-- has not run it builds them first; one that has applies this after it, which only adds
-- the indexes. Kept in step with
-- migrations/sqlite/202612132229_delivery_merges_backfill_indexes.sql (SQLite cannot index a
-- JSON array; its version indexes the backfill's snapshot join, which Postgres hash-joins).
SET LOCAL lock_timeout = '5s';
CREATE INDEX task_events_auto_merged_numbers ON task_events
    USING gin ((payload -> 'numbers')) WHERE kind = 'auto_merged';
CREATE INDEX task_events_auto_merged_scope ON task_events (scope_id, task_id)
    WHERE kind = 'auto_merged';
