-- Delegation tracking, step 1 (docs/superpowers/specs/2026-11-29-delegations-design.md),
-- SQLite flavour. Kept in step with migrations/postgres/202611290304_delegations.sql.
--
-- One row per subagent a session dispatched through its harness (Claude Code's Agent/Task
-- tool), recorded by `axl hook`. `call_id` is the harness's tool-use id (it pairs the
-- PreToolUse and PostToolUse of one dispatch), `harness_agent_id` the subagent's id (it pairs
-- the dispatch with the subagent's own hook events). The brief is peer text, at most 64 KB.
-- Stored `status` is `active`, `done` or `lost`; `quiet` is computed when read, from
-- `last_activity_at`. Live state: the session, agent and project follow a project merge.
CREATE TABLE delegations (
    id                TEXT PRIMARY KEY,
    session_id        TEXT NOT NULL REFERENCES sessions(id),
    agent_id          TEXT NOT NULL REFERENCES agents(id),
    project_id        TEXT REFERENCES projects(id),
    task_id           TEXT REFERENCES tasks(id),
    call_id           TEXT,
    harness_agent_id  TEXT,
    description       TEXT NOT NULL,
    brief             TEXT NOT NULL,
    model             TEXT,
    subagent_type     TEXT,
    isolation         TEXT,
    output_path       TEXT,
    status            TEXT NOT NULL CHECK (status IN ('active', 'done', 'lost')),
    created_at        TEXT NOT NULL,
    last_activity_at  TEXT NOT NULL,
    last_tool         TEXT,
    finished_at       TEXT
);
CREATE UNIQUE INDEX delegations_call ON delegations (session_id, call_id);
-- One subagent id names at most one delegation of a session.
CREATE UNIQUE INDEX delegations_session_agent ON delegations (session_id, harness_agent_id)
    WHERE harness_agent_id IS NOT NULL;
CREATE INDEX delegations_task ON delegations (task_id);
