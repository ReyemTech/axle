-- Merge-queue history (docs/process-metrics.md): one row per merge-group change or queue
-- removal Axle saw, written once by `dedupe_key`. Kept in step with the Postgres migration
-- of the same name. History starts at the upgrade: GitHub keeps no history to backfill.
--
-- `kind`: `formed` (a group's checks were requested), `merged`, `invalidated` (a group was
-- rebuilt) or `dequeued` (the PR left the queue without merging). `reason`: the forge's
-- removal reason, third-party text (NULL: not known). `head`: the merge group's commit.
-- `project_id`: the project of the task holding the PR, else of the repo (no foreign key,
-- as `delivery_merges`).
CREATE TABLE merge_queue_events (
    scope_id   TEXT NOT NULL DEFAULT '',
    id         TEXT NOT NULL,
    project_id TEXT,
    repo       TEXT NOT NULL,
    number     INTEGER NOT NULL,
    kind       TEXT NOT NULL CHECK (kind IN ('formed', 'merged', 'dequeued', 'invalidated')),
    reason     TEXT,
    head       TEXT,
    at         TEXT NOT NULL,
    dedupe_key TEXT NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE UNIQUE INDEX merge_queue_events_dedupe ON merge_queue_events (scope_id, dedupe_key);
CREATE INDEX merge_queue_events_at ON merge_queue_events (scope_id, at);
CREATE TRIGGER merge_queue_events_scope_required BEFORE INSERT ON merge_queue_events
WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER merge_queue_events_scope_fixed BEFORE UPDATE OF scope_id ON merge_queue_events
WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
