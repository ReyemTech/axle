-- The task-flow rollup behind the process metrics' stage durations (see
-- `store::process_metrics::flow`). Kept in step with
-- migrations/sqlite/202612122130_stats_rollup_task_flow.sql.
--
-- `task_flow`: one row per task, the marks its stage durations are measured between:
-- `created_at`, the first `claimed` event, its own (not implied) `in_pr`, `merged` and
-- `released` stages, `done_at`, and its project. Indexed on each end mark for the raw edges
-- of a read.
-- `task_flow_rollup`: per (UTC hour, project, stage) cell, the completed spans ending in that
-- hour: their count and duration sum in microseconds. `cell_key` is the Rust
-- `flow_cell_key` text. Writers recompute a task's facts and add the difference to the cells
-- in the transaction that records its event or stage.
--
-- Both are scoped: `scope_id` defaults to the bound scope, row-level security is enabled and
-- forced under the `axl_scope` policy. Neither references another table (they are derived;
-- a purge deletes them first). The backfill binds each scope in turn and computes both
-- exactly as the store's full rebuild does.
--
-- Plain `CREATE INDEX` (a SHARE lock while it builds), before the server serves;
-- `lock_timeout` turns a wait behind a long writer into an error instead of a queue.

SET LOCAL lock_timeout = '5s';
-- The backfill joins every task to its grouped events and stages: hash joins, whatever the
-- statistics say.
SET LOCAL enable_nestloop = off;

CREATE TABLE task_flow (
    scope_id     uuid NOT NULL DEFAULT axl_current_scope(),
    task_id      uuid NOT NULL,
    project_id   uuid NOT NULL,
    created_at   timestamptz NOT NULL,
    claimed_at   timestamptz,
    in_pr_at     timestamptz,
    merged_at    timestamptz,
    released_at  timestamptz,
    done_at      timestamptz,
    PRIMARY KEY (scope_id, task_id)
);
CREATE INDEX task_flow_done ON task_flow (scope_id, done_at);
CREATE INDEX task_flow_claimed ON task_flow (scope_id, claimed_at);
CREATE INDEX task_flow_in_pr ON task_flow (scope_id, in_pr_at);
CREATE INDEX task_flow_merged ON task_flow (scope_id, merged_at);
CREATE INDEX task_flow_released ON task_flow (scope_id, released_at);

ALTER TABLE task_flow ENABLE ROW LEVEL SECURITY;
ALTER TABLE task_flow FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON task_flow
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

CREATE TABLE task_flow_rollup (
    scope_id          uuid NOT NULL DEFAULT axl_current_scope(),
    cell_key          text NOT NULL,
    bucket            text NOT NULL,
    project_id        uuid NOT NULL,
    stage             text NOT NULL,
    completed_n       bigint NOT NULL DEFAULT 0,
    completed_micros  bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_id, cell_key)
);
CREATE INDEX task_flow_rollup_bucket ON task_flow_rollup (scope_id, bucket);

ALTER TABLE task_flow_rollup ENABLE ROW LEVEL SECURITY;
ALTER TABLE task_flow_rollup FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON task_flow_rollup
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

-- No index for the reconcile's "changed since" scan of tasks and task_stages: it runs every
-- 10 minutes, and on SQLite (no planner statistics) a `(scope_id, reached_at)` index on
-- task_stages displaces the per-task key in the stage joins and makes them quadratic.

DO $$
DECLARE
    s uuid;
BEGIN
    FOR s IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', s::text, true);
        INSERT INTO task_flow (scope_id, task_id, project_id, created_at, claimed_at, in_pr_at,
                               merged_at, released_at, done_at)
        SELECT s, t.id, t.project_id, t.created_at, c.claimed_at, st.in_pr_at, st.merged_at,
               st.released_at, t.done_at
          FROM tasks t
          LEFT JOIN (SELECT task_id, MIN(created_at) AS claimed_at FROM task_events
                      WHERE scope_id = s AND kind = 'claimed' GROUP BY task_id) c
            ON c.task_id = t.id
          LEFT JOIN (SELECT task_id,
                            MAX(CASE WHEN stage = 'in_pr' THEN reached_at END) AS in_pr_at,
                            MAX(CASE WHEN stage = 'merged' THEN reached_at END) AS merged_at,
                            MAX(CASE WHEN stage = 'released' THEN reached_at END) AS released_at
                       FROM task_stages WHERE scope_id = s AND NOT implied GROUP BY task_id) st
            ON st.task_id = t.id
         WHERE t.scope_id = s;
        INSERT INTO task_flow_rollup (scope_id, cell_key, bucket, project_id, stage,
                                      completed_n, completed_micros)
        SELECT s, x.bucket || '|' || x.project_id::text || '|' || x.stage, x.bucket,
               x.project_id, x.stage, COUNT(*),
               SUM(CAST(EXTRACT(EPOCH FROM (x.end_at - x.start_at)) * 1000000 AS BIGINT))
          FROM (SELECT project_id, stage, start_at, end_at,
                       to_char(end_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24') AS bucket
                  FROM (SELECT project_id, 'cycle_time'::text AS stage, created_at AS start_at,
                               done_at AS end_at FROM task_flow WHERE scope_id = s
                        UNION ALL
                        SELECT project_id, 'open_to_claimed', created_at, claimed_at
                          FROM task_flow WHERE scope_id = s
                        UNION ALL
                        SELECT project_id, 'claimed_to_in_pr', claimed_at, in_pr_at
                          FROM task_flow WHERE scope_id = s
                        UNION ALL
                        SELECT project_id, 'in_pr_to_merged', in_pr_at, merged_at
                          FROM task_flow WHERE scope_id = s
                        UNION ALL
                        SELECT project_id, 'merged_to_released', merged_at, released_at
                          FROM task_flow WHERE scope_id = s) spans
                 WHERE end_at IS NOT NULL AND start_at IS NOT NULL AND end_at >= start_at) x
         GROUP BY x.bucket, x.project_id, x.stage;
        INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at)
        VALUES (s, 'task_flow', 1,
                (SELECT MAX(t.updated_at) FROM tasks t WHERE t.scope_id = s), now());
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
