-- `open_snapshots_by_branch` finds the open PRs whose head (or base) branch is a given
-- branch, for a stacked PR whose base PR is linked to no task: that base by its head, and
-- its other children by their base. The branches live in the snapshot JSON, so each index
-- is on that expression, and only open rows are kept in it. Kept in step with
-- migrations/sqlite/202612150346_pr_snapshots_open_head.sql.

SET LOCAL lock_timeout = '5s';

CREATE INDEX pr_snapshots_open_head
    ON pr_snapshots (scope_id, forge, host, repo_path, ((snapshot -> 'change' ->> 'source_branch')))
    WHERE state = 'open';
CREATE INDEX pr_snapshots_open_base
    ON pr_snapshots (scope_id, forge, host, repo_path, ((snapshot -> 'change' ->> 'target_branch')))
    WHERE state = 'open';
