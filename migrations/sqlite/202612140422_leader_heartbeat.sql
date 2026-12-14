-- The background leader's heartbeat (see `service::leader`). Kept in step with
-- migrations/postgres/202612140422_leader_heartbeat.sql.
--
-- One row for the whole database: when the replica holding the leader lock last confirmed
-- its lock session, and which replica that was. SQLite has no election (the one process
-- leads), so the table only keeps the two backends' schemas alike.
--
-- Unscoped, like `scopes`, `scope_keys` and `token_grants`: no `scope_id`, no scope
-- triggers; `id` is always 1.

CREATE TABLE leader_heartbeat (
    id         INTEGER PRIMARY KEY CHECK (id = 1),
    holder     TEXT NOT NULL,
    beat_at    TEXT NOT NULL
);
