-- Move engine send retry scheduling into the shared effects queue. Keep engine_sends as the
-- action idempotency/history ledger and mirror the active lease for compatibility.
ALTER TABLE engine_sends ADD COLUMN lease_token TEXT;

INSERT OR IGNORE INTO effects_queue
    (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,
     lease_token,lease_until,last_error_class,created_at,updated_at)
SELECT scope_id,
       lower(hex(randomblob(4))) || '-' || lower(hex(randomblob(2))) || '-' ||
       lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(2))) || '-' ||
       lower(hex(randomblob(6))),
       'engine_send',send_key,'engine_send:' || send_key,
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
       CASE WHEN state='sending' THEN lower(hex(randomblob(4))) || '-' ||
         lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(2))) || '-' ||
         lower(hex(randomblob(2))) || '-' || lower(hex(randomblob(6))) END,
       lease_until,error_class,created_at,updated_at
FROM engine_sends;

UPDATE engine_sends
   SET lease_token=(SELECT q.lease_token FROM effects_queue q
                     WHERE q.scope_id=engine_sends.scope_id AND q.kind='engine_send'
                       AND q.effect_key=engine_sends.send_key)
 WHERE state='sending';
