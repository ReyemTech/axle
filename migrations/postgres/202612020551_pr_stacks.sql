-- PR stacks: a task holds several PRs (`task_prs` keyed on (task_id, url)), the stack
-- columns, and open PRs with no task (`untracked_prs`).

ALTER TABLE task_prs DROP CONSTRAINT task_prs_pkey;
ALTER TABLE task_prs ADD PRIMARY KEY (task_id, url);
CREATE INDEX task_prs_task ON task_prs (task_id);

ALTER TABLE task_prs DROP CONSTRAINT task_prs_linked_by_check;
ALTER TABLE task_prs ADD CONSTRAINT task_prs_linked_by_check
    CHECK (linked_by IN ('agent', 'human', 'branch_match', 'title_match', 'complete_links',
                         'adopted'));

ALTER TABLE task_prs ADD COLUMN linked_at timestamptz;
UPDATE task_prs p SET linked_at = COALESCE(p.checked_at, t.updated_at)
    FROM tasks t WHERE t.id = p.task_id;
ALTER TABLE task_prs ALTER COLUMN linked_at SET NOT NULL;
ALTER TABLE task_prs ADD COLUMN stacked_on_task uuid REFERENCES tasks(id);
ALTER TABLE task_prs ADD COLUMN stacked_on_number bigint;
ALTER TABLE task_prs ADD COLUMN restack_sha text;

CREATE TABLE untracked_prs (
    project_id    uuid NOT NULL REFERENCES projects(id),
    repo          text NOT NULL,
    number        bigint NOT NULL,
    url           text NOT NULL,
    title         text NOT NULL,
    author        text NOT NULL,
    is_bot        boolean NOT NULL DEFAULT false,
    head_ref      text NOT NULL,
    base_ref      text NOT NULL,
    head_sha      text NOT NULL,
    trouble       jsonb NOT NULL DEFAULT '[]',  -- "ci_failing", "conflict", "findings"
    first_seen_at timestamptz NOT NULL,
    last_seen_at  timestamptz NOT NULL,
    dismissed_at  timestamptz,                  -- hidden by the human, until the head moves
    adopted_task  uuid REFERENCES tasks(id),    -- set when a task was created for it
    PRIMARY KEY (repo, number)
);
CREATE INDEX untracked_prs_project ON untracked_prs (project_id);
