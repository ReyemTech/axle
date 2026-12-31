-- Whether the engine says the PR's next review round counts toward `review.max_rounds`
-- (not after a clean round, findings below the cutoff, or findings all rejected). NULL:
-- not recorded yet; readers fall back to the clean-commit rule.
ALTER TABLE task_prs ADD COLUMN review_next_counted INTEGER
    CHECK (review_next_counted IS NULL OR review_next_counted IN (0, 1));
