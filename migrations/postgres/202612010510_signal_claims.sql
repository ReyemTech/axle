-- Delivery signals: recoverable delivery-id claims, Postgres flavour. Kept in step with
-- migrations/sqlite/202612010510_signal_claims.sql.
--
-- A report with an X-Axl-Delivery id logs its signal row first, to claim the id, and applies
-- its moves after. While it applies, claim_expires_at is set (now plus a short lease); it is
-- cleared when the row is settled with its outcome. Only a settled row (NULL) makes a later
-- report with the same id a duplicate; a claim whose lease ran out (its report died, or gave
-- the claim back after an error) is taken over by the next report. Every row logged before
-- this column existed is settled.
ALTER TABLE delivery_signals ADD COLUMN claim_expires_at timestamptz;
