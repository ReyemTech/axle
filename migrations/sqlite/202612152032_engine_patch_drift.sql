-- Patch drift: how often a webhook patch of a PR snapshot held up (see
-- `store::patch_drift` and docs/engine.md). Kept in step with
-- migrations/postgres/202612152032_engine_patch_drift.sql.
--
-- One row per (UTC day, field group, webhook event): `patched` counts the field groups a
-- webhook patch wrote; `confirmed` and `corrected` count the full reads that later found
-- the patched value the same or different. An operational log, pruned with the engine log
-- (AXL_ENGINE_LOG_RETENTION_DAYS).

CREATE TABLE engine_patch_drift (
    scope_id  TEXT NOT NULL DEFAULT '',
    day       TEXT NOT NULL,
    field     TEXT NOT NULL,
    event     TEXT NOT NULL,
    patched   INTEGER NOT NULL DEFAULT 0,
    confirmed INTEGER NOT NULL DEFAULT 0,
    corrected INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_id, day, field, event)
);

CREATE TRIGGER engine_patch_drift_scope_required BEFORE INSERT ON engine_patch_drift WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER engine_patch_drift_scope_fixed BEFORE UPDATE OF scope_id ON engine_patch_drift WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
