-- Tasks: parents Axle created itself, Postgres flavour. Kept in step with
-- migrations/sqlite/202612010537_auto_parent.sql.
--
-- `auto_parent` is true on a parent that Axle put above a running task when a subtask was
-- added to it (`insert_parent_above`). Such a parent finishes on its own when its last child
-- closes, instead of going to `review`. Existing ones are found by their `created` event,
-- whose payload names the task they were created `above`.
ALTER TABLE tasks ADD COLUMN auto_parent boolean NOT NULL DEFAULT false;

UPDATE tasks SET auto_parent = true
 WHERE id IN (SELECT task_id FROM task_events
               WHERE kind = 'created' AND payload ? 'above');
