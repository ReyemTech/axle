-- Harness rate-limit windows: the latest reading per account and window, for autonomy's
-- subscription gate (docs/superpowers/specs/2026-12-01-autonomy-design.md).
--
-- An account is (host, harness, account_ref); account_ref is a SHA-256 prefix of the
-- harness's own account id, hashed on the machine, or 'default'. Windows are classified by
-- length (300 = five-hour, 10080 = weekly); others are kept and shown, not gated. A row only
-- moves forward in observed_at. No project column: one account's windows hold every project
-- whose sessions use it, and project merges never touch the table.
CREATE TABLE account_limits (
    host           TEXT NOT NULL,
    harness        TEXT NOT NULL,
    account_ref    TEXT NOT NULL,
    window_minutes INTEGER NOT NULL CHECK (window_minutes > 0),
    used_percent   REAL NOT NULL CHECK (used_percent >= 0 AND used_percent <= 100),
    resets_at      TEXT,
    plan           TEXT,
    source         TEXT NOT NULL CHECK (source IN
                       ('codex_app_server', 'codex_rollout', 'claude_statusline', 'claude_sdk')),
    session_id     TEXT REFERENCES sessions(id) ON DELETE SET NULL,
    observed_at    TEXT NOT NULL,
    received_at    TEXT NOT NULL,
    PRIMARY KEY (host, harness, account_ref, window_minutes)
);
CREATE INDEX account_limits_session ON account_limits (session_id, observed_at);

-- The account each session last reported a reading for, kept apart from the readings so
-- another session refreshing the same account's windows does not unbind this one.
CREATE TABLE session_limit_accounts (
    session_id  TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    host        TEXT NOT NULL,
    harness     TEXT NOT NULL,
    account_ref TEXT NOT NULL,
    observed_at TEXT NOT NULL
);
