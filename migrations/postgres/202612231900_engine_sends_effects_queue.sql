-- Move engine send retry scheduling into the shared effects queue. Keep engine_sends as the
-- action idempotency/history ledger and mirror the active lease for compatibility.
SET LOCAL lock_timeout = '5s';

ALTER TABLE engine_sends ADD COLUMN lease_token uuid;

INSERT INTO effects_queue
    (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,
     lease_token,lease_until,last_error_class,created_at,updated_at)
SELECT scope_id,gen_random_uuid(),'engine_send',send_key,'engine_send:' || send_key,
       CASE WHEN state IN ('sent','skipped') THEN 'done'
            WHEN state='sending' THEN 'leased'
            WHEN attempts >= CASE WHEN rule='manual' THEN 1
              WHEN action_kind IN
                ('merge_pr','merge_stack','record_auto_merge','dequeue_blocked','dequeue_paused')
              THEN 9223372036854775807 ELSE 6 END THEN 'dead'
            ELSE 'pending' END,
       attempts,
       CASE WHEN rule='manual' THEN 1
         WHEN action_kind IN
           ('merge_pr','merge_stack','record_auto_merge','dequeue_blocked','dequeue_paused')
         THEN 9223372036854775807 ELSE 6 END,
       COALESCE(next_attempt_at,created_at),
       CASE WHEN state='sending' THEN gen_random_uuid() END,
       lease_until,error_class,created_at,updated_at
FROM engine_sends
ON CONFLICT (scope_id,kind,effect_key) DO NOTHING;

UPDATE engine_sends s
   SET lease_token=q.lease_token
  FROM effects_queue q
 WHERE q.scope_id=s.scope_id AND q.kind='engine_send' AND q.effect_key=s.send_key
   AND s.state='sending';
