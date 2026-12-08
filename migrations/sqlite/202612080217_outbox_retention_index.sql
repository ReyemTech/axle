-- The hourly retention sweep deletes one scope's old outbox rows in batches. Keep each
-- batch on an index range rather than scanning the complete event history.
CREATE INDEX outbox_scope_created ON outbox (scope_id, created_at);
