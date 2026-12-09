-- Poller observations stay separate from the task timeline and its activity signals.
SET LOCAL lock_timeout = '5s';

CREATE TABLE process_observations (
    id          uuid PRIMARY KEY,
    scope_id    uuid NOT NULL DEFAULT axl_current_scope(),
    task_id     uuid NOT NULL,
    repo        text NOT NULL,
    pr_number   bigint NOT NULL CHECK (pr_number > 0),
    head_sha    text NOT NULL,
    observed_at timestamptz NOT NULL,
    kind        text NOT NULL CHECK (kind IN ('ci', 'review')),
    ci_state    text,
    item_count  bigint NOT NULL CHECK (item_count >= 0),
    check_names jsonb,
    FOREIGN KEY (scope_id, task_id) REFERENCES tasks(scope_id, id),
    CHECK (
        (kind = 'ci' AND ci_state IS NOT NULL AND ci_state IN ('none', 'pending', 'failing', 'passing')
         AND check_names IS NOT NULL AND jsonb_typeof(check_names) = 'array'
         AND item_count = jsonb_array_length(check_names) AND (ci_state = 'failing' OR item_count = 0))
        OR (kind = 'review' AND ci_state IS NULL AND check_names IS NULL AND item_count > 0)
    )
);
CREATE INDEX process_observations_window ON process_observations (scope_id, kind, observed_at);
CREATE INDEX process_observations_head ON process_observations
    (scope_id, kind, repo, pr_number, head_sha, observed_at, id);

ALTER TABLE process_observations ENABLE ROW LEVEL SECURITY;
ALTER TABLE process_observations FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON process_observations
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
