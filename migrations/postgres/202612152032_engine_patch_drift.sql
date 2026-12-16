-- Patch drift: how often a webhook patch of a PR snapshot held up (see
-- `store::patch_drift` and docs/engine.md). Kept in step with
-- migrations/sqlite/202612152032_engine_patch_drift.sql.
--
-- One row per (UTC day, field group, webhook event): `patched` counts the field groups a
-- webhook patch wrote; `confirmed` and `corrected` count the full reads that later found
-- the patched value the same or different. An operational log, pruned with the engine log
-- (AXL_ENGINE_LOG_RETENTION_DAYS).
--
-- Scoped: `scope_id` defaults to the bound scope, row-level security is enabled and forced
-- under the `axl_scope` policy. It references no table.

SET LOCAL lock_timeout = '5s';

CREATE TABLE engine_patch_drift (
    scope_id  uuid NOT NULL DEFAULT axl_current_scope(),
    day       date NOT NULL,
    field     text NOT NULL,
    event     text NOT NULL,
    patched   bigint NOT NULL DEFAULT 0,
    confirmed bigint NOT NULL DEFAULT 0,
    corrected bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_id, day, field, event)
);

ALTER TABLE engine_patch_drift ENABLE ROW LEVEL SECURITY;
ALTER TABLE engine_patch_drift FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON engine_patch_drift
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
