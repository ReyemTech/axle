-- Advisory file reservations, step 1 (docs/superpowers/specs/2026-11-29-file-reservations-design.md),
-- Postgres flavour. Kept in step with migrations/sqlite/202611291752_reservations.sql.
--
-- The repo-relative globs a task reserves. `declared`: set with `task_claim` / `task_update`
-- `paths` (each declaration replaces the set and records a `paths_declared` task event, so the
-- history stays append-only); `pr` is reserved for the PR's changed files (step 2).
-- `agent_id` is the agent that held the task when a glob was declared (always set for
-- `declared`; a later source not tied to a holder may leave it NULL). A reservation is
-- live while its task is held (`planning`, `claimed`, `blocked`, `review`) by that agent with
-- an unexpired lease; that is a query filter, so rows are never swept. The project is the
-- task's (read through `tasks`), so a project fold moves reservations with their tasks.
CREATE TABLE file_reservations (
    task_id      uuid NOT NULL REFERENCES tasks(id),
    source       text NOT NULL CHECK (source IN ('declared', 'pr')),
    glob         text NOT NULL,
    agent_id     uuid REFERENCES agents(id),
    declared_at  timestamptz NOT NULL,
    PRIMARY KEY (task_id, source, glob)
);
