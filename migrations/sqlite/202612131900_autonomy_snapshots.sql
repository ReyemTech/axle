-- Autonomy's published status snapshot (see `service::autonomy::snapshot`). Kept in step
-- with migrations/postgres/202612131900_autonomy_snapshots.sql.
--
-- One row per scope: the JSON the autonomy worker last published and when it computed it.
-- A web process that never runs the autonomy pass reads it instead of evaluating autonomy
-- on every request. Derived: nothing references it, and it references nothing.

CREATE TABLE autonomy_snapshots (
    scope_id     TEXT NOT NULL DEFAULT '',
    computed_at  TEXT NOT NULL,
    payload      TEXT NOT NULL,
    PRIMARY KEY (scope_id)
);

CREATE TRIGGER autonomy_snapshots_scope_required BEFORE INSERT ON autonomy_snapshots WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER autonomy_snapshots_scope_fixed BEFORE UPDATE OF scope_id ON autonomy_snapshots WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
