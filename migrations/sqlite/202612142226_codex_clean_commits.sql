-- The commits a clean Codex round was on (a round whose summary reported no findings), so
-- the board's Ready badge accepts a summary-only round as the head's review only when it
-- was clean, as the engine's clean check does. Kept in step with
-- migrations/postgres/202612142226_codex_clean_commits.sql.
--
-- `codex_clean_commits`: space-separated, lowercase, a subset of `codex_commits` (a receipt
-- may name a prefix). Existing rows start empty and fill on the next review read.
ALTER TABLE task_prs ADD COLUMN codex_clean_commits TEXT NOT NULL DEFAULT '';
