-- Owner question settlement (docs/superpowers/specs/2026-12-20-owner-question-settlement.md).
-- Kept in step with migrations/postgres/202701010349_message_settled_note.sql.
--
-- Why the human's copy of an agent's question was archived without the human answering it:
-- the agent's own answer (`send_message settles`) or "Settled by plan version N". NULL for
-- every other archive. Additive: an older axl never reads or writes it.
ALTER TABLE message_recipients ADD COLUMN settled_note TEXT;
