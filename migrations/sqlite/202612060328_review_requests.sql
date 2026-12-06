-- Axle requests Codex review rounds itself (docs/delivery.md, "Review rounds"), SQLite
-- flavour. Kept in step with migrations/postgres/202612060328_review_requests.sql.
--
-- `codex_commits`: the commits Codex reviewed on the PR, space-separated, lowercase (a
-- receipt may name a prefix). `review_rounds` is now these plus a pending request.
-- `review_requested_head`: the head Axle posted `@codex review` for (claimed before posting,
-- so a lost race posts nothing). `review_wanted_head`: the head that needed a round while no
-- write token was configured (one note and wake per head). `review_cap_reached`: a round
-- was due at `review.max_rounds`, so the PR never auto-completes; `review_cap_noted`: the
-- "review cap reached" comment was posted on the PR. `review_diff_head`/`review_diff_hash`: the hash
-- of the changed files' patches (hunk headers stripped) at the last reviewed head, or at a
-- head the review was carried forward to after a rebase-only push.

ALTER TABLE task_prs ADD COLUMN codex_commits TEXT NOT NULL DEFAULT '';
ALTER TABLE task_prs ADD COLUMN review_requested_head TEXT;
ALTER TABLE task_prs ADD COLUMN review_wanted_head TEXT;
ALTER TABLE task_prs ADD COLUMN review_cap_reached INTEGER NOT NULL DEFAULT 0
    CHECK (review_cap_reached IN (0, 1));
ALTER TABLE task_prs ADD COLUMN review_cap_noted INTEGER NOT NULL DEFAULT 0
    CHECK (review_cap_noted IN (0, 1));
ALTER TABLE task_prs ADD COLUMN review_diff_head TEXT;
ALTER TABLE task_prs ADD COLUMN review_diff_hash TEXT;
