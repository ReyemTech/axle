-- Auto-merge gated on proven review rounds
-- (docs/superpowers/specs/2026-12-09-auto-merge-proven-reviews-design.md).
--
-- `review_diff_heads`: every head known to share `review_diff_hash` (space-separated,
-- lowercase), so a review on any of them carries over to `review_diff_head`.
-- `auto_merge_head`: the head the poller tried to auto-merge (one attempt per head).
-- `auto_merge_blockers`: why the poller did not auto-merge the PR at its last check (a JSON
-- list of sentences; NULL: not checked, or auto-merge is off).

ALTER TABLE task_prs ADD COLUMN review_diff_heads TEXT NOT NULL DEFAULT '';
ALTER TABLE task_prs ADD COLUMN auto_merge_head TEXT;
ALTER TABLE task_prs ADD COLUMN auto_merge_blockers TEXT;
