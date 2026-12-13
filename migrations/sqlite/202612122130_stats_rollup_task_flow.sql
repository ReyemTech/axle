-- The task-flow rollup behind the process metrics' stage durations (see
-- `store::process_metrics::flow`). Kept in step with
-- migrations/postgres/202612122130_stats_rollup_task_flow.sql.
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
-- The backfill computes both exactly as the store's full rebuild does.

CREATE TABLE task_flow (
    scope_id     TEXT NOT NULL DEFAULT '',
    task_id      TEXT NOT NULL,
    project_id   TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    claimed_at   TEXT,
    in_pr_at     TEXT,
    merged_at    TEXT,
    released_at  TEXT,
    done_at      TEXT,
    PRIMARY KEY (scope_id, task_id)
);
CREATE INDEX task_flow_done ON task_flow (scope_id, done_at);
CREATE INDEX task_flow_claimed ON task_flow (scope_id, claimed_at);
CREATE INDEX task_flow_in_pr ON task_flow (scope_id, in_pr_at);
CREATE INDEX task_flow_merged ON task_flow (scope_id, merged_at);
CREATE INDEX task_flow_released ON task_flow (scope_id, released_at);

CREATE TRIGGER task_flow_scope_required BEFORE INSERT ON task_flow WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_flow_scope_fixed BEFORE UPDATE OF scope_id ON task_flow WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

CREATE TABLE task_flow_rollup (
    scope_id          TEXT NOT NULL DEFAULT '',
    cell_key          TEXT NOT NULL,
    bucket            TEXT NOT NULL,
    project_id        TEXT NOT NULL,
    stage             TEXT NOT NULL,
    completed_n       INTEGER NOT NULL DEFAULT 0,
    completed_micros  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (scope_id, cell_key)
);
CREATE INDEX task_flow_rollup_bucket ON task_flow_rollup (scope_id, bucket);

CREATE TRIGGER task_flow_rollup_scope_required BEFORE INSERT ON task_flow_rollup WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_flow_rollup_scope_fixed BEFORE UPDATE OF scope_id ON task_flow_rollup WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

-- No index for the reconcile's "changed since" scan of tasks and task_stages: it runs every
-- 10 minutes, and on SQLite (no planner statistics) a `(scope_id, reached_at)` index on
-- task_stages displaces the per-task key in the stage joins and makes them quadratic.

INSERT INTO task_flow (scope_id, task_id, project_id, created_at, claimed_at, in_pr_at,
                       merged_at, released_at, done_at)
SELECT t.scope_id, t.id, t.project_id, t.created_at, c.claimed_at, s.in_pr_at, s.merged_at,
       s.released_at, t.done_at
  FROM tasks t
  LEFT JOIN (SELECT scope_id, task_id, MIN(created_at) AS claimed_at FROM task_events
              WHERE kind = 'claimed' GROUP BY scope_id, task_id) c
    ON c.scope_id = t.scope_id AND c.task_id = t.id
  LEFT JOIN (SELECT scope_id, task_id,
                    MAX(CASE WHEN stage = 'in_pr' THEN reached_at END) AS in_pr_at,
                    MAX(CASE WHEN stage = 'merged' THEN reached_at END) AS merged_at,
                    MAX(CASE WHEN stage = 'released' THEN reached_at END) AS released_at
               FROM task_stages WHERE NOT implied GROUP BY scope_id, task_id) s
    ON s.scope_id = t.scope_id AND s.task_id = t.id;

INSERT INTO task_flow_rollup (scope_id, cell_key, bucket, project_id, stage, completed_n,
                              completed_micros)
SELECT x.scope_id, x.bucket || '|' || x.project_id || '|' || x.stage, x.bucket, x.project_id,
       x.stage, COUNT(*),
       SUM((unixepoch(substr(x.end_at, 1, 19)) - unixepoch(substr(x.start_at, 1, 19))) * 1000000
           + CAST(substr(x.end_at, 21, 6) AS INTEGER) - CAST(substr(x.start_at, 21, 6) AS INTEGER))
  FROM (SELECT scope_id, project_id, stage, start_at, end_at, substr(end_at, 1, 13) AS bucket
          FROM (SELECT scope_id, project_id, 'cycle_time' AS stage, created_at AS start_at,
                       done_at AS end_at FROM task_flow
                UNION ALL
                SELECT scope_id, project_id, 'open_to_claimed', created_at, claimed_at
                  FROM task_flow
                UNION ALL
                SELECT scope_id, project_id, 'claimed_to_in_pr', claimed_at, in_pr_at
                  FROM task_flow
                UNION ALL
                SELECT scope_id, project_id, 'in_pr_to_merged', in_pr_at, merged_at
                  FROM task_flow
                UNION ALL
                SELECT scope_id, project_id, 'merged_to_released', merged_at, released_at
                  FROM task_flow)
         WHERE end_at IS NOT NULL AND start_at IS NOT NULL AND end_at >= start_at) x
 GROUP BY x.scope_id, x.bucket, x.project_id, x.stage;

INSERT INTO rollup_state (scope_id, domain, version, cursor, rebuilt_at)
SELECT s.id, 'task_flow', 1,
       (SELECT MAX(t.updated_at) FROM tasks t WHERE t.scope_id = s.id),
       strftime('%Y-%m-%dT%H:%M:%f000Z', 'now')
  FROM scopes s;
