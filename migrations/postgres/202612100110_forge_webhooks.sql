-- Forge webhooks (delivery engine step 5), Postgres flavour. Kept in step with
-- migrations/sqlite/202612100110_forge_webhooks.sql.
--
-- `forge_webhook_deliveries`: the delivery ids (GitHub's `X-GitHub-Delivery`) this scope has
-- taken, so a redelivered event is applied once. Written only after the signature checks. A
-- claim is `processing` until its work is queued, then `done`; a `processing` claim older
-- than a short window (a crash or a failed write) is taken over by the next redelivery.
-- `forge_webhook_health`: one row per (forge, host, source, UTC day) counting each outcome,
-- with the last event, the last verified delivery and the last failure. `source` is the
-- installation id, `hook:<project id>`, or '' for a delivery whose signature did not check.
-- Both are operational logs, pruned after AXL_ENGINE_LOG_RETENTION_DAYS.
--
-- Both tables are scoped: `scope_id` defaults to the bound scope, row-level security is
-- enabled and forced under the `axl_scope` policy. Neither references another table.

SET LOCAL lock_timeout = '5s';

CREATE TABLE forge_webhook_deliveries (
    scope_id    uuid NOT NULL DEFAULT axl_current_scope(),
    forge       text NOT NULL,
    host        text NOT NULL,
    delivery_id text NOT NULL,
    received_at timestamptz NOT NULL,
    claimed_at  timestamptz NOT NULL,
    state       text NOT NULL CHECK (state IN ('processing', 'done')),
    PRIMARY KEY (scope_id, forge, host, delivery_id)
);
CREATE INDEX forge_webhook_deliveries_age ON forge_webhook_deliveries (scope_id, received_at);

CREATE TABLE forge_webhook_health (
    scope_id            uuid NOT NULL DEFAULT axl_current_scope(),
    forge               text NOT NULL,
    host                text NOT NULL,
    source              text NOT NULL,
    day                 date NOT NULL,
    accepted            bigint NOT NULL DEFAULT 0,
    ignored             bigint NOT NULL DEFAULT 0,
    duplicate           bigint NOT NULL DEFAULT 0,
    bad_signature       bigint NOT NULL DEFAULT 0,
    unbound             bigint NOT NULL DEFAULT 0,
    parse               bigint NOT NULL DEFAULT 0,
    last_event          text,
    last_ok_at          timestamptz,
    last_failure_at     timestamptz,
    last_failure_reason text,
    updated_at          timestamptz NOT NULL,
    PRIMARY KEY (scope_id, forge, host, source, day)
);
CREATE INDEX forge_webhook_health_day ON forge_webhook_health (scope_id, day);

ALTER TABLE forge_webhook_deliveries ENABLE ROW LEVEL SECURITY;
ALTER TABLE forge_webhook_deliveries FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON forge_webhook_deliveries
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

ALTER TABLE forge_webhook_health ENABLE ROW LEVEL SECURITY;
ALTER TABLE forge_webhook_health FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON forge_webhook_health
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
