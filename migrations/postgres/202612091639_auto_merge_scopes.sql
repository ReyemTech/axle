-- Auto-merge, step 2: branch updates, GitHub's auto-merge, the pause button and the receipts
-- (docs/superpowers/specs/2026-12-09-auto-merge-proven-reviews-design.md).
--
-- `auto_merge_paused`: the owner paused auto-merge for this PR on the task page.
-- `auto_merge_update_head`: the head Axle asked GitHub to update (once per head);
-- `auto_merge_update_error`: why that update did not happen (a conflict, a refusal).
-- `auto_merge_native_head`: the head Axle turned GitHub's auto-merge on for (once per head);
-- `auto_merge_native_error`: why GitHub did not turn it on (Axle then merges itself).
-- `auto_merge_denied_head` / `auto_merge_denied`: the head on which GitHub refused Axle's
-- merge token (403, branch protection), and why; Axle stops trying that head.
-- `auto_merge_receipts`: the review proofs the gate counted for the head at its last check
-- (a JSON list; NULL: not checked).

ALTER TABLE task_prs ADD COLUMN auto_merge_paused boolean NOT NULL DEFAULT false;
ALTER TABLE task_prs ADD COLUMN auto_merge_update_head text;
ALTER TABLE task_prs ADD COLUMN auto_merge_update_error text;
ALTER TABLE task_prs ADD COLUMN auto_merge_native_head text;
ALTER TABLE task_prs ADD COLUMN auto_merge_native_error text;
ALTER TABLE task_prs ADD COLUMN auto_merge_denied_head text;
ALTER TABLE task_prs ADD COLUMN auto_merge_denied text;
ALTER TABLE task_prs ADD COLUMN auto_merge_receipts text;
