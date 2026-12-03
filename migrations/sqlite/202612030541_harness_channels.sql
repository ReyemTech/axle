-- no-transaction
-- Harness wake channels and receiver leases
-- (docs/superpowers/specs/2026-11-30-harness-adapters-design.md, "Store changes (step 1b)"),
-- SQLite flavour. Kept in step with migrations/postgres/202612030541_harness_channels.sql.
--
-- `sessions.wake_channel`'s CHECK widens to every planned channel (`copilot-ui`, `monitor`,
-- `gateway` join the 0010 list), and `receiver_id` / `receiver_until` hold the session's
-- receiver lease (the `axl watch` process that speaks for a monitor session).
--
-- SQLite cannot change a CHECK constraint in place, so `sessions` is rebuilt with the
-- create-copy-drop-rename procedure of 0010. Foreign keys must be off while the old table is
-- dropped, and `PRAGMA foreign_keys` is a no-op inside a transaction, so this migration runs
-- outside sqlx's transaction and opens its own around the rebuild. Every column added since
-- 0001 (0010's turn and wake columns, 0011's `turn_reported_at`) is copied with its CHECK
-- and REFERENCES, and `sessions_agent` is recreated. Other tables' references to `sessions`
-- name the table, so they bind to the rebuilt one; `PRAGMA foreign_key_check` runs before
-- the commit.

PRAGMA foreign_keys = OFF;

BEGIN IMMEDIATE;

CREATE TABLE sessions_new (
    id                 TEXT PRIMARY KEY,
    agent_id           TEXT NOT NULL REFERENCES agents(id),
    token_id           TEXT NOT NULL REFERENCES tokens(id),
    started_at         TEXT NOT NULL,
    last_heartbeat_at  TEXT NOT NULL,
    last_tool_call_at  TEXT NOT NULL,
    turn_state         TEXT NOT NULL DEFAULT 'unknown'
                       CHECK (turn_state IN ('unknown', 'busy', 'idle')),
    turn_state_at      TEXT,
    wake_channel       TEXT NOT NULL DEFAULT 'none'
                       CHECK (wake_channel IN ('none', 'claude-socket', 'claude-monitor',
                                               'codex-app-server', 'opencode-api',
                                               'copilot-ui', 'monitor', 'gateway')),
    wake_task_id       TEXT,
    wake_until         TEXT,
    last_woken_at      TEXT,
    run_id             TEXT,
    turn_reported_at   TEXT,
    receiver_id        TEXT,
    receiver_until     TEXT
);

INSERT INTO sessions_new
       (id, agent_id, token_id, started_at, last_heartbeat_at, last_tool_call_at, turn_state,
        turn_state_at, wake_channel, wake_task_id, wake_until, last_woken_at, run_id,
        turn_reported_at)
SELECT id, agent_id, token_id, started_at, last_heartbeat_at, last_tool_call_at, turn_state,
       turn_state_at, wake_channel, wake_task_id, wake_until, last_woken_at, run_id,
       turn_reported_at
  FROM sessions;

DROP TABLE sessions;
ALTER TABLE sessions_new RENAME TO sessions;

CREATE INDEX sessions_agent ON sessions (agent_id);

PRAGMA foreign_key_check;

COMMIT;

PRAGMA foreign_keys = ON;
