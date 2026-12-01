-- Harness rate-limit windows, Postgres flavour. Kept in step with
-- migrations/sqlite/202612011627_account_limits.sql. `used_percent` is double precision, as
-- SQLite's REAL is, so both stores hold the same value.
CREATE TABLE account_limits (
    host           text NOT NULL,
    harness        text NOT NULL,
    account_ref    text NOT NULL,
    window_minutes bigint NOT NULL CHECK (window_minutes > 0),
    used_percent   double precision NOT NULL CHECK (used_percent >= 0 AND used_percent <= 100),
    resets_at      timestamptz,
    plan           text,
    source         text NOT NULL CHECK (source IN
                       ('codex_app_server', 'codex_rollout', 'claude_statusline', 'claude_sdk')),
    session_id     uuid REFERENCES sessions(id) ON DELETE SET NULL,
    observed_at    timestamptz NOT NULL,
    received_at    timestamptz NOT NULL,
    PRIMARY KEY (host, harness, account_ref, window_minutes)
);
CREATE INDEX account_limits_session ON account_limits (session_id, observed_at);

CREATE TABLE session_limit_accounts (
    session_id  uuid PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    host        text NOT NULL,
    harness     text NOT NULL,
    account_ref text NOT NULL,
    observed_at timestamptz NOT NULL
);
