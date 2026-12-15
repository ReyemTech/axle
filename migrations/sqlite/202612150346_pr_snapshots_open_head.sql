-- `open_snapshots_by_head` finds the open PR whose head branch is a given branch, for a
-- stacked PR whose base PR is linked to no task. The branch lives in the snapshot JSON, so
-- the index is on that expression, and only open rows are kept in it. Kept in step with
-- migrations/postgres/202612150346_pr_snapshots_open_head.sql.
CREATE INDEX pr_snapshots_open_head
    ON pr_snapshots (scope_id, forge, host, repo_path, json_extract(snapshot, '$.change.source_branch'))
    WHERE state = 'open';
