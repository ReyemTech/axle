-- The readable name of the machine account (`AXL_ACCOUNT`, validated `[a-z0-9_-]{1,32}`)
-- a reading came from; NULL for the harness's normal login. On sessions it is the session's
-- latest reading's account, kept as long as the session (Usage groups by it); on
-- account_limits the newest reading's, for Autonomy's chips. No backfill.
ALTER TABLE sessions ADD COLUMN account_name TEXT;
ALTER TABLE account_limits ADD COLUMN account_name TEXT;
