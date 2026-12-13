-- Autonomy's published status snapshot (see `service::autonomy::snapshot`). Kept in step
-- with migrations/sqlite/202612131900_autonomy_snapshots.sql.
--
-- One row per scope: the JSON the autonomy worker last published and when it computed it.
-- A web process that never runs the autonomy pass reads it instead of evaluating autonomy
-- on every request. Derived: nothing references it, and it references nothing.
--
-- Scoped: `scope_id` defaults to the bound scope, row-level security is enabled and forced
-- under the `axl_scope` policy; the primary key leads with `scope_id`.

SET LOCAL lock_timeout = '5s';

CREATE TABLE autonomy_snapshots (
    scope_id     uuid NOT NULL DEFAULT axl_current_scope(),
    computed_at  timestamptz NOT NULL,
    payload      text NOT NULL,
    PRIMARY KEY (scope_id)
);

ALTER TABLE autonomy_snapshots ENABLE ROW LEVEL SECURITY;
ALTER TABLE autonomy_snapshots FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON autonomy_snapshots
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
