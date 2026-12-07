-- Blocked-by task dependencies (docs/superpowers/specs/2026-12-07-blocked-by-design.md),
-- Postgres flavour. Kept in step with migrations/sqlite/202612071906_blocked_by_links.sql.
--
-- `blocked-by` is written from the blocked task (`task_id`) to its blocker (`target_id`).
-- The input alias `blocks` is stored as the same row, so it never appears here.
ALTER TABLE task_links DROP CONSTRAINT task_links_kind_check;
ALTER TABLE task_links ADD CONSTRAINT task_links_kind_check
    CHECK (kind IN ('relates', 'follow-up', 'duplicate', 'blocked-by'));
