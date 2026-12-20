-- The task timeline's read model (docs/superpowers/specs/2026-12-18-task-timeline.md): one
-- row per interval or point event of a task, written in the transaction of the change it
-- records. Kept in step with the Postgres migration. `ref` is the span's source identity
-- (an event id, a delegation or wait id, or a repo#number@head key); a span with one is
-- written once. A point has `ended_at = started_at`; an open interval has no `ended_at`.
CREATE UNIQUE INDEX IF NOT EXISTS tasks_scope_id_id ON tasks(scope_id, id);
CREATE TABLE task_spans (
    scope_id   TEXT NOT NULL DEFAULT '',
    id         TEXT NOT NULL,
    task_id    TEXT NOT NULL,
    lane       TEXT NOT NULL
               CHECK (lane IN ('owner', 'agent', 'ci', 'review', 'delivery', 'delegation', 'push')),
    kind       TEXT NOT NULL,
    started_at TEXT NOT NULL,
    ended_at   TEXT,
    ref        TEXT,
    label      TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (scope_id, id),
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id)
);
CREATE UNIQUE INDEX task_spans_source ON task_spans (scope_id, task_id, lane, kind, ref)
    WHERE ref IS NOT NULL;
CREATE INDEX task_spans_task ON task_spans (scope_id, task_id, started_at, id);
CREATE INDEX task_spans_lane ON task_spans (scope_id, task_id, lane, started_at);
CREATE TRIGGER task_spans_scope_required BEFORE INSERT ON task_spans WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_spans_scope_fixed BEFORE UPDATE OF scope_id ON task_spans WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
