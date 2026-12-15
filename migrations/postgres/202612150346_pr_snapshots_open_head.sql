-- `open_snapshots_by_head` finds the open PR whose head branch is a given branch, for a
-- stacked PR whose base PR is linked to no task. The branch lives in the snapshot JSON, so
-- the index is on that expression, and only open rows are kept in it. Kept in step with
-- migrations/sqlite/202612150346_pr_snapshots_open_head.sql.

SET LOCAL lock_timeout = '5s';

CREATE INDEX pr_snapshots_open_head
    ON pr_snapshots (scope_id, forge, host, repo_path, ((snapshot -> 'change' ->> 'source_branch')))
    WHERE state = 'open';
