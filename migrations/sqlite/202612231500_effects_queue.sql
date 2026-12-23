-- Shared scheduling metadata for durable side effects. Domain rows remain authoritative.
CREATE TABLE effects_queue (
    scope_id TEXT NOT NULL DEFAULT '', id TEXT NOT NULL, kind TEXT NOT NULL,
    effect_key TEXT NOT NULL, payload_ref TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','leased','done','cancelled','dead')),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0), max_attempts INTEGER NOT NULL,
    next_attempt_at TEXT NOT NULL, lease_token TEXT, lease_until TEXT,
    last_error_class TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
    PRIMARY KEY(scope_id,id), UNIQUE(scope_id,kind,effect_key)
);
CREATE INDEX effects_queue_due ON effects_queue(scope_id,state,next_attempt_at,lease_until);
CREATE TRIGGER effects_queue_scope_required BEFORE INSERT ON effects_queue WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER effects_queue_scope_fixed BEFORE UPDATE OF scope_id ON effects_queue WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
