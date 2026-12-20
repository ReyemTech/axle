-- The task timeline's read model (docs/superpowers/specs/2026-12-18-task-timeline.md): one
-- row per interval or point event of a task, written in the transaction of the change it
-- records. Kept in step with the SQLite migration. `ref` is the span's source identity
-- (an event id, a delegation or wait id, or a repo#number@head key); a span with one is
-- written once. A point has `ended_at = started_at`; an open interval has no `ended_at`.
SET LOCAL lock_timeout = '5s';
CREATE TABLE task_spans (
    scope_id   uuid NOT NULL DEFAULT axl_current_scope(),
    id         uuid NOT NULL,
    task_id    uuid NOT NULL,
    lane       text NOT NULL
               CHECK (lane IN ('owner', 'agent', 'ci', 'review', 'delivery', 'delegation', 'push')),
    kind       text NOT NULL,
    started_at timestamptz NOT NULL,
    ended_at   timestamptz,
    ref        text,
    label      text NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id)
);
CREATE UNIQUE INDEX task_spans_source ON task_spans (scope_id, task_id, lane, kind, ref)
    WHERE ref IS NOT NULL;
CREATE INDEX task_spans_task ON task_spans (scope_id, task_id, started_at, id);
CREATE INDEX task_spans_lane ON task_spans (scope_id, task_id, lane, started_at);
ALTER TABLE task_spans ENABLE ROW LEVEL SECURITY;
ALTER TABLE task_spans FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON task_spans
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
