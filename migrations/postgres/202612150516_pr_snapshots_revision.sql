-- Webhook-first engine, PR 1 (docs/superpowers/specs/2026-12-15-webhook-first-engine-design.md).
-- Kept in step with migrations/sqlite/202612150516_pr_snapshots_revision.sql.
--
-- `pr_snapshots.revision`: bumped by every write of the row (the full read's upsert and
-- `replace_pr_snapshot`), so a webhook patch writes back with a compare-and-swap on it.
-- Existing rows start at 0 (a constant default: no table rewrite). No rows are written, so
-- no scope is bound.

SET LOCAL lock_timeout = '5s';

ALTER TABLE pr_snapshots ADD COLUMN revision BIGINT NOT NULL DEFAULT 0;
