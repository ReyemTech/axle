-- Delivery waits: the episodes behind "time waiting for the owner" (see
-- `store::delivery_waits` and docs/process-metrics.md). Kept in step with
-- migrations/sqlite/202612142058_delivery_waits.sql.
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
-- Scoped: `scope_id` defaults to the bound scope, row-level security is enabled and forced
-- under the `axl_scope` policy. The backfill binds each scope in turn and reads
-- `task_events`: each `plan_submitted` answered by the next plan event, and each `blocked`
-- event waiting on the human ended by the next event that leaves the block or changes its
-- wait. A submission or block still standing opens an episode. Ready stretches were never
-- stored, so they start with the delivery engine's next observation.

SET LOCAL lock_timeout = '5s';

CREATE TABLE delivery_waits (
    scope_id   uuid NOT NULL DEFAULT axl_current_scope(),
    id         uuid NOT NULL,
    task_id    uuid NOT NULL,
    kind       text NOT NULL
               CHECK (kind IN ('ready_to_merge', 'plan_approval', 'blocked_on_you')),
    started_at timestamptz NOT NULL,
    ended_at   timestamptz,
    seen_at    timestamptz,
    outcome    text CHECK (outcome IN ('answered', 'broken', 'auto_merged', 'dropped')),
    repo       text,
    number     bigint,
    PRIMARY KEY (scope_id, id),
    CHECK ((ended_at IS NULL) = (outcome IS NULL))
);
CREATE UNIQUE INDEX delivery_waits_open ON delivery_waits (scope_id, task_id, kind)
    WHERE ended_at IS NULL;
CREATE INDEX delivery_waits_task ON delivery_waits (scope_id, task_id, kind, started_at);
CREATE INDEX delivery_waits_ended ON delivery_waits (scope_id, kind, ended_at);

ALTER TABLE delivery_waits ENABLE ROW LEVEL SECURITY;
ALTER TABLE delivery_waits FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON delivery_waits
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

DO $$
DECLARE
    sc uuid;
BEGIN
    FOR sc IN SELECT id FROM scopes ORDER BY id LOOP
        PERFORM set_config('axl.scope_id', sc::text, true);

        -- Plan approval: a submission answered by the next plan event (approved or changes
        -- requested). One followed by another submission, or by the task's end, is not a
        -- sample.
        INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at, ended_at, outcome)
        SELECT sc, s.id, s.task_id, 'plan_approval', s.created_at, n.created_at, 'answered'
          FROM task_events s
          CROSS JOIN LATERAL (
              SELECT e.kind, e.created_at FROM task_events e
               WHERE e.scope_id = sc AND e.task_id = s.task_id
                 AND e.kind IN ('plan_submitted', 'plan_approved', 'plan_changes_requested',
                                'cancelled', 'done')
                 AND (e.created_at, e.id) > (s.created_at, s.id)
               ORDER BY e.created_at, e.id LIMIT 1) n
         WHERE s.scope_id = sc AND s.kind = 'plan_submitted'
           AND n.kind IN ('plan_approved', 'plan_changes_requested');

        -- A submission still waiting.
        INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at)
        SELECT sc, s.id, s.task_id, 'plan_approval', s.created_at
          FROM task_events s
          JOIN tasks t ON t.scope_id = sc AND t.id = s.task_id
         WHERE s.scope_id = sc AND s.kind = 'plan_submitted'
           AND t.plan_state = 'submitted' AND t.status NOT IN ('done', 'cancelled')
           AND NOT EXISTS (SELECT 1 FROM task_events e
                            WHERE e.scope_id = sc AND e.task_id = s.task_id
                              AND e.kind IN ('plan_submitted', 'plan_approved',
                                             'plan_changes_requested', 'cancelled', 'done')
                              AND (e.created_at, e.id) > (s.created_at, s.id));

        -- Blocked on you: a block waiting on the human, ended by the next event that leaves
        -- the block or moves its wait elsewhere.
        INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at, ended_at, outcome)
        SELECT sc, s.id, s.task_id, 'blocked_on_you', s.created_at, n.created_at, 'answered'
          FROM task_events s
          CROSS JOIN LATERAL (
              SELECT e.kind, e.created_at FROM task_events e
               WHERE e.scope_id = sc AND e.task_id = s.task_id
                 AND (e.created_at, e.id) > (s.created_at, s.id)
                 AND (e.kind IN ('unblocked', 'cancelled', 'done', 'claimed', 'released',
                                 'force_released', 'reopened', 'review',
                                 'lease_expired_takeover', 'blocked')
                      OR (e.kind = 'block_updated'
                          AND jsonb_typeof(e.payload -> 'waiting_on') IS NOT NULL
                          AND (e.payload -> 'waiting_on' -> 'human') IS DISTINCT FROM
                              'true'::jsonb))
               ORDER BY e.created_at, e.id LIMIT 1) n
         WHERE s.scope_id = sc AND s.kind = 'blocked'
           AND (s.payload -> 'waiting_on' -> 'human') = 'true'::jsonb
           AND n.kind <> 'blocked';

        -- A block on the human still standing.
        INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at)
        SELECT sc, s.id, s.task_id, 'blocked_on_you', s.created_at
          FROM task_events s
          JOIN tasks t ON t.scope_id = sc AND t.id = s.task_id
         WHERE s.scope_id = sc AND s.kind = 'blocked'
           AND (s.payload -> 'waiting_on' -> 'human') = 'true'::jsonb
           AND t.status = 'blocked' AND t.waiting_kind = 'human'
           AND NOT EXISTS (SELECT 1 FROM task_events e
                            WHERE e.scope_id = sc AND e.task_id = s.task_id
                              AND (e.created_at, e.id) > (s.created_at, s.id)
                              AND (e.kind IN ('unblocked', 'cancelled', 'done', 'claimed',
                                              'released', 'force_released', 'reopened',
                                              'review', 'lease_expired_takeover', 'blocked')
                                   OR (e.kind = 'block_updated'
                                       AND jsonb_typeof(e.payload -> 'waiting_on') IS NOT NULL
                                       AND (e.payload -> 'waiting_on' -> 'human')
                                           IS DISTINCT FROM 'true'::jsonb)));
    END LOOP;
    PERFORM set_config('axl.scope_id', '', true);
END $$;
