-- Forge webhooks (delivery engine step 5), SQLite flavour. Kept in step with
-- migrations/postgres/202612100110_forge_webhooks.sql.
--
-- `forge_webhook_deliveries`: the delivery ids (GitHub's `X-GitHub-Delivery`) this scope has
-- taken, so a redelivered event is applied once. Written only after the signature checks. A
-- claim is `processing` until its work is queued, then `done`; a `processing` claim older
-- than a short window (a crash or a failed write) is taken over by the next redelivery.
-- `forge_webhook_health`: one row per (forge, host, source, UTC day) counting each outcome,
-- with the last event, the last verified delivery and the last failure. `source` is the
-- installation id, `hook:<project id>`, or '' for a delivery whose signature did not check.
-- Both are operational logs, pruned after AXL_ENGINE_LOG_RETENTION_DAYS.

CREATE TABLE forge_webhook_deliveries (
    scope_id    TEXT NOT NULL DEFAULT '',
    forge       TEXT NOT NULL,
    host        TEXT NOT NULL,
    delivery_id TEXT NOT NULL,
    received_at TEXT NOT NULL,
    claimed_at  TEXT NOT NULL,
    state       TEXT NOT NULL CHECK (state IN ('processing', 'done')),
    PRIMARY KEY (scope_id, forge, host, delivery_id)
);
CREATE INDEX forge_webhook_deliveries_age ON forge_webhook_deliveries (scope_id, received_at);

CREATE TABLE forge_webhook_health (
    scope_id            TEXT NOT NULL DEFAULT '',
    forge               TEXT NOT NULL,
    host                TEXT NOT NULL,
    source              TEXT NOT NULL,
    day                 TEXT NOT NULL,
    accepted            INTEGER NOT NULL DEFAULT 0,
    ignored             INTEGER NOT NULL DEFAULT 0,
    duplicate           INTEGER NOT NULL DEFAULT 0,
    bad_signature       INTEGER NOT NULL DEFAULT 0,
    unbound             INTEGER NOT NULL DEFAULT 0,
    parse               INTEGER NOT NULL DEFAULT 0,
    last_event          TEXT,
    last_ok_at          TEXT,
    last_failure_at     TEXT,
    last_failure_reason TEXT,
    updated_at          TEXT NOT NULL,
    PRIMARY KEY (scope_id, forge, host, source, day)
);
CREATE INDEX forge_webhook_health_day ON forge_webhook_health (scope_id, day);

CREATE TRIGGER forge_webhook_deliveries_scope_required BEFORE INSERT ON forge_webhook_deliveries WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER forge_webhook_deliveries_scope_fixed BEFORE UPDATE OF scope_id ON forge_webhook_deliveries WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER forge_webhook_health_scope_required BEFORE INSERT ON forge_webhook_health WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER forge_webhook_health_scope_fixed BEFORE UPDATE OF scope_id ON forge_webhook_health WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
