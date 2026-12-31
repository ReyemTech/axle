-- 202612231900_engine_sends_effects_queue matched manual sends by `rule='manual'`, but they
-- carry `manual@<body digest>` since v0.2.10, so it queued them with 6 attempts: a repeat
-- POST with the same Idempotency-Key ran a failed action again. Cap them at one attempt, as
-- the claim does, and mark a failed one dead as that migration meant to. A leased row keeps
-- its state: its next claim gives up and the repeat reports it lost.
UPDATE effects_queue
   SET max_attempts=1,
       state=CASE WHEN state='pending' AND attempts>=1 THEN 'dead' ELSE state END
 WHERE kind='engine_send' AND max_attempts<>1
   AND EXISTS (SELECT 1 FROM engine_sends e
                WHERE e.scope_id=effects_queue.scope_id AND e.send_key=effects_queue.effect_key
                  AND e.rule LIKE 'manual@%');
