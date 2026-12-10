-- The delivery engine's observe log (step 1b), PostgreSQL flavour. Kept in step with
-- migrations/sqlite/202612100150_engine_observations.sql.
--
-- `engine_observations`: one row per finished work item (a repo or a PR read), written by the
-- observer once it has finished the item's lease. `id` is the lease token of that claim, so a
-- repeated write of the same claim is one row. Errors are cut to 500 characters and never
-- carry token text. An operational log, pruned after AXL_ENGINE_LOG_RETENTION_DAYS.
-- It is scoped: `scope_id` defaults to the bound scope, row-level security is enabled and
-- forced under the `axl_scope` policy. It references no other table.

SET LOCAL lock_timeout = '5s';

CREATE TABLE engine_observations (
    scope_id    uuid NOT NULL DEFAULT axl_current_scope(),
    id          uuid PRIMARY KEY,
    forge       text NOT NULL,
    host        text NOT NULL,
    repo_path   text NOT NULL,
    number      bigint NOT NULL,
    reason      text NOT NULL CHECK (reason IN ('reconcile', 'nudge')),
    attempt     integer NOT NULL,
    started_at  timestamptz NOT NULL,
    finished_at timestamptz NOT NULL,
    duration_ms bigint NOT NULL CHECK (duration_ms >= 0),
    outcome     text NOT NULL CHECK (outcome IN ('ok', 'failed')),
    error_class text,
    error       text,
    prs_read    integer NOT NULL DEFAULT 0,
    written     integer NOT NULL DEFAULT 0,
    truncated   boolean NOT NULL DEFAULT false
);
CREATE INDEX engine_observations_repo
    ON engine_observations (scope_id, forge, host, repo_path, number, finished_at);
CREATE INDEX engine_observations_finished ON engine_observations (scope_id, finished_at);

ALTER TABLE engine_observations ENABLE ROW LEVEL SECURITY;
ALTER TABLE engine_observations FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON engine_observations
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
