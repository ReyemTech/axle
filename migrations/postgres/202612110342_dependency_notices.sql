-- The dependency notice ledger (dependency stages, PR 3), Postgres flavour. Kept in step
-- with migrations/sqlite/202612110342_dependency_notices.sql.
--
-- `dependency_notices`: one row per notice Axle issues when a task (`blocker_id`) reaches a
-- stage (`merged`, `released`, `deployed`, `done` or `cancelled`): `unblock` for a dependent
-- it freed, `fyi` for a task linked to it by `relates` or `follow-up`. The row is written in
-- the stage move's transaction with ON CONFLICT DO NOTHING, and the note only when it was
-- inserted, so each (dependent, blocker, stage, kind) is told exactly once. `version` and
-- `url` are the stage's release detail, capped. `woke` and `reason` record the wake of an
-- `unblock` notice after commit (`sent`, `deferred` or `none`); NULL until then and for `fyi`.
--
-- Scoped: `scope_id` defaults to the bound scope, row-level security is enabled and forced
-- under the `axl_scope` policy, and both task references are composite.

SET LOCAL lock_timeout = '5s';

CREATE TABLE dependency_notices (
    scope_id     uuid NOT NULL DEFAULT axl_current_scope(),
    dependent_id uuid NOT NULL,
    blocker_id   uuid NOT NULL,
    stage        text NOT NULL
        CHECK (stage IN ('merged', 'released', 'deployed', 'done', 'cancelled')),
    kind         text NOT NULL CHECK (kind IN ('unblock', 'fyi')),
    version      text,
    url          text,
    woke         text CHECK (woke IS NULL OR woke IN ('sent', 'deferred', 'none')),
    reason       text,
    created_at   timestamptz NOT NULL,
    PRIMARY KEY (scope_id, dependent_id, blocker_id, stage, kind),
    FOREIGN KEY (scope_id, dependent_id) REFERENCES tasks(scope_id, id),
    FOREIGN KEY (scope_id, blocker_id) REFERENCES tasks(scope_id, id)
);
CREATE INDEX dependency_notices_blocker ON dependency_notices (scope_id, blocker_id);
CREATE INDEX dependency_notices_recent ON dependency_notices (scope_id, created_at);

ALTER TABLE dependency_notices ENABLE ROW LEVEL SECURITY;
ALTER TABLE dependency_notices FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON dependency_notices
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
