-- Tasks: priority, SQLite flavour. Kept in step with
-- migrations/postgres/202612020524_task_priority.sql.
--
-- `priority` orders waiting work (priority first, then oldest). Tasks written before it
-- existed take it from a `[P0]`..`[P3]` title prefix, once; titles are not changed.
ALTER TABLE tasks ADD COLUMN priority TEXT NOT NULL DEFAULT 'normal'
    CHECK (priority IN ('low', 'normal', 'high', 'urgent'));

UPDATE tasks
   SET priority = CASE upper(substr(ltrim(title), 1, 4))
                    WHEN '[P0]' THEN 'urgent'
                    WHEN '[P1]' THEN 'high'
                    WHEN '[P3]' THEN 'low'
                  END
 WHERE upper(substr(ltrim(title), 1, 4)) IN ('[P0]', '[P1]', '[P3]');
