-- The GitHub delivery source (docs/superpowers/plans/2026-11-28-delivery-status-github.md),
-- SQLite flavour. Kept in step with migrations/postgres/0013_delivery_github.sql.
--
-- A linked PR also records whether it can merge and where its reviews stand, for the task
-- page's status line, and how far its reviews and review comments have been posted into the
-- task's thread (the newest GitHub id of each already posted; ids only grow). A relink
-- deletes and re-inserts the row, so the new PR starts from zero.

ALTER TABLE task_prs ADD COLUMN mergeable TEXT;
ALTER TABLE task_prs ADD COLUMN review_state TEXT NOT NULL DEFAULT 'none'
    CHECK (review_state IN ('none', 'commented', 'approved', 'changes_requested'));
ALTER TABLE task_prs ADD COLUMN review_comment_cursor INTEGER NOT NULL DEFAULT 0;
ALTER TABLE task_prs ADD COLUMN review_cursor INTEGER NOT NULL DEFAULT 0;
