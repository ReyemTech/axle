-- Delivery state of each approved `event-sink` (spec section 10): one row per sink and
-- approving project, holding its cursor over the outbox. `failures` counts consecutive
-- failed attempts of the event at the cursor; `next_attempt_at` is when it is due again.
-- `lease_holder` (until `lease_until`) lets one worker deliver a sink at a time and fences an
-- expired one's writes. Not keyed by version, so an approved update keeps its cursor.
-- `start_after` is the first approval's time: no event written before it is sent, even one
-- whose seq is after the cursor. Set once, when the row is created.
CREATE TABLE event_sinks (
    scope_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    registry_id TEXT NOT NULL,
    name TEXT NOT NULL,
    cursor_seq INTEGER NOT NULL,
    failures INTEGER NOT NULL DEFAULT 0,
    next_attempt_at TEXT,
    last_error TEXT,
    last_delivered_at TEXT,
    lease_holder TEXT,
    lease_until TEXT,
    start_after TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, project_id, registry_id, name),
    FOREIGN KEY (scope_id, registry_id) REFERENCES extension_registries(scope_id, id)
);
CREATE TRIGGER event_sinks_scope_required BEFORE INSERT ON event_sinks WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER event_sinks_scope_fixed BEFORE UPDATE OF scope_id ON event_sinks WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
