-- Pending wakes remain domain-owned; the shared queue owns their retry lease.
ALTER TABLE pending_wakes ADD COLUMN effect_id uuid;
CREATE UNIQUE INDEX pending_wakes_effect_id ON pending_wakes(scope_id, effect_id) WHERE effect_id IS NOT NULL;

-- The domain row is authoritative. The stable key coalesces all pending generations for
-- one session/task (or its inbox) into a single shared scheduling row.
DO $$ DECLARE s uuid; BEGIN
  FOR s IN SELECT id FROM scopes ORDER BY id LOOP
    PERFORM set_config('axl.scope_id', s::text, true);
    INSERT INTO effects_queue
        (scope_id, id, kind, effect_key, payload_ref, max_attempts, next_attempt_at, created_at, updated_at)
    SELECT p.scope_id,
           gen_random_uuid(),
           'pending_wake',
           'session:' || p.session_id::text || ':task:' || COALESCE(p.task_id::text, 'inbox'),
           'pending_wakes:' || p.session_id::text || ':' || COALESCE(p.task_id::text, 'inbox'),
           8, p.at, p.at, p.at
      FROM pending_wakes p WHERE p.scope_id=s
    ON CONFLICT (scope_id, kind, effect_key) DO NOTHING;

    UPDATE pending_wakes p
       SET effect_id = q.id
      FROM effects_queue q
     WHERE p.scope_id=s AND p.effect_id IS NULL
       AND q.scope_id = p.scope_id
       AND q.kind = 'pending_wake'
       AND q.effect_key = 'session:' || p.session_id::text || ':task:' || COALESCE(p.task_id::text, 'inbox');
  END LOOP;
  PERFORM set_config('axl.scope_id', '', true);
END $$;
