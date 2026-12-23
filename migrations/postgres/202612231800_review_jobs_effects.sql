INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,state,attempts,max_attempts,next_attempt_at,lease_token,lease_until,created_at,updated_at)
SELECT scope_id, id, 'review_job', id::text, 'review_job:' || id::text,
       CASE WHEN attempts>=8 THEN 'dead' WHEN state='leased' THEN 'leased' ELSE 'pending' END,
       attempts, 8, created_at,
       CASE WHEN attempts>=8 THEN NULL ELSE lease_token END,
       CASE WHEN attempts>=8 THEN NULL ELSE lease_until END, created_at, updated_at
  FROM review_jobs WHERE state IN ('queued','leased') ON CONFLICT DO NOTHING;
UPDATE review_jobs SET state='failed',lease_token=NULL,lease_until=NULL
 WHERE state IN ('queued','leased') AND attempts>=8;
CREATE FUNCTION mirror_review_job_effect() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.state='queued' THEN
    INSERT INTO effects_queue(scope_id,id,kind,effect_key,payload_ref,max_attempts,next_attempt_at,created_at,updated_at)
    VALUES (NEW.scope_id,NEW.id,'review_job',NEW.id::text,'review_job:' || NEW.id::text,8,NEW.created_at,NEW.created_at,NEW.updated_at)
    ON CONFLICT DO NOTHING;
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER review_jobs_effect_insert AFTER INSERT ON review_jobs FOR EACH ROW EXECUTE FUNCTION mirror_review_job_effect();
