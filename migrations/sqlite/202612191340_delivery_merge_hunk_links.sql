-- Hunk links for fix-forwards (see `delivery::followups` and docs/process-metrics.md).
-- Kept in step with migrations/postgres/202612191340_delivery_merge_hunk_links.sql.
--
-- `followup_hunk_of`: the merge a fix-forward's `hunk` link names (its base-side changed
-- ranges overlap that merge's new-side ranges in `delivery_merge_hunks`). A separate
-- column because `followup_link`'s CHECK allows only `task` and `body`; a hunk link
-- leaves `followup_link` NULL, so an older axl reads it as a possible follow-up. It
-- counts only while it equals `followup_of_number`.
-- `base_hunks`: the merge commit's base-side changed ranges, a JSON array of
-- `{path, start_line, end_line}` (the path before the merge); NULL when the patch was
-- never read.
--
-- Additive only: two nullable columns, no rows written.

ALTER TABLE delivery_merges ADD COLUMN followup_hunk_of INTEGER;
ALTER TABLE delivery_merges ADD COLUMN base_hunks TEXT;
