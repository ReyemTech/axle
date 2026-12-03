CREATE TABLE pending_pr_merges (
    task_id  TEXT PRIMARY KEY NOT NULL,
    pr_url   TEXT NOT NULL,
    uuid     TEXT NOT NULL,
    head_sha TEXT NOT NULL,
    method   TEXT NOT NULL CHECK (method IN ('merge', 'squash', 'rebase')),
    FOREIGN KEY (task_id, pr_url) REFERENCES task_prs(task_id, url) ON DELETE CASCADE
);
