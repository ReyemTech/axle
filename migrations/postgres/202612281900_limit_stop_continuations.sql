-- Normalized limit stops and durable same-session continuation state.
CREATE TABLE limit_stops (
    id              text PRIMARY KEY,
    scope_id        uuid NOT NULL DEFAULT axl_current_scope() REFERENCES scopes(id) ON DELETE CASCADE,
    host            text NOT NULL,
    harness         text NOT NULL,
    account_ref     text NOT NULL,
    session_id      uuid NOT NULL,
    window_kind     text NOT NULL CHECK (window_kind IN ('five_hour', 'weekly', 'model_weekly', 'credits')),
    model_family    text NOT NULL DEFAULT '' CHECK (model_family IN ('', 'opus', 'sonnet', 'haiku')),
    stopped_at      timestamptz NOT NULL,
    resets_at       timestamptz,
    cooldown_until  timestamptz NOT NULL,
    UNIQUE (scope_id, session_id, id),
    UNIQUE (scope_id, id),
    FOREIGN KEY (scope_id, session_id) REFERENCES sessions(scope_id, id) ON DELETE CASCADE
);
CREATE INDEX limit_stops_account ON limit_stops
    (scope_id, host, harness, account_ref, window_kind, model_family, cooldown_until);
CREATE INDEX limit_stops_session ON limit_stops (scope_id, session_id, stopped_at);

CREATE TABLE limit_continuations (
    stop_id         text PRIMARY KEY,
    scope_id        uuid NOT NULL DEFAULT axl_current_scope() REFERENCES scopes(id) ON DELETE CASCADE,
    session_id      uuid NOT NULL,
    due_at          timestamptz NOT NULL,
    chain_id        text NOT NULL,
    chain_count     integer NOT NULL DEFAULT 0 CHECK (chain_count BETWEEN 0 AND 5),
    claimed_at      timestamptz,
    cancelled_at    timestamptz,
    sent_at         timestamptz,
    UNIQUE (scope_id, stop_id),
    FOREIGN KEY (scope_id, stop_id) REFERENCES limit_stops(scope_id, id) ON DELETE CASCADE,
    FOREIGN KEY (scope_id, session_id) REFERENCES sessions(scope_id, id) ON DELETE CASCADE
);
CREATE INDEX limit_continuations_due ON limit_continuations (scope_id, due_at)
    WHERE cancelled_at IS NULL AND sent_at IS NULL;

ALTER TABLE limit_stops ENABLE ROW LEVEL SECURITY;
ALTER TABLE limit_stops FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON limit_stops
    USING (scope_id = (SELECT axl_current_scope())) WITH CHECK (scope_id = axl_current_scope());
ALTER TABLE limit_continuations ENABLE ROW LEVEL SECURITY;
ALTER TABLE limit_continuations FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON limit_continuations
    USING (scope_id = (SELECT axl_current_scope())) WITH CHECK (scope_id = axl_current_scope());
