-- Webhook-first engine, PR 1 (docs/superpowers/specs/2026-12-15-webhook-first-engine-design.md).
-- Kept in step with migrations/postgres/202612150516_pr_snapshots_revision.sql.
--
-- `pr_snapshots.revision`: bumped by every write of the row (the full read's upsert and
-- `replace_pr_snapshot`), so a webhook patch writes back with a compare-and-swap on it.
-- Existing rows start at 0. No rows are written, so no scope is bound.

ALTER TABLE pr_snapshots ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;
