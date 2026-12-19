CREATE TABLE turn_reminders (
    scope_id TEXT NOT NULL REFERENCES scopes(id) ON DELETE CASCADE,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    busy_since TEXT NOT NULL,
    sent_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, session_id)
);
