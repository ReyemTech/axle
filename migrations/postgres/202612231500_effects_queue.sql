-- Shared scheduling metadata for durable side effects. Domain rows remain authoritative.
SET LOCAL lock_timeout = '5s';
CREATE TABLE effects_queue (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(), id uuid NOT NULL, kind text NOT NULL,
    effect_key text NOT NULL, payload_ref text NOT NULL,
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','leased','done','cancelled','dead')),
    attempts bigint NOT NULL DEFAULT 0 CHECK (attempts >= 0), max_attempts bigint NOT NULL,
    next_attempt_at timestamptz NOT NULL, lease_token uuid, lease_until timestamptz,
    last_error_class text, created_at timestamptz NOT NULL, updated_at timestamptz NOT NULL,
    PRIMARY KEY(scope_id,id), UNIQUE(scope_id,kind,effect_key)
);
CREATE INDEX effects_queue_due ON effects_queue(scope_id,state,next_attempt_at,lease_until);
ALTER TABLE effects_queue ENABLE ROW LEVEL SECURITY;
ALTER TABLE effects_queue FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON effects_queue USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
