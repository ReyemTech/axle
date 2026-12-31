-- 202612231900_engine_sends_effects_queue matched manual sends by `rule='manual'`, but they
-- carry `manual@<body digest>` since v0.2.10, so it queued them with 6 attempts: a repeat
-- POST with the same Idempotency-Key ran a failed action again. Cap them at one attempt, as
-- the claim does, and mark a failed one dead as that migration meant to. A leased row keeps
-- its state: its next claim gives up and the repeat reports it lost.
SET LOCAL lock_timeout = '5s';

DO $$ DECLARE s uuid; BEGIN
  FOR s IN SELECT id FROM scopes ORDER BY id LOOP
    PERFORM set_config('axl.scope_id', s::text, true);
    UPDATE effects_queue q
       SET max_attempts=1,
           state=CASE WHEN q.state='pending' AND q.attempts>=1 THEN 'dead' ELSE q.state END
      FROM engine_sends e
     WHERE q.scope_id=s AND e.scope_id=q.scope_id AND q.kind='engine_send'
       AND e.send_key=q.effect_key AND e.rule LIKE 'manual@%' AND q.max_attempts<>1;
  END LOOP;
  PERFORM set_config('axl.scope_id', '', true);
END $$;
