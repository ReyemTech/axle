-- The forge webhook's work queue (axl-d150e2e1), Postgres flavour. Kept in step with
-- migrations/sqlite/202612281453_webhook_delivery_queue.sql.
--
-- A delivery's claim row in `forge_webhook_deliveries` is its queue item: the request stores
-- the verified raw body with the event and the hook that verified it (NULL: the App's secret)
-- and answers at once; the `webhook-deliveries` job claims it under a lease
-- (`lease_until`), counts `attempts` and keeps the `last_error`. A queued row is
-- `state = 'processing' AND body IS NOT NULL`; done rows drop their body. Additive only:
-- nullable columns and one with a constant default, so no table rewrite.

SET LOCAL lock_timeout = '5s';

ALTER TABLE forge_webhook_deliveries
    ADD COLUMN event        text,
    ADD COLUMN body         bytea,
    ADD COLUMN hook_project uuid,
    ADD COLUMN attempts     integer NOT NULL DEFAULT 0,
    ADD COLUMN lease_until  timestamptz,
    ADD COLUMN last_error   text;

CREATE INDEX forge_webhook_deliveries_queued ON forge_webhook_deliveries (scope_id, received_at)
    WHERE state = 'processing';
