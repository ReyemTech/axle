-- Fix-forward links (see `delivery::followups` and docs/process-metrics.md). Kept in step
-- with migrations/postgres/202612190213_delivery_merge_links.sql.
--
-- `followup_link`: why a fix-forward counts. `task`: the fix's task is a child or a
-- `follow-up` of the merged PR's task. `body`: the fix's description says `Fixes #N` or
-- `Follow-up to #N`. NULL: a revert, or a fix-forward found by a shared file only (a
-- possible follow-up, not counted). `followup_kind` keeps its values, so an older axl
-- still reads the rows.
-- `refs_numbers`: the PR numbers the description names that way, a JSON array; NULL when
-- the description was never read.
--
-- Additive only: two nullable columns, no rows written.

ALTER TABLE delivery_merges ADD COLUMN followup_link TEXT
    CHECK (followup_link IN ('task', 'body'));
ALTER TABLE delivery_merges ADD COLUMN refs_numbers TEXT;
