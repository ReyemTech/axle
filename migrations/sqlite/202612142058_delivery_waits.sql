-- Delivery waits: the episodes behind "time waiting for the owner" (see
-- `store::delivery_waits` and docs/process-metrics.md). Kept in step with
-- migrations/postgres/202612142058_delivery_waits.sql.
--
-- One row per episode of a task waiting on the owner. `kind`:
--   - `ready_to_merge`: the task's PR stack read Ready to merge (the board's badge), until
--     the owner merged it. Written by the delivery engine from each PR it projects.
--   - `plan_approval`: a plan submitted, until approved or changes requested.
--   - `blocked_on_you`: blocked waiting on the human, until unblocked or the wait changed.
-- `ended_at` is NULL while the episode is open (at most one open per task and kind).
-- `seen_at`: a ready-to-merge episode's latest Ready reading; an older reading that
-- arrives later is stale and cannot end it.
-- `outcome` says whether the episode is a sample: `answered` (the owner merged, approved,
-- asked for changes or unblocked) is; `broken` (a push or red CI ended the Ready stretch),
-- `auto_merged` (Axle merged it) and `dropped` (the PR closed, the task or plan went away)
-- are not. `repo` / `number`: the PR whose merge ended a `ready_to_merge` episode.
--
-- The backfill reads `task_events`: each `plan_submitted` answered by the next plan event,
-- and each `blocked` event waiting on the human ended by the next event that leaves the
-- block or changes its wait. A submission or block still standing opens an episode. Ready
-- stretches were never stored, so they start with the delivery engine's next observation.

CREATE TABLE delivery_waits (
    scope_id   TEXT NOT NULL DEFAULT '',
    id         TEXT NOT NULL,
    task_id    TEXT NOT NULL,
    kind       TEXT NOT NULL
               CHECK (kind IN ('ready_to_merge', 'plan_approval', 'blocked_on_you')),
    started_at TEXT NOT NULL,
    ended_at   TEXT,
    seen_at    TEXT,
    outcome    TEXT CHECK (outcome IN ('answered', 'broken', 'auto_merged', 'dropped')),
    repo       TEXT,
    number     INTEGER,
    PRIMARY KEY (scope_id, id),
    CHECK ((ended_at IS NULL) = (outcome IS NULL))
);
CREATE UNIQUE INDEX delivery_waits_open ON delivery_waits (scope_id, task_id, kind)
    WHERE ended_at IS NULL;
CREATE INDEX delivery_waits_task ON delivery_waits (scope_id, task_id, kind, started_at);
CREATE INDEX delivery_waits_ended ON delivery_waits (scope_id, kind, ended_at);

CREATE TRIGGER delivery_waits_scope_required BEFORE INSERT ON delivery_waits WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER delivery_waits_scope_fixed BEFORE UPDATE OF scope_id ON delivery_waits WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;

-- Plan approval: a submission answered by the next plan event (approved or changes
-- requested). One followed by another submission, or by the task's end, is not a sample.
INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at, ended_at, outcome)
SELECT s.scope_id, s.id, s.task_id, 'plan_approval', s.created_at, n.created_at, 'answered'
  FROM task_events s
  JOIN task_events n
    ON n.scope_id = s.scope_id
   AND n.id = (SELECT e.id FROM task_events e
                WHERE e.scope_id = s.scope_id AND e.task_id = s.task_id
                  AND e.kind IN ('plan_submitted', 'plan_approved', 'plan_changes_requested',
                                 'cancelled', 'done')
                  AND (e.created_at > s.created_at
                       OR (e.created_at = s.created_at AND e.id > s.id))
                ORDER BY e.created_at, e.id LIMIT 1)
 WHERE s.kind = 'plan_submitted'
   AND n.kind IN ('plan_approved', 'plan_changes_requested');

-- A submission still waiting.
INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at)
SELECT s.scope_id, s.id, s.task_id, 'plan_approval', s.created_at
  FROM task_events s
  JOIN tasks t ON t.scope_id = s.scope_id AND t.id = s.task_id
 WHERE s.kind = 'plan_submitted'
   AND t.plan_state = 'submitted' AND t.status NOT IN ('done', 'cancelled')
   AND NOT EXISTS (SELECT 1 FROM task_events e
                    WHERE e.scope_id = s.scope_id AND e.task_id = s.task_id
                      AND e.kind IN ('plan_submitted', 'plan_approved',
                                     'plan_changes_requested', 'cancelled', 'done')
                      AND (e.created_at > s.created_at
                           OR (e.created_at = s.created_at AND e.id > s.id)));

-- Blocked on you: a block waiting on the human, ended by the next event that leaves the
-- block or moves its wait elsewhere.
INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at, ended_at, outcome)
SELECT s.scope_id, s.id, s.task_id, 'blocked_on_you', s.created_at, n.created_at, 'answered'
  FROM task_events s
  JOIN task_events n
    ON n.scope_id = s.scope_id
   AND n.id = (SELECT e.id FROM task_events e
                WHERE e.scope_id = s.scope_id AND e.task_id = s.task_id
                  AND (e.created_at > s.created_at
                       OR (e.created_at = s.created_at AND e.id > s.id))
                  AND (e.kind IN ('unblocked', 'cancelled', 'done', 'claimed', 'released',
                                  'force_released', 'reopened', 'review',
                                  'lease_expired_takeover', 'blocked')
                       OR (e.kind = 'block_updated'
                           AND json_type(e.payload, '$.waiting_on') IS NOT NULL
                           AND json_type(e.payload, '$.waiting_on.human') IS NOT 'true'))
                ORDER BY e.created_at, e.id LIMIT 1)
 WHERE s.kind = 'blocked' AND json_type(s.payload, '$.waiting_on.human') = 'true'
   AND n.kind <> 'blocked';

-- A block on the human still standing.
INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at)
SELECT s.scope_id, s.id, s.task_id, 'blocked_on_you', s.created_at
  FROM task_events s
  JOIN tasks t ON t.scope_id = s.scope_id AND t.id = s.task_id
 WHERE s.kind = 'blocked' AND json_type(s.payload, '$.waiting_on.human') = 'true'
   AND t.status = 'blocked' AND t.waiting_kind = 'human'
   AND NOT EXISTS (SELECT 1 FROM task_events e
                    WHERE e.scope_id = s.scope_id AND e.task_id = s.task_id
                      AND (e.created_at > s.created_at
                           OR (e.created_at = s.created_at AND e.id > s.id))
                      AND (e.kind IN ('unblocked', 'cancelled', 'done', 'claimed', 'released',
                                      'force_released', 'reopened', 'review',
                                      'lease_expired_takeover', 'blocked')
                           OR (e.kind = 'block_updated'
                               AND json_type(e.payload, '$.waiting_on') IS NOT NULL
                               AND json_type(e.payload, '$.waiting_on.human')
                                   IS NOT 'true')));
