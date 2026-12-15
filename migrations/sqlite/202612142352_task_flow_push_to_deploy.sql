-- First push to deployed (delivery metrics 3/4, see `store::process_metrics::flow` and
-- docs/process-metrics.md). Kept in step with
-- migrations/postgres/202612142352_task_flow_push_to_deploy.sql.
--
-- `task_prs.opened_at`: when the PR was opened (GitHub's `createdAt`), written by the
-- delivery engine's projector; backfilled from the stored PR snapshots.
-- `task_flow.first_push_at`: the earliest of the task's PRs' `opened_at` and `linked_at`.
-- `task_flow.deployed_at`: the task's own `deployed` stage, or its `released` stage when
-- the project's enabled stages end at `released`.
-- `task_flow_rollup` gains the `push_to_deployed` stage, from first push to deployed.
--
-- The backfill computes both exactly as the store's full rebuild does.

ALTER TABLE task_prs ADD COLUMN opened_at TEXT;

UPDATE task_prs
   SET opened_at = (
       SELECT MIN(strftime('%Y-%m-%dT%H:%M:%f000Z',
                           json_extract(ps.snapshot, '$.change.opened_at')))
         FROM pr_snapshots ps
        WHERE ps.scope_id = task_prs.scope_id AND lower(ps.repo_path) = task_prs.repo
          AND ps.number = task_prs.number
          AND json_extract(ps.snapshot, '$.change.opened_at') IS NOT NULL)
 WHERE number IS NOT NULL;

ALTER TABLE task_flow ADD COLUMN first_push_at TEXT;
ALTER TABLE task_flow ADD COLUMN deployed_at TEXT;
CREATE INDEX task_flow_first_push ON task_flow (scope_id, first_push_at);
CREATE INDEX task_flow_deployed ON task_flow (scope_id, deployed_at);

UPDATE task_flow
   SET first_push_at = (
           SELECT MIN(CASE WHEN p.opened_at < p.linked_at THEN p.opened_at
                           ELSE p.linked_at END)
             FROM task_prs p
            WHERE p.scope_id = task_flow.scope_id AND p.task_id = task_flow.task_id),
       deployed_at = COALESCE(
           (SELECT MAX(s.reached_at) FROM task_stages s
             WHERE s.scope_id = task_flow.scope_id AND s.task_id = task_flow.task_id
               AND s.stage = 'deployed' AND NOT s.implied),
           CASE WHEN EXISTS (SELECT 1 FROM project_delivery d
                              WHERE d.scope_id = task_flow.scope_id
                                AND d.project_id = task_flow.project_id
                                AND d.stages LIKE '%"released"%'
                                AND d.stages NOT LIKE '%"deployed"%')
                THEN released_at END);

INSERT INTO task_flow_rollup (scope_id, cell_key, bucket, project_id, stage, completed_n,
                              completed_micros)
SELECT x.scope_id, x.bucket || '|' || x.project_id || '|push_to_deployed', x.bucket,
       x.project_id, 'push_to_deployed', COUNT(*),
       SUM((unixepoch(substr(x.end_at, 1, 19)) - unixepoch(substr(x.start_at, 1, 19))) * 1000000
           + CAST(substr(x.end_at, 21, 6) AS INTEGER) - CAST(substr(x.start_at, 21, 6) AS INTEGER))
  FROM (SELECT scope_id, project_id, first_push_at AS start_at, deployed_at AS end_at,
               substr(deployed_at, 1, 13) AS bucket
          FROM task_flow
         WHERE first_push_at IS NOT NULL AND deployed_at IS NOT NULL
           AND deployed_at >= first_push_at) x
 GROUP BY x.scope_id, x.bucket, x.project_id;
