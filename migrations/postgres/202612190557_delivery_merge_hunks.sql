-- New-side changed line ranges for each merged PR file. Kept in step with the SQLite
-- migration. Ranges are 1-based inclusive and keyed to the path at the merged result.
SET LOCAL lock_timeout = '5s';
CREATE TABLE delivery_merge_hunks (
    scope_id uuid NOT NULL DEFAULT axl_current_scope(),
    repo text NOT NULL,
    number bigint NOT NULL,
    path text NOT NULL,
    start_line integer NOT NULL CHECK (start_line > 0),
    end_line integer NOT NULL CHECK (end_line >= start_line),
    PRIMARY KEY (scope_id, repo, number, path, start_line, end_line),
    FOREIGN KEY (scope_id, repo, number, path)
        REFERENCES delivery_merge_files(scope_id, repo, number, path)
);
CREATE INDEX delivery_merge_hunks_path ON delivery_merge_hunks(scope_id, repo, path, start_line, end_line);
ALTER TABLE delivery_merge_hunks ENABLE ROW LEVEL SECURITY;
ALTER TABLE delivery_merge_hunks FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON delivery_merge_hunks
    USING (scope_id = axl_current_scope()) WITH CHECK (scope_id = axl_current_scope());
