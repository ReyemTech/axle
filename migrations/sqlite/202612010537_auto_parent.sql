-- Tasks: parents Axle created itself, SQLite flavour. Kept in step with
-- migrations/postgres/202612010537_auto_parent.sql.
--
-- `auto_parent` is 1 on a parent that Axle put above a running task when a subtask was
-- added to it (`insert_parent_above`). Such a parent finishes on its own when its last child
-- closes, instead of going to `review`. Existing ones are found by their `created` event,
-- whose payload names the task they were created `above`.
ALTER TABLE tasks ADD COLUMN auto_parent INTEGER NOT NULL DEFAULT 0
    CHECK (auto_parent IN (0, 1));

UPDATE tasks SET auto_parent = 1
 WHERE id IN (SELECT task_id FROM task_events
               WHERE kind = 'created' AND json_valid(payload)
                 AND json_extract(payload, '$.above') IS NOT NULL);
