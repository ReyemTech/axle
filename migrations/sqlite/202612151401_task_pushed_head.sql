-- PR follow-ups claimable by any agent, step 1: the last push a task's owner made, as the
-- PostToolUse hook saw it (`POST /v1/push`), SQLite flavour. Kept in step with
-- migrations/postgres/202612151401_task_pushed_head.sql.
--
-- `pushed_branch` and `pushed_head` are the branch and the head its remote-tracking ref
-- held after the push; `pushed_unpushed` is true when the workspace still had commits ahead
-- of that ref or a dirty tree; `pushed_session` is the session that pushed (a push only
-- counts for the session that owns the task now). Replaced on each push; NULL until the
-- first. `pushed_moved_at` is when the task's workspace last moved under a recorded push
-- (server time): a report observed before it never replaces the record. No rows are
-- written here.
ALTER TABLE tasks ADD COLUMN pushed_branch TEXT;
ALTER TABLE tasks ADD COLUMN pushed_head TEXT;
ALTER TABLE tasks ADD COLUMN pushed_unpushed INTEGER CHECK (pushed_unpushed IN (0, 1));
ALTER TABLE tasks ADD COLUMN pushed_session TEXT;
ALTER TABLE tasks ADD COLUMN pushed_at TEXT;
ALTER TABLE tasks ADD COLUMN pushed_moved_at TEXT;
