-- Session handoff (docs/superpowers/specs/2026-12-01-session-handoff-design.md), SQLite
-- flavour. Kept in step with migrations/postgres/202612011513_session_handoff.sql.
--
-- `session_handoffs`: one row per handoff Axle asked a session for. `state` moves
-- requested → composing → saved → resetting | awaiting_clear → consumed, or ends
-- cancelled / expired; every move is one guarded UPDATE. A session holds at most one live
-- handoff (`session_handoffs_live`). `body` is agent-written markdown (at most 32 KiB).
-- `to_session_id` is the session that received it at SessionStart (the same session when
-- the bridge survived the clear).
CREATE TABLE session_handoffs (
    id               TEXT PRIMARY KEY,
    project_id       TEXT NOT NULL REFERENCES projects(id),
    agent_id         TEXT NOT NULL REFERENCES agents(id),
    session_id       TEXT NOT NULL REFERENCES sessions(id),
    to_session_id    TEXT REFERENCES sessions(id),
    trigger          TEXT NOT NULL CHECK (trigger IN ('context', 'task_done', 'human')),
    requested_by     TEXT NOT NULL CHECK (requested_by IN ('axle', 'human')),
    task_id          TEXT REFERENCES tasks(id),
    state            TEXT NOT NULL CHECK (state IN ('requested', 'composing', 'saved',
                     'resetting', 'awaiting_clear', 'consumed', 'cancelled', 'expired')),
    context_percent  REAL,
    body             TEXT,
    reset_mode       TEXT CHECK (reset_mode IN ('driver', 'human')),
    driver           TEXT CHECK (driver IN ('herdr', 'tmux')),
    compose_count    INTEGER NOT NULL DEFAULT 0,
    detail           TEXT,
    created_at       TEXT NOT NULL,
    composed_at      TEXT,
    saved_at         TEXT,
    reset_at         TEXT,
    consumed_at      TEXT,
    updated_at       TEXT NOT NULL
);
CREATE UNIQUE INDEX session_handoffs_live ON session_handoffs (session_id)
    WHERE state IN ('requested', 'composing', 'saved', 'resetting', 'awaiting_clear');
CREATE INDEX session_handoffs_agent ON session_handoffs (agent_id, created_at);

-- `session_runtime`: what the session's hooks and bridge last reported about where it runs
-- (the harness's own session id, hashed; its pid; the pane driver and pane) and how full
-- its context is. Live state, rebuilt by the next SessionStart and heartbeat.
CREATE TABLE session_runtime (
    session_id        TEXT PRIMARY KEY REFERENCES sessions(id),
    harness_session   TEXT,
    harness_pid       INTEGER,
    driver            TEXT CHECK (driver IN ('herdr', 'tmux')),
    driver_usable     INTEGER NOT NULL DEFAULT 0 CHECK (driver_usable IN (0, 1)),
    pane_id           TEXT,
    context_percent   REAL,
    context_tokens    INTEGER,
    context_window    INTEGER,
    context_source    TEXT,
    context_at        TEXT,
    updated_at        TEXT NOT NULL
);
