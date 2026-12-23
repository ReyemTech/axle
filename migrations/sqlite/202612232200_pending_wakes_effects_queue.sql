-- Pending wakes remain domain-owned; the shared queue owns their retry lease.
ALTER TABLE pending_wakes ADD COLUMN effect_id TEXT;
CREATE UNIQUE INDEX pending_wakes_effect_id ON pending_wakes(scope_id, effect_id) WHERE effect_id IS NOT NULL;

-- The domain row is authoritative. The stable key coalesces all pending generations for
-- one session/task (or its inbox) into a single shared scheduling row.
INSERT OR IGNORE INTO effects_queue
    (scope_id, id, kind, effect_key, payload_ref, max_attempts, next_attempt_at, created_at, updated_at)
SELECT p.scope_id,
       lower(hex(randomblob(4))) || '-' || lower(hex(randomblob(2))) || '-' ||
       lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(2))) || '-' ||
       lower(hex(randomblob(6))),
       'pending_wake',
       'session:' || p.session_id || ':task:' || COALESCE(p.task_id, 'inbox'),
       'pending_wakes:' || p.session_id || ':' || COALESCE(p.task_id, 'inbox'),
       8, p.at, p.at, p.at
  FROM pending_wakes p;

UPDATE pending_wakes
   SET effect_id = (SELECT q.id FROM effects_queue q
                     WHERE q.scope_id = pending_wakes.scope_id
                       AND q.kind = 'pending_wake'
                       AND q.effect_key = 'session:' || pending_wakes.session_id || ':task:' || COALESCE(pending_wakes.task_id, 'inbox'))
 WHERE effect_id IS NULL;

