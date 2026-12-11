-- Dependencies wait for a delivery stage
-- (docs/superpowers/specs/2026-12-11-dependency-stages-design.md), SQLite flavour.
-- Kept in step with migrations/postgres/202612110222_dependency_until.sql.
--
-- `waiting_until` is the stage a block waiting on a task (`waiting_kind = 'task'`) waits
-- for; `until_stage` is the stage a `blocked-by` link's blocker must reach. NULL means
-- `merged`, the rule before this column existed, so no row is written. `done` waits for
-- the blocker's status, not a stage.
ALTER TABLE tasks ADD COLUMN waiting_until TEXT
    CHECK (waiting_until IS NULL OR waiting_until IN ('merged', 'released', 'deployed', 'done'));
ALTER TABLE task_links ADD COLUMN until_stage TEXT
    CHECK (until_stage IS NULL OR until_stage IN ('merged', 'released', 'deployed', 'done'));
