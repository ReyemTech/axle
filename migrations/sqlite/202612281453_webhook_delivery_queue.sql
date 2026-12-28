-- The forge webhook's work queue (axl-d150e2e1), SQLite flavour. Kept in step with
-- migrations/postgres/202612281453_webhook_delivery_queue.sql.
--
-- A delivery's claim row in `forge_webhook_deliveries` is its queue item: the request stores
-- the verified raw body with the event and the hook that verified it (NULL: the App's secret)
-- and answers at once; the `webhook-deliveries` job claims it under a lease
-- (`lease_until`), counts `attempts` and keeps the `last_error`. A queued row is
-- `state = 'processing' AND body IS NOT NULL`; done rows drop their body. Additive only.

ALTER TABLE forge_webhook_deliveries ADD COLUMN event TEXT;
ALTER TABLE forge_webhook_deliveries ADD COLUMN body BLOB;
ALTER TABLE forge_webhook_deliveries ADD COLUMN hook_project TEXT;
ALTER TABLE forge_webhook_deliveries ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
ALTER TABLE forge_webhook_deliveries ADD COLUMN lease_until TEXT;
ALTER TABLE forge_webhook_deliveries ADD COLUMN last_error TEXT;

CREATE INDEX forge_webhook_deliveries_queued ON forge_webhook_deliveries (scope_id, received_at)
    WHERE state = 'processing';
