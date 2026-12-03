CREATE TABLE pending_pr_merges (
    task_id  uuid PRIMARY KEY,
    pr_url   text NOT NULL,
    uuid     text NOT NULL,
    head_sha text NOT NULL,
    method   text NOT NULL CHECK (method IN ('merge', 'squash', 'rebase')),
    FOREIGN KEY (task_id, pr_url) REFERENCES task_prs(task_id, url) ON DELETE CASCADE
);
