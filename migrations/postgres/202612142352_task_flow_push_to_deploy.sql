-- First push to deployed (delivery metrics 3/4, see `store::process_metrics::flow` and
-- docs/process-metrics.md). Kept in step with
-- migrations/sqlite/202612142352_task_flow_push_to_deploy.sql.
--
-- `task_prs.opened_at`: when the PR was opened (GitHub's `createdAt`), written by the
-- delivery engine's projector; backfilled from the stored PR snapshots.
-- `task_flow.first_push_at`: the earliest of the task's PRs' `opened_at` and `linked_at`.
-- `task_flow.deployed_at`: the task's own `deployed` stage, or its `released` stage when
-- the project's enabled stages end at `released`.
-- `task_flow_rollup` gains the `push_to_deployed` stage, from first push to deployed.
--
-- The backfill binds each scope in turn (row-level security is forced on every table it
-- reads and writes) and computes both exactly as the store's full rebuild does. Plain
-- `CREATE INDEX` (a SHARE lock while it builds), before the server serves.

SET LOCAL lock_timeout = '5s';

ALTER TABLE task_prs ADD COLUMN opened_at timestamptz;
ALTER TABLE task_flow ADD COLUMN first_push_at timestamptz;
ALTER TABLE task_flow ADD COLUMN deployed_at timestamptz;
CREATE INDEX task_flow_first_push ON task_flow (scope_id, first_push_at);
CREATE INDEX task_flow_deployed ON task_flow (scope_id, deployed_at);

DO $$
DECLARE
    s uuid;
BEGIN
    FOR s IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', s::text, true);
        UPDATE task_prs tp
           SET opened_at = (
               SELECT MIN((ps.snapshot -> 'change' ->> 'opened_at')::timestamptz)
                 FROM pr_snapshots ps
                WHERE ps.scope_id = s AND lower(ps.repo_path) = tp.repo
                  AND ps.number = tp.number
                  AND ps.snapshot -> 'change' ->> 'opened_at' IS NOT NULL)
         WHERE tp.scope_id = s AND tp.number IS NOT NULL;
        UPDATE task_flow f
           SET first_push_at = (
                   SELECT MIN(CASE WHEN p.opened_at < p.linked_at THEN p.opened_at
                                   ELSE p.linked_at END)
                     FROM task_prs p
                    WHERE p.scope_id = s AND p.task_id = f.task_id),
               deployed_at = COALESCE(
                   (SELECT MAX(st.reached_at) FROM task_stages st
                     WHERE st.scope_id = s AND st.task_id = f.task_id
                       AND st.stage = 'deployed' AND NOT st.implied),
                   CASE WHEN EXISTS (SELECT 1 FROM project_delivery d
                                      WHERE d.scope_id = s AND d.project_id = f.project_id
                                        AND d.stages @> '["released"]'
                                        AND NOT d.stages @> '["deployed"]')
                        THEN f.released_at END)
         WHERE f.scope_id = s;
        INSERT INTO task_flow_rollup (scope_id, cell_key, bucket, project_id, stage,
                                      completed_n, completed_micros)
        SELECT s, x.bucket || '|' || x.project_id::text || '|push_to_deployed', x.bucket,
               x.project_id, 'push_to_deployed', COUNT(*),
               SUM(CAST(EXTRACT(EPOCH FROM (x.end_at - x.start_at)) * 1000000 AS BIGINT))
          FROM (SELECT project_id, first_push_at AS start_at, deployed_at AS end_at,
                       to_char(deployed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24') AS bucket
                  FROM task_flow
                 WHERE scope_id = s AND first_push_at IS NOT NULL AND deployed_at IS NOT NULL
                   AND deployed_at >= first_push_at) x
         GROUP BY x.bucket, x.project_id;
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
