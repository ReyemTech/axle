-- Config binding state remains the compatibility and payload mirror; retries and leases
-- are scheduled by the shared effects queue.
SET LOCAL lock_timeout = '5s';

DO $$ DECLARE s uuid; BEGIN
  FOR s IN SELECT id FROM scopes ORDER BY id LOOP
    PERFORM set_config('axl.scope_id', s::text, true);
    INSERT INTO effects_queue
        (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,
         lease_until,created_at,updated_at)
    SELECT scope_id,gen_random_uuid(),'config_sync','binding','config_binding',
       CASE WHEN sync_lease IS NOT NULL THEN 'leased'
            WHEN pending_commit IS NOT NULL THEN 'pending' ELSE 'done' END,
       0,10,COALESCE(updated_at,created_at),sync_lease_until,created_at,updated_at
      FROM config_bindings WHERE scope_id=s
    ON CONFLICT (scope_id,kind,effect_key) DO NOTHING;
  END LOOP;
  PERFORM set_config('axl.scope_id', '', true);
END $$;
