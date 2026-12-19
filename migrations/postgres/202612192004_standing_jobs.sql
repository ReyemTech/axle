-- Standing jobs, step 1: a named, long-lived job in a project with standing instructions and
-- an optional host/harness pin. Postgres flavour; kept in step with
-- migrations/sqlite/202612192004_standing_jobs.sql (see there for the columns).
--
-- The two new references are composite and clear only their own column when the job is
-- deleted. Additive only:
-- a new table and two nullable columns, no rows written.
SET LOCAL lock_timeout = '5s';
CREATE TABLE standing_jobs (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    id uuid NOT NULL,
    project_id uuid NOT NULL,
    name text NOT NULL,
    instructions text NOT NULL DEFAULT '',
    pin_host text,
    pin_harness text,
    enabled boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, project_id) REFERENCES projects(scope_id, id)
);
CREATE UNIQUE INDEX standing_jobs_name ON standing_jobs (scope_id, project_id, name);
ALTER TABLE standing_jobs ENABLE ROW LEVEL SECURITY;
ALTER TABLE standing_jobs FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON standing_jobs
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
ALTER TABLE tasks ADD COLUMN standing_job_id uuid;
ALTER TABLE project_task_sources ADD COLUMN standing_job_id uuid;
-- Adding a key checks the child's rows as the migrating role, under its row-level security
-- (an owner under FORCE with no scope bound raises 42501), so FORCE is lifted from the
-- children and the parent for the check and restored straight after, as
-- 202612050231_scope_fk_validate.sql does. ADD COLUMN already holds ACCESS EXCLUSIVE on both
-- children until commit, and nothing reads standing_jobs yet, so the lift costs no extra wait.
ALTER TABLE tasks NO FORCE ROW LEVEL SECURITY;
ALTER TABLE project_task_sources NO FORCE ROW LEVEL SECURITY;
ALTER TABLE standing_jobs NO FORCE ROW LEVEL SECURITY;
ALTER TABLE tasks ADD CONSTRAINT tasks_standing_job_id_fkey
    FOREIGN KEY (scope_id, standing_job_id) REFERENCES standing_jobs(scope_id, id)
    ON DELETE SET NULL (standing_job_id);
ALTER TABLE project_task_sources ADD CONSTRAINT project_task_sources_standing_job_id_fkey
    FOREIGN KEY (scope_id, standing_job_id) REFERENCES standing_jobs(scope_id, id)
    ON DELETE SET NULL (standing_job_id);
ALTER TABLE tasks FORCE ROW LEVEL SECURITY;
ALTER TABLE project_task_sources FORCE ROW LEVEL SECURITY;
ALTER TABLE standing_jobs FORCE ROW LEVEL SECURITY;
-- The references are rare: partial indexes keep a job's delete from scanning every task.
CREATE INDEX tasks_standing_job ON tasks(scope_id, standing_job_id)
    WHERE standing_job_id IS NOT NULL;
CREATE INDEX project_task_sources_standing_job ON project_task_sources(scope_id, standing_job_id)
    WHERE standing_job_id IS NOT NULL;
