-- Delegation tracking, step 3 (docs/superpowers/specs/2026-11-29-delegations-design.md),
-- Postgres flavour. Kept in step with migrations/sqlite/202611290508_stall_dismissals.sql.
--
-- A stalled delegation or claimed task the human dismissed from Needs you, and when. Stalls are
-- computed when Needs you is read; a dismissed one stays hidden until it has activity after
-- `dismissed_at`. One row per target, replaced by a later dismissal. `target_id` is a
-- delegation's or a task's id, as `kind` says (no foreign key: it names either table).
CREATE TABLE stall_dismissals (
    kind          text NOT NULL CHECK (kind IN ('task', 'delegation')),
    target_id     uuid NOT NULL,
    dismissed_at  timestamptz NOT NULL,
    PRIMARY KEY (kind, target_id)
);
