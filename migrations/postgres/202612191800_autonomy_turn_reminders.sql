CREATE TABLE turn_reminders (
    scope_id UUID NOT NULL REFERENCES scopes(id) ON DELETE CASCADE,
    session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    busy_since TIMESTAMPTZ NOT NULL,
    sent_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (scope_id, session_id)
);
ALTER TABLE turn_reminders ENABLE ROW LEVEL SECURITY;
ALTER TABLE turn_reminders FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON turn_reminders
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
