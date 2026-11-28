-- Resume after compaction (docs/superpowers/specs/2026-11-28-resume-after-compaction-design.md),
-- SQLite flavour. Kept in step with migrations/postgres/0013_task_workspace.sql.
--
-- Where a task's work lives: the host, the absolute path (repo checkout or worktree root) and
-- the git branch, as last reported by the session holding it or set with `task_update`. One
-- row per task, replaced in place; every change is also a `workspace` task event, so the
-- history stays append-only. `explicit` marks a value set with `task_update`, and
-- `pin_session` the task's owner session at that moment: while the task's owner is still
-- that session, automatic capture from a different path leaves the value alone.
CREATE TABLE task_workspaces (
    task_id      TEXT PRIMARY KEY REFERENCES tasks(id),
    host         TEXT NOT NULL,
    path         TEXT NOT NULL,
    branch       TEXT,
    explicit     INTEGER NOT NULL DEFAULT 0 CHECK (explicit IN (0, 1)),
    pin_session  TEXT REFERENCES sessions(id),
    updated_at   TEXT NOT NULL
);
