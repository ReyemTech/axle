-- Per-project activity reads use indexed MAX lookups, so keep their scope/project/time
-- columns together. Message and PR activity can be absent and do not need index entries
-- without both the project and timestamp.
CREATE INDEX project_activity_tasks_created
    ON tasks (scope_id, project_id, created_at);
CREATE INDEX project_activity_tasks_updated
    ON tasks (scope_id, project_id, updated_at);
CREATE INDEX project_activity_messages
    ON messages (scope_id, project_id, created_at)
    WHERE project_id IS NOT NULL;
CREATE INDEX project_activity_task_prs
    ON task_prs (scope_id, project_id, checked_at)
    WHERE project_id IS NOT NULL AND checked_at IS NOT NULL;
