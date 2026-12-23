-- Delivery state of each approved `event-sink` (spec section 10): one row per sink and
-- approving project, holding its cursor over the outbox. `failures` counts consecutive
-- failed attempts of the event at the cursor; `next_attempt_at` is when it is due again.
-- `lease_holder` (until `lease_until`) lets one worker deliver a sink at a time and fences an
-- expired one's writes. Not keyed by version, so an approved update keeps its cursor.
-- `start_after` is the first approval's time: no event written before it is sent, even one
-- whose seq is after the cursor. Set once, when the row is created.
SET LOCAL lock_timeout = '5s';
CREATE TABLE event_sinks (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), project_id uuid NOT NULL,
    registry_id uuid NOT NULL, name text NOT NULL, cursor_seq bigint NOT NULL,
    failures integer NOT NULL DEFAULT 0, next_attempt_at timestamptz, last_error text,
    last_delivered_at timestamptz, lease_holder text, lease_until timestamptz,
    start_after timestamptz,
    created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, project_id, registry_id, name),
    FOREIGN KEY (scope_id, registry_id) REFERENCES extension_registries(scope_id, id)
);
ALTER TABLE event_sinks ENABLE ROW LEVEL SECURITY;
ALTER TABLE event_sinks FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON event_sinks USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
