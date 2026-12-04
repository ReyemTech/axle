-- Needs you: when an agent-side problem on a PR started, so its card can wait a grace period
-- (`needs_you.escalate_after_hours`) and say how long it has really waited. Kept in step
-- with migrations/sqlite/202612040345_needs_you_since.sql.
--
-- `ci_failing_since`: when CI went red; kept while it stays red (new pushes included),
-- cleared once it passes. `closed_at`: when Axle first saw the PR leave `open`, merged
-- (GitHub's `merged_at`) or not.
ALTER TABLE task_prs ADD COLUMN ci_failing_since timestamptz;
ALTER TABLE task_prs ADD COLUMN closed_at timestamptz;

-- Problems that exist now start now: they wait one grace period, like a new one.
UPDATE task_prs SET ci_failing_since = now() WHERE ci_state = 'failing';
UPDATE task_prs SET closed_at = now() WHERE state <> 'open';
