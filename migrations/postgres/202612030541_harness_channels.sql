-- Harness wake channels and receiver leases
-- (docs/superpowers/specs/2026-11-30-harness-adapters-design.md, "Store changes (step 1b)"),
-- Postgres flavour. Kept in step with migrations/sqlite/202612030541_harness_channels.sql.
--
-- `sessions.wake_channel`'s CHECK widens to every planned channel (`copilot-ui`, `monitor`,
-- `gateway` join the 0010 list), and `receiver_id` / `receiver_until` hold the session's
-- receiver lease (the `axl watch` process that speaks for a monitor session).

ALTER TABLE sessions DROP CONSTRAINT sessions_wake_channel_check;
ALTER TABLE sessions ADD CONSTRAINT sessions_wake_channel_check
    CHECK (wake_channel IN ('none', 'claude-socket', 'claude-monitor', 'codex-app-server',
                            'opencode-api', 'copilot-ui', 'monitor', 'gateway'));

ALTER TABLE sessions ADD COLUMN receiver_id text;
ALTER TABLE sessions ADD COLUMN receiver_until timestamptz;
