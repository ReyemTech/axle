DO $$ DECLARE s uuid; BEGIN
  FOR s IN SELECT id FROM scopes ORDER BY id LOOP
    PERFORM set_config('axl.scope_id', s::text, true);
    INSERT INTO effects_queue
        (scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,
         lease_token,lease_until,last_error_class,created_at,updated_at)
    SELECT scope_id,id,'task_source.' || kind,effect_key,'task_source_effect:' || id,
           CASE WHEN completed_at IS NOT NULL THEN 'done'
                WHEN attempts >= 8 THEN 'dead'
                WHEN claimed_at IS NOT NULL THEN 'leased'
                ELSE 'pending' END,
           attempts,8,available_at,
           CASE WHEN claimed_at IS NOT NULL AND attempts < 8 AND completed_at IS NULL THEN id END,
           CASE WHEN attempts < 8 AND completed_at IS NULL THEN lease_until END,
           NULL,created_at,created_at
      FROM task_source_effects WHERE scope_id=s
    ON CONFLICT (scope_id,kind,effect_key) DO NOTHING;
  END LOOP;
  PERFORM set_config('axl.scope_id', '', true);
END $$;

CREATE FUNCTION mirror_task_source_effect_to_queue() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO effects_queue
        (scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at)
    VALUES
        (NEW.scope_id,NEW.id,'task_source.' || NEW.kind,NEW.effect_key,
         'task_source_effect:' || NEW.id,8,NEW.available_at,NEW.created_at,NEW.created_at)
    ON CONFLICT (scope_id,kind,effect_key) DO NOTHING;
    RETURN NEW;
END;
$$;
CREATE TRIGGER task_source_effects_queue_insert
AFTER INSERT ON task_source_effects
FOR EACH ROW EXECUTE FUNCTION mirror_task_source_effect_to_queue();
