-- The dependency notice ledger (dependency stages, PR 3), SQLite flavour. Kept in step with
-- migrations/postgres/202612110342_dependency_notices.sql.
--
-- `dependency_notices`: one row per notice Axle issues when a task (`blocker_id`) reaches a
-- stage (`merged`, `released`, `deployed`, `done` or `cancelled`): `unblock` for a dependent
-- it freed, `fyi` for a task linked to it by `relates` or `follow-up`. The row is written in
-- the stage move's transaction with ON CONFLICT DO NOTHING, and the note only when it was
-- inserted, so each (dependent, blocker, stage, kind) is told exactly once. `version` and
-- `url` are the stage's release detail, capped. `woke` and `reason` record the wake of an
-- `unblock` notice after commit (`sent`, `deferred` or `none`); NULL until then and for `fyi`.

CREATE TABLE dependency_notices (
    scope_id     TEXT NOT NULL DEFAULT '',
    dependent_id TEXT NOT NULL REFERENCES tasks(id),
    blocker_id   TEXT NOT NULL REFERENCES tasks(id),
    stage        TEXT NOT NULL
        CHECK (stage IN ('merged', 'released', 'deployed', 'done', 'cancelled')),
    kind         TEXT NOT NULL CHECK (kind IN ('unblock', 'fyi')),
    version      TEXT,
    url          TEXT,
    woke         TEXT CHECK (woke IS NULL OR woke IN ('sent', 'deferred', 'none')),
    reason       TEXT,
    created_at   TEXT NOT NULL,
    PRIMARY KEY (scope_id, dependent_id, blocker_id, stage, kind)
);
CREATE INDEX dependency_notices_blocker ON dependency_notices (scope_id, blocker_id);
CREATE INDEX dependency_notices_recent ON dependency_notices (scope_id, created_at);

CREATE TRIGGER dependency_notices_scope_required BEFORE INSERT ON dependency_notices
WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER dependency_notices_scope_fixed BEFORE UPDATE OF scope_id ON dependency_notices
WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
