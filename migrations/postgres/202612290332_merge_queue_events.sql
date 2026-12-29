-- Merge-queue history (docs/process-metrics.md): one row per merge-group change or queue
-- removal Axle saw, written once by `dedupe_key`. Kept in step with the SQLite migration
-- of the same name. History starts at the upgrade: GitHub keeps no history to backfill.
--
-- `kind`: `formed` (a group's checks were requested), `merged`, `invalidated` (a group was
-- rebuilt) or `dequeued` (the PR left the queue without merging). `reason`: the forge's
-- removal reason, third-party text (NULL: not known). `head`: the merge group's commit.
-- `project_id`: the project of the task holding the PR, else of the repo (no foreign key,
-- as `delivery_merges`).
SET LOCAL lock_timeout = '5s';
CREATE TABLE merge_queue_events (
    scope_id   uuid NOT NULL DEFAULT axl_current_scope(),
    id         uuid NOT NULL,
    project_id uuid,
    repo       text NOT NULL,
    number     bigint NOT NULL,
    kind       text NOT NULL CHECK (kind IN ('formed', 'merged', 'dequeued', 'invalidated')),
    reason     text,
    head       text,
    at         timestamptz NOT NULL,
    dedupe_key text NOT NULL,
    PRIMARY KEY (scope_id, id)
);
CREATE UNIQUE INDEX merge_queue_events_dedupe ON merge_queue_events (scope_id, dedupe_key);
CREATE INDEX merge_queue_events_at ON merge_queue_events (scope_id, at);
ALTER TABLE merge_queue_events ENABLE ROW LEVEL SECURITY;
ALTER TABLE merge_queue_events FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON merge_queue_events
    USING (scope_id = (SELECT axl_current_scope())) WITH CHECK (scope_id = axl_current_scope());
