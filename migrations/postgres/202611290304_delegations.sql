-- Delegation tracking, step 1 (docs/superpowers/specs/2026-11-29-delegations-design.md),
-- Postgres flavour. Kept in step with migrations/sqlite/202611290304_delegations.sql.
--
-- One row per subagent a session dispatched through its harness (Claude Code's Agent/Task
-- tool), recorded by `axl hook`. `call_id` is the harness's tool-use id (it pairs the
-- PreToolUse and PostToolUse of one dispatch), `harness_agent_id` the subagent's id (it pairs
-- the dispatch with the subagent's own hook events). The brief is peer text, at most 64 KB.
-- Stored `status` is `active`, `done` or `lost`; `quiet` is computed when read, from
-- `last_activity_at`. Live state: the session, agent and project follow a project merge.
CREATE TABLE delegations (
    id                uuid PRIMARY KEY,
    session_id        uuid NOT NULL REFERENCES sessions(id),
    agent_id          uuid NOT NULL REFERENCES agents(id),
    project_id        uuid REFERENCES projects(id),
    task_id           uuid REFERENCES tasks(id),
    call_id           text,
    harness_agent_id  text,
    description       text NOT NULL,
    brief             text NOT NULL,
    model             text,
    subagent_type     text,
    isolation         text,
    output_path       text,
    status            text NOT NULL CHECK (status IN ('active', 'done', 'lost')),
    created_at        timestamptz NOT NULL,
    last_activity_at  timestamptz NOT NULL,
    last_tool         text,
    finished_at       timestamptz
);
CREATE UNIQUE INDEX delegations_call ON delegations (session_id, call_id);
-- One subagent id names at most one delegation of a session.
CREATE UNIQUE INDEX delegations_session_agent ON delegations (session_id, harness_agent_id)
    WHERE harness_agent_id IS NOT NULL;
CREATE INDEX delegations_task ON delegations (task_id);
