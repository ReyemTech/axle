-- New-side changed line ranges for each merged PR file. Kept in step with the Postgres
-- migration. Ranges are 1-based inclusive and keyed to the path at the merged result.
CREATE TABLE delivery_merge_hunks (
    scope_id TEXT NOT NULL DEFAULT '',
    repo TEXT NOT NULL,
    number INTEGER NOT NULL,
    path TEXT NOT NULL,
    start_line INTEGER NOT NULL CHECK (start_line > 0),
    end_line INTEGER NOT NULL CHECK (end_line >= start_line),
    PRIMARY KEY (scope_id, repo, number, path, start_line, end_line),
    FOREIGN KEY (scope_id, repo, number, path)
        REFERENCES delivery_merge_files(scope_id, repo, number, path)
);
CREATE INDEX delivery_merge_hunks_path ON delivery_merge_hunks(scope_id, repo, path, start_line, end_line);
CREATE TRIGGER delivery_merge_hunks_scope_required BEFORE INSERT ON delivery_merge_hunks WHEN NEW.scope_id = '' BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER delivery_merge_hunks_scope_fixed BEFORE UPDATE OF scope_id ON delivery_merge_hunks WHEN NEW.scope_id <> OLD.scope_id BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
