-- Config binding state remains the compatibility and payload mirror; retries and leases
-- are scheduled by the shared effects queue.
INSERT OR IGNORE INTO effects_queue
    (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,
     lease_until,created_at,updated_at)
SELECT scope_id,
       lower(hex(randomblob(4))) || '-' || lower(hex(randomblob(2))) || '-' ||
       lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(2))) || '-' ||
       lower(hex(randomblob(6))),
       'config_sync','binding','config_binding',
       CASE WHEN sync_lease IS NOT NULL THEN 'leased'
            WHEN pending_commit IS NOT NULL THEN 'pending' ELSE 'done' END,
       0,10,COALESCE(updated_at,created_at),sync_lease_until,created_at,updated_at
FROM config_bindings;
