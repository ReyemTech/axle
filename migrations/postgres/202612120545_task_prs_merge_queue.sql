-- Merge queue: where a linked PR stands in its base branch's merge queue, as the delivery
-- engine last read it (`Store::set_pr_queue`), for the board's and task page's "Queued #N".
-- Kept in step with migrations/sqlite/202612120545_task_prs_merge_queue.sql.
--
-- `merge_queue_state`: the entry's state word (`queued`, `awaiting_checks`, …), NULL when
-- the PR is not queued or the queue was not read. `merge_queue_position`: its place (1 is
-- next). `merge_queue_head`: the head the reading was taken at; a row whose head moved
-- since reads as not queued. `merge_queue_at`: when that reading was taken, so an older
-- reading never overwrites a newer one.
ALTER TABLE task_prs ADD COLUMN merge_queue_state TEXT;
ALTER TABLE task_prs ADD COLUMN merge_queue_position bigint;
ALTER TABLE task_prs ADD COLUMN merge_queue_head TEXT;
ALTER TABLE task_prs ADD COLUMN merge_queue_at timestamptz;
