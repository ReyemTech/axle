-- The delivery engine's observe log (step 1b), SQLite flavour. Kept in step with
-- migrations/postgres/202612100150_engine_observations.sql.
--
-- `engine_observations`: one row per finished work item (a repo or a PR read), written by the
-- observer once it has finished the item's lease. `id` is the lease token of that claim, so a
-- repeated write of the same claim is one row. Errors are cut to 500 characters and never
-- carry token text. An operational log, pruned after AXL_ENGINE_LOG_RETENTION_DAYS.

CREATE TABLE engine_observations (
    scope_id    TEXT NOT NULL DEFAULT '',
    id          TEXT PRIMARY KEY,
    forge       TEXT NOT NULL,
    host        TEXT NOT NULL,
    repo_path   TEXT NOT NULL,
    number      INTEGER NOT NULL,
    reason      TEXT NOT NULL CHECK (reason IN ('reconcile', 'nudge')),
    attempt     INTEGER NOT NULL,
    started_at  TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    outcome     TEXT NOT NULL CHECK (outcome IN ('ok', 'failed')),
    error_class TEXT,
    error       TEXT,
    prs_read    INTEGER NOT NULL DEFAULT 0,
    written     INTEGER NOT NULL DEFAULT 0,
    truncated   INTEGER NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1))
);
CREATE INDEX engine_observations_repo
    ON engine_observations (scope_id, forge, host, repo_path, number, finished_at);
CREATE INDEX engine_observations_finished ON engine_observations (scope_id, finished_at);

CREATE TRIGGER engine_observations_scope_required BEFORE INSERT ON engine_observations WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER engine_observations_scope_fixed BEFORE UPDATE OF scope_id ON engine_observations WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
