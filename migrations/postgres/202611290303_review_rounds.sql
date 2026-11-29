-- Review rounds and findings (settings step 3: review.max_rounds, review.blocking_severity),
-- Postgres flavour. Kept in step with migrations/sqlite/202611290303_review_rounds.sql.
--
-- A linked PR counts its review rounds: the `@codex review` comments on its conversation,
-- recounted from every read (the count never goes down). A relink deletes and re-inserts the
-- row, so the new PR starts from zero.
--
-- `review_findings` holds the review comments that carry a P0-P3 severity badge, by the PR
-- they were left on (`repo`, `number`), so a relinked task shows only its current PR's.

ALTER TABLE task_prs ADD COLUMN review_rounds bigint NOT NULL DEFAULT 0;

CREATE TABLE review_findings (
    task_id    uuid NOT NULL REFERENCES tasks(id),
    repo       text NOT NULL,
    number     bigint NOT NULL,
    comment_id bigint NOT NULL,
    severity   text NOT NULL CHECK (severity IN ('P0', 'P1', 'P2', 'P3')),
    state      text NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'answered', 'outdated')),
    author     text NOT NULL,
    title      text NOT NULL,
    path       text,
    line       bigint,
    url        text,
    created_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (task_id, comment_id)
);
CREATE INDEX review_findings_pr ON review_findings (task_id, repo, number);
