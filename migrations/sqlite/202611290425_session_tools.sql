-- Delegation tracking, step 2 (docs/superpowers/specs/2026-11-29-delegations-design.md),
-- SQLite flavour. Kept in step with migrations/postgres/202611290425_session_tools.sql.
--
-- The last tool a session's hooks reported (`POST /v1/activity`) and when, for the Overview's
-- agent list. One row per session, replaced in place; the session's last activity itself is
-- `sessions.last_tool_call_at`.
CREATE TABLE session_tools (
    session_id  TEXT PRIMARY KEY REFERENCES sessions(id),
    tool        TEXT NOT NULL,
    at          TEXT NOT NULL
);
