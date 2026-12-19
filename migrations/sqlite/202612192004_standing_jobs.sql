-- Standing jobs, step 1: a named, long-lived job in a project (e.g. "Issue intake") with
-- standing instructions and an optional host/harness pin for the agent that does it. A job
-- grants no permissions; later steps route a source's or schedule's tasks through it.
-- SQLite flavour; kept in step with migrations/postgres/202612192004_standing_jobs.sql.
--
-- `name` is unique per project. `tasks.standing_job_id` and
-- `project_task_sources.standing_job_id` name the job a task came through and the job a
-- source routes to; deleting a job clears them. Additive only: a new table and two
-- nullable columns, no rows written.
CREATE TABLE standing_jobs (
    scope_id TEXT NOT NULL DEFAULT '',
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    name TEXT NOT NULL,
    instructions TEXT NOT NULL DEFAULT '',
    pin_host TEXT,
    pin_harness TEXT,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id)
);
CREATE UNIQUE INDEX standing_jobs_name ON standing_jobs(scope_id, project_id, name);
CREATE TRIGGER standing_jobs_scope_required BEFORE INSERT ON standing_jobs WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER standing_jobs_scope_fixed BEFORE UPDATE OF scope_id ON standing_jobs WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
ALTER TABLE tasks ADD COLUMN standing_job_id TEXT REFERENCES standing_jobs(id) ON DELETE SET NULL;
ALTER TABLE project_task_sources ADD COLUMN standing_job_id TEXT REFERENCES standing_jobs(id) ON DELETE SET NULL;
-- The references are rare: partial indexes keep a job's delete from scanning every task
-- (on the child column alone, the one SQLite's foreign-key action looks up).
CREATE INDEX tasks_standing_job ON tasks(standing_job_id)
    WHERE standing_job_id IS NOT NULL;
CREATE INDEX project_task_sources_standing_job ON project_task_sources(standing_job_id)
    WHERE standing_job_id IS NOT NULL;
