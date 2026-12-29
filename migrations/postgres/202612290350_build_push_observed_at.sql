-- The last actual push, normalized to server time. Legacy agent clocks cannot be backfilled.
ALTER TABLE tasks ADD COLUMN build_push_observed_at TIMESTAMPTZ;
