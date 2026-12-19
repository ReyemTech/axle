-- `session_handoffs.origin`: a handoff the agent started itself, without Axle asking.
-- `user` (its user asked in the session) or `context` (its context was full); NULL for one
-- Axle or the owner's Hand off button asked for. Trigger and requested_by stay `human`.
ALTER TABLE session_handoffs ADD COLUMN origin TEXT;
