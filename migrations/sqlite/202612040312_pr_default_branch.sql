-- The repository's default branch, as GitHub reported it with each PR: a PR merged into it
-- (directly, or through its stack parents) is never a stall.

ALTER TABLE task_prs ADD COLUMN default_branch TEXT;
