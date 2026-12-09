-- Poller observations stay separate from the task timeline and its activity signals.
CREATE TABLE process_observations (
    id          TEXT PRIMARY KEY NOT NULL,
    scope_id    TEXT NOT NULL,
    task_id     TEXT NOT NULL REFERENCES tasks(id),
    repo        TEXT NOT NULL,
    pr_number   INTEGER NOT NULL CHECK (pr_number > 0),
    head_sha    TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('ci', 'review')),
    ci_state    TEXT,
    item_count  INTEGER NOT NULL CHECK (item_count >= 0),
    check_names TEXT,
    CHECK (
        (kind = 'ci' AND ci_state IS NOT NULL AND ci_state IN ('none', 'pending', 'failing', 'passing')
         AND check_names IS NOT NULL AND json_type(check_names) = 'array'
         AND item_count = json_array_length(check_names) AND (ci_state = 'failing' OR item_count = 0))
        OR (kind = 'review' AND ci_state IS NULL AND check_names IS NULL AND item_count > 0)
    )
);
CREATE INDEX process_observations_window ON process_observations (scope_id, kind, observed_at);
CREATE INDEX process_observations_head ON process_observations
    (scope_id, kind, repo, pr_number, head_sha, observed_at, id);

CREATE TRIGGER process_observations_scope_required BEFORE INSERT ON process_observations
WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;

CREATE TRIGGER process_observations_scope_fixed BEFORE UPDATE OF scope_id ON process_observations
WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id is immutable'); END;
