-- WIP by status per day (docs/process-metrics.md): the reads go by lane, kind and end, so a
-- window finds its spans without scanning every task's. Kept in step with the Postgres
-- migration of the same name.
CREATE INDEX task_spans_wip ON task_spans (scope_id, lane, kind, ended_at);
