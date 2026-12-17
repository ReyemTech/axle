-- Fewer rebases, step 1: each task branch's changed hunks at its latest head, Postgres
-- flavour. Kept in step with migrations/sqlite/202612171625_branch_hunks.sql.
--
-- One row per task and branch. `hunks` is the set (`delivery::hunks::HunkSet`: the merge
-- base when known, the files with their base-side line ranges, and whether files were cut);
-- `head` the branch head it describes; `source` who sent it (`hook`: the push hook's
-- `git diff`, `pr`: a linked PR's patches). A newer set replaces the row; see
-- `store::branch_hunks`. Additive only: a new table, no rows written.
SET LOCAL lock_timeout = '5s';
CREATE TABLE task_branch_hunks (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    task_id uuid NOT NULL,
    branch text NOT NULL,
    head text NOT NULL,
    source text NOT NULL CHECK (source IN ('hook', 'pr')),
    hunks jsonb NOT NULL,
    observed_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, task_id, branch),
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id)
);
ALTER TABLE task_branch_hunks ENABLE ROW LEVEL SECURITY;
ALTER TABLE task_branch_hunks FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON task_branch_hunks
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
