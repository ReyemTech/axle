-- PR stacks: a task holds several PRs (`task_prs` keyed on (task_id, url)), the stack
-- columns, and open PRs with no task (`untracked_prs`).
-- Nothing references `task_prs`, so the rebuild runs inside the migration's transaction.

CREATE TABLE task_prs_new (
    task_id               TEXT NOT NULL REFERENCES tasks(id),
    project_id            TEXT NOT NULL REFERENCES projects(id),
    repo                  TEXT NOT NULL,
    number                INTEGER,
    url                   TEXT NOT NULL,
    linked_by             TEXT NOT NULL
                          CHECK (linked_by IN ('agent', 'human', 'branch_match', 'title_match',
                                               'complete_links', 'adopted')),
    head_ref              TEXT,
    base_ref              TEXT,
    head_sha              TEXT,
    title                 TEXT,
    state                 TEXT NOT NULL DEFAULT 'open'
                          CHECK (state IN ('open', 'closed', 'merged')),
    merged_at             TEXT,
    merge_commit_sha      TEXT,
    ci_state              TEXT NOT NULL DEFAULT 'none'
                          CHECK (ci_state IN ('none', 'pending', 'passing', 'failing')),
    ci_failing            TEXT NOT NULL DEFAULT '[]',
    checked_at            TEXT,
    mergeable             TEXT,
    review_state          TEXT NOT NULL DEFAULT 'none'
                          CHECK (review_state IN ('none', 'commented', 'approved',
                                                  'changes_requested')),
    review_comment_cursor INTEGER NOT NULL DEFAULT 0,
    review_cursor         INTEGER NOT NULL DEFAULT 0,
    review_rounds         INTEGER NOT NULL DEFAULT 0,
    linked_at             TEXT NOT NULL,
    stacked_on_task       TEXT REFERENCES tasks(id),
    stacked_on_number     INTEGER,
    restack_sha           TEXT,
    PRIMARY KEY (task_id, url)
);

INSERT INTO task_prs_new (
    task_id, project_id, repo, number, url, linked_by, head_ref, base_ref, head_sha, title,
    state, merged_at, merge_commit_sha, ci_state, ci_failing, checked_at, mergeable,
    review_state, review_comment_cursor, review_cursor, review_rounds, linked_at
)
SELECT p.task_id, p.project_id, p.repo, p.number, p.url, p.linked_by, p.head_ref, p.base_ref,
       p.head_sha, p.title, p.state, p.merged_at, p.merge_commit_sha, p.ci_state, p.ci_failing,
       p.checked_at, p.mergeable, p.review_state, p.review_comment_cursor, p.review_cursor,
       p.review_rounds, COALESCE(p.checked_at, t.updated_at)
FROM task_prs p JOIN tasks t ON t.id = p.task_id;

DROP TABLE task_prs;
ALTER TABLE task_prs_new RENAME TO task_prs;
CREATE UNIQUE INDEX task_prs_repo_number ON task_prs (repo, number);
CREATE UNIQUE INDEX task_prs_url ON task_prs (url);
CREATE INDEX task_prs_project ON task_prs (project_id);
CREATE INDEX task_prs_task ON task_prs (task_id);

CREATE TABLE untracked_prs (
    project_id    TEXT NOT NULL REFERENCES projects(id),
    repo          TEXT NOT NULL,
    number        INTEGER NOT NULL,
    url           TEXT NOT NULL,
    title         TEXT NOT NULL,
    author        TEXT NOT NULL,
    is_bot        INTEGER NOT NULL DEFAULT 0 CHECK (is_bot IN (0, 1)),
    head_ref      TEXT NOT NULL,
    base_ref      TEXT NOT NULL,
    head_sha      TEXT NOT NULL,
    trouble       TEXT NOT NULL DEFAULT '[]',   -- JSON: "ci_failing", "conflict", "findings"
    first_seen_at TEXT NOT NULL,
    last_seen_at  TEXT NOT NULL,
    dismissed_at  TEXT,                         -- hidden by the human, until the head moves
    adopted_task  TEXT REFERENCES tasks(id),    -- set when a task was created for it
    PRIMARY KEY (repo, number)
);
CREATE INDEX untracked_prs_project ON untracked_prs (project_id);
