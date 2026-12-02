-- Tasks: done stage backfill, Postgres flavour. Kept in step with
-- migrations/sqlite/202612021500_done_stage_backfill.sql.
--
-- A delivering parent that the parent rule closed kept its derived stage (often
-- 'merged') even when its own PR had reached further (a release closed it), so the board
-- showed no release chip. Raise each done task's stage to the furthest of its own
-- task_stages rows when that is further. Forward only; other tasks are untouched.
UPDATE tasks
   SET delivery_stage = (
         SELECT s.stage
           FROM task_stages s
          WHERE s.task_id = tasks.id
          ORDER BY CASE s.stage WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                                WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END DESC
          LIMIT 1)
 WHERE status = 'done'
   AND (SELECT MAX(CASE s.stage WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                                WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END)
          FROM task_stages s
         WHERE s.task_id = tasks.id)
     > CASE delivery_stage WHEN 'in_pr' THEN 1 WHEN 'merged' THEN 2
                           WHEN 'released' THEN 3 WHEN 'deployed' THEN 4 ELSE 0 END;
