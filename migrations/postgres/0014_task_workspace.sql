-- Resume after compaction (docs/superpowers/specs/2026-11-28-resume-after-compaction-design.md),
-- Postgres flavour. Kept in step with migrations/sqlite/0014_task_workspace.sql.
--
-- Where a task's work lives: the host, the absolute path (repo checkout or worktree root) and
-- the git branch, as last reported by the session holding it or set with `task_update`. One
-- row per task, replaced in place; every change is also a `workspace` task event, so the
-- history stays append-only. `explicit` marks a value set with `task_update`, and
-- `pin_session` the task's owner session at that moment: while the task's owner is still
-- that session, automatic capture from a different path leaves the value alone.
CREATE TABLE task_workspaces (
    task_id      uuid PRIMARY KEY REFERENCES tasks(id),
    host         text NOT NULL,
    path         text NOT NULL,
    branch       text,
    explicit     boolean NOT NULL DEFAULT false,
    pin_session  uuid REFERENCES sessions(id),
    updated_at   timestamptz NOT NULL
);
