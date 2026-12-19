CREATE TABLE turn_reminders (
    scope_id UUID NOT NULL REFERENCES scopes(id) ON DELETE CASCADE,
    session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    busy_since TIMESTAMPTZ NOT NULL,
    sent_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (scope_id, session_id)
);
