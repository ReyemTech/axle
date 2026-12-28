-- Normalized limit stops and durable same-session continuation state.
CREATE TABLE limit_stops (
    id              TEXT PRIMARY KEY,
    scope_id        TEXT NOT NULL REFERENCES scopes(id) ON DELETE CASCADE,
    host            TEXT NOT NULL,
    harness         TEXT NOT NULL,
    account_ref     TEXT NOT NULL,
    session_id      TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    window_kind     TEXT NOT NULL CHECK (window_kind IN ('five_hour', 'weekly', 'model_weekly', 'credits')),
    model_family    TEXT NOT NULL DEFAULT '' CHECK (model_family IN ('', 'opus', 'sonnet', 'haiku')),
    stopped_at      TEXT NOT NULL,
    resets_at       TEXT,
    cooldown_until  TEXT NOT NULL,
    UNIQUE (scope_id, session_id, id)
);
CREATE INDEX limit_stops_account ON limit_stops
    (scope_id, host, harness, account_ref, window_kind, model_family, cooldown_until);
CREATE INDEX limit_stops_session ON limit_stops (scope_id, session_id, stopped_at);
CREATE TRIGGER limit_stops_scope_required BEFORE INSERT ON limit_stops
WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER limit_stops_scope_fixed BEFORE UPDATE OF scope_id ON limit_stops
WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE limit_continuations (
    stop_id         TEXT PRIMARY KEY REFERENCES limit_stops(id) ON DELETE CASCADE,
    scope_id        TEXT NOT NULL REFERENCES scopes(id) ON DELETE CASCADE,
    session_id      TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    due_at          TEXT NOT NULL,
    chain_id        TEXT NOT NULL,
    chain_count     INTEGER NOT NULL DEFAULT 0 CHECK (chain_count BETWEEN 0 AND 5),
    claimed_at      TEXT,
    cancelled_at    TEXT,
    sent_at         TEXT,
    UNIQUE (scope_id, stop_id)
);
CREATE INDEX limit_continuations_due ON limit_continuations (scope_id, due_at)
    WHERE cancelled_at IS NULL AND sent_at IS NULL;
CREATE TRIGGER limit_continuations_scope_required BEFORE INSERT ON limit_continuations
WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER limit_continuations_scope_fixed BEFORE UPDATE OF scope_id ON limit_continuations
WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
