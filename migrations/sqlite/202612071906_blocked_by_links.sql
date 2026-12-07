-- Blocked-by task dependencies (docs/superpowers/specs/2026-12-07-blocked-by-design.md),
-- SQLite flavour. Kept in step with migrations/postgres/202612071906_blocked_by_links.sql.
--
-- `blocked-by` is written from the blocked task (`task_id`) to its blocker (`target_id`).
-- The input alias `blocks` is stored as the same row, so it never appears here.
--
-- SQLite cannot change a CHECK, so `task_links` is rebuilt. Nothing references it, so the
-- rebuild runs inside sqlx's transaction; the indexes and both scope triggers are recreated.
CREATE TABLE task_links_new (
    task_id     TEXT NOT NULL REFERENCES tasks(id),
    target_id   TEXT NOT NULL REFERENCES tasks(id),
    kind        TEXT NOT NULL
                CHECK (kind IN ('relates', 'follow-up', 'duplicate', 'blocked-by')),
    created_at  TEXT NOT NULL,
    scope_id    TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (task_id, target_id),
    CHECK (task_id <> target_id)
);
INSERT INTO task_links_new (task_id, target_id, kind, created_at, scope_id)
    SELECT task_id, target_id, kind, created_at, scope_id FROM task_links;
DROP TABLE task_links;
ALTER TABLE task_links_new RENAME TO task_links;
CREATE INDEX task_links_target ON task_links (target_id);
CREATE UNIQUE INDEX task_links_pair ON task_links (min(task_id, target_id), max(task_id, target_id));
CREATE TRIGGER task_links_scope_required BEFORE INSERT ON task_links WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER task_links_scope_fixed BEFORE UPDATE OF scope_id ON task_links WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
