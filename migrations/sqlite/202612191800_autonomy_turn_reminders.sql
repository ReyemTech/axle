CREATE TABLE turn_reminders (
    scope_id TEXT NOT NULL REFERENCES scopes(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    busy_since TEXT NOT NULL,
    sent_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, session_id)
);
CREATE TRIGGER turn_reminders_scope_required BEFORE INSERT ON turn_reminders WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER turn_reminders_scope_fixed BEFORE UPDATE OF scope_id ON turn_reminders WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
