ALTER TABLE standing_jobs ADD COLUMN close_issue_on_cancel INTEGER NOT NULL DEFAULT 0 CHECK (close_issue_on_cancel IN (0, 1));
