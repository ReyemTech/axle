-- Event sink cursors and approvals remain domain data; the shared effects queue owns retry,
-- lease and dead-letter state for each project/registry/name sink.
INSERT OR IGNORE INTO effects_queue
    (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,
     lease_token,lease_until,last_error_class,created_at,updated_at)
SELECT e.scope_id,
       lower(hex(randomblob(4))) || '-' || lower(hex(randomblob(2))) || '-' ||
       lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(2))) || '-' ||
       lower(hex(randomblob(6))),
       'event_sink',e.project_id || ':' || e.registry_id || ':' || e.name,
       'event_sink:' || e.project_id || ':' || e.registry_id || ':' || e.name,
       CASE WHEN e.failures>=10 THEN 'dead'
            WHEN EXISTS (SELECT 1 FROM extension_approvals a WHERE a.scope_id=e.scope_id
                          AND a.project_id=e.project_id AND a.registry_id=e.registry_id
                          AND a.name=e.name AND a.state='stopped')
             AND NOT EXISTS (SELECT 1 FROM extension_approvals a WHERE a.scope_id=e.scope_id
                              AND a.project_id=e.project_id AND a.registry_id=e.registry_id
                              AND a.name=e.name AND a.state='enabled') THEN 'dead'
            WHEN e.lease_holder IS NOT NULL THEN 'leased'
            ELSE 'pending' END,
       CASE WHEN e.failures>=10 OR (EXISTS (SELECT 1 FROM extension_approvals a
                       WHERE a.scope_id=e.scope_id AND a.project_id=e.project_id
                         AND a.registry_id=e.registry_id AND a.name=e.name AND a.state='stopped')
                    AND NOT EXISTS (SELECT 1 FROM extension_approvals a
                       WHERE a.scope_id=e.scope_id AND a.project_id=e.project_id
                         AND a.registry_id=e.registry_id AND a.name=e.name AND a.state='enabled'))
            THEN 10 ELSE e.failures END,
       10,COALESCE(e.next_attempt_at,e.created_at),
       CASE WHEN e.lease_holder IS NOT NULL THEN lower(hex(randomblob(4))) || '-' ||
         lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(2))) || '-' ||
         lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(6))) END,
       e.lease_until,e.last_error,e.created_at,e.updated_at
FROM event_sinks e;
