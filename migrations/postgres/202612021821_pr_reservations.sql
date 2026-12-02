-- PR file reservations per PR (docs/superpowers/specs/2026-12-02-pr-stacks-design.md),
-- Postgres flavour. Kept in step with migrations/sqlite/202612021821_pr_reservations.sql.
--
-- A task's `pr` reservations were the files of its one PR. With a stack, each open PR
-- reserves its own files: `pr_repo` and `pr_number` name the PR (`''` and 0 for `declared`
-- rows), and are part of the key, so two PRs of a task may reserve the same glob and merging
-- one ends only its own. Existing `pr` rows belong to the PR the task's last `pr_paths` event
-- recorded them for (the stack's current PR when they were written, not the last linked);
-- rows with no such event or PR were not live and are dropped.
ALTER TABLE file_reservations ADD COLUMN pr_repo text NOT NULL DEFAULT '';
ALTER TABLE file_reservations ADD COLUMN pr_number bigint NOT NULL DEFAULT 0;

UPDATE file_reservations r
   SET pr_repo = p.repo, pr_number = p.number
  FROM task_prs p
 WHERE r.source = 'pr'
   AND p.task_id = r.task_id
   AND p.url = (SELECT q.url FROM task_prs q
                 WHERE q.task_id = r.task_id
                   AND q.number = (SELECT (e.payload->>'number')::bigint FROM task_events e
                                    WHERE e.task_id = r.task_id AND e.kind = 'pr_paths'
                                    ORDER BY e.created_at DESC, e.id DESC
                                    LIMIT 1)
                 ORDER BY q.url
                 LIMIT 1);
DELETE FROM file_reservations WHERE source = 'pr' AND pr_number = 0;

ALTER TABLE file_reservations DROP CONSTRAINT file_reservations_pkey;
ALTER TABLE file_reservations ADD PRIMARY KEY (task_id, source, pr_repo, pr_number, glob);
