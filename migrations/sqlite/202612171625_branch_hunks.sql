-- Fewer rebases, step 1: each task branch's changed hunks at its latest head, SQLite
-- flavour. Kept in step with migrations/postgres/202612171625_branch_hunks.sql.
--
-- One row per task and branch. `hunks` is the set (`delivery::hunks::HunkSet`: the merge
-- base when known, the files with their base-side line ranges, and whether files were cut),
-- as JSON text; `head` the branch head it describes; `source` who sent it (`hook`: the push
-- hook's `git diff`, `pr`: a linked PR's patches). A newer set replaces the row; see
-- `store::branch_hunks`. Additive only: a new table, no rows written.
CREATE UNIQUE INDEX IF NOT EXISTS tasks_scope_id_id ON tasks(scope_id, id);
CREATE TABLE task_branch_hunks (
    scope_id TEXT NOT NULL DEFAULT '',
    task_id TEXT NOT NULL,
    branch TEXT NOT NULL,
    head TEXT NOT NULL,
    source TEXT NOT NULL CHECK (source IN ('hook', 'pr')),
    hunks TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, task_id, branch),
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id)
);
CREATE TRIGGER task_branch_hunks_scope_required BEFORE INSERT ON task_branch_hunks WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_branch_hunks_scope_fixed BEFORE UPDATE OF scope_id ON task_branch_hunks WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
