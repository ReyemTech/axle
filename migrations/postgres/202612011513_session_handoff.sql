-- Session handoff (docs/superpowers/specs/2026-12-01-session-handoff-design.md), Postgres
-- flavour. Kept in step with migrations/sqlite/202612011513_session_handoff.sql.
--
-- `session_handoffs`: one row per handoff Axle asked a session for. `state` moves
-- requested → composing → saved → resetting | awaiting_clear → consumed, or ends
-- cancelled / expired; every move is one guarded UPDATE. A session holds at most one live
-- handoff (`session_handoffs_live`). `body` is agent-written markdown (at most 32 KiB).
-- `to_session_id` is the session that received it at SessionStart (the same session when
-- the bridge survived the clear).
CREATE TABLE session_handoffs (
    id               uuid PRIMARY KEY,
    project_id       uuid NOT NULL REFERENCES projects(id),
    agent_id         uuid NOT NULL REFERENCES agents(id),
    session_id       uuid NOT NULL REFERENCES sessions(id),
    to_session_id    uuid REFERENCES sessions(id),
    trigger          text NOT NULL CHECK (trigger IN ('context', 'task_done', 'human')),
    requested_by     text NOT NULL CHECK (requested_by IN ('axle', 'human')),
    task_id          uuid REFERENCES tasks(id),
    state            text NOT NULL CHECK (state IN ('requested', 'composing', 'saved',
                     'resetting', 'awaiting_clear', 'consumed', 'cancelled', 'expired')),
    context_percent  double precision,
    body             text,
    reset_mode       text CHECK (reset_mode IN ('driver', 'human')),
    driver           text CHECK (driver IN ('herdr', 'tmux')),
    compose_count    integer NOT NULL DEFAULT 0,
    detail           text,
    created_at       timestamptz NOT NULL,
    composed_at      timestamptz,
    saved_at         timestamptz,
    reset_at         timestamptz,
    consumed_at      timestamptz,
    updated_at       timestamptz NOT NULL
);
CREATE UNIQUE INDEX session_handoffs_live ON session_handoffs (session_id)
    WHERE state IN ('requested', 'composing', 'saved', 'resetting', 'awaiting_clear');
CREATE INDEX session_handoffs_agent ON session_handoffs (agent_id, created_at);

-- `session_runtime`: what the session's hooks and bridge last reported about where it runs
-- (the harness's own session id, hashed; its pid; the pane driver and pane) and how full
-- its context is. Live state, rebuilt by the next SessionStart and heartbeat.
CREATE TABLE session_runtime (
    session_id        uuid PRIMARY KEY REFERENCES sessions(id),
    harness_session   text,
    harness_pid       bigint,
    driver            text CHECK (driver IN ('herdr', 'tmux')),
    driver_usable     boolean NOT NULL DEFAULT false,
    pane_id           text,
    context_percent   double precision,
    context_tokens    bigint,
    context_window    bigint,
    context_source    text,
    context_at        timestamptz,
    updated_at        timestamptz NOT NULL
);
