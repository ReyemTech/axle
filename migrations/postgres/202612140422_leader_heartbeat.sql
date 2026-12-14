-- The background leader's heartbeat (see `service::leader`). Kept in step with
-- migrations/sqlite/202612140422_leader_heartbeat.sql.
--
-- One row for the whole database: when the replica holding the leader lock last confirmed
-- its lock session, and which replica that was. A replica that wins the lock on its first
-- attempt after boot reads it to tell a clean start from a takeover of a leader that may
-- still be running for the rest of its window.
--
-- Unscoped, like `scopes`, `scope_keys` and `token_grants`: there is one leader per
-- database, not per scope. No `scope_id`, no row-level security; `id` is always 1.

SET LOCAL lock_timeout = '5s';

CREATE TABLE leader_heartbeat (
    id         smallint PRIMARY KEY CHECK (id = 1),
    holder     text NOT NULL,
    beat_at    timestamptz NOT NULL
);
