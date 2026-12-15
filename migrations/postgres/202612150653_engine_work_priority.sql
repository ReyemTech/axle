-- Work priority and source (webhook-first step 3), Postgres flavour. Kept in step with
-- migrations/sqlite/202612150653_engine_work_priority.sql.
--
-- `engine_work.priority`: claimed highest first (manual 30, rule 20, webhook 10, reconcile
-- 0); `origin` and `origin_detail` say what queued it (a webhook's event and delivery id).
-- While a row is leased they stay the running attempt's, and `next_*` hold the highest
-- asked for since the claim: the run after it, or the retry's when higher.
-- `engine_observations` and `engine_actions` record the source of their data: the origin,
-- its detail and the read paths used (`reads`, comma-separated words such as
-- `graphql,rest`). NULL on rows written before this migration: not recorded. Columns only:
-- no row is written, so no scope is bound.

SET LOCAL lock_timeout = '5s';

ALTER TABLE engine_work ADD COLUMN priority integer NOT NULL DEFAULT 0;
ALTER TABLE engine_work ADD COLUMN origin text NOT NULL DEFAULT 'reconcile';
ALTER TABLE engine_work ADD COLUMN origin_detail text;
ALTER TABLE engine_work ADD COLUMN next_priority integer;
ALTER TABLE engine_work ADD COLUMN next_origin text;
ALTER TABLE engine_work ADD COLUMN next_origin_detail text;
CREATE INDEX engine_work_claim_priority ON engine_work (scope_id, state, priority, not_before);

ALTER TABLE engine_observations ADD COLUMN origin text;
ALTER TABLE engine_observations ADD COLUMN origin_detail text;
ALTER TABLE engine_observations ADD COLUMN reads text;

ALTER TABLE engine_actions ADD COLUMN origin text;
ALTER TABLE engine_actions ADD COLUMN origin_detail text;
ALTER TABLE engine_actions ADD COLUMN reads text;
