-- Settings: user defaults with per-project overrides
-- (docs/superpowers/specs/2026-11-28-settings-design.md). Kept in step with
-- migrations/postgres/0015_settings.sql.
--
-- `scope` is `user` (the owner's defaults) or a project id: a project's key changes when its
-- folder is adopted, its id does not. A project fold moves the folded project's rows to the
-- survivor (the survivor's own value wins on the same key). `value` is the key's typed value
-- as JSON, validated by the registry in `src/settings.rs`; the store never interprets it.
CREATE TABLE settings (
    scope      TEXT NOT NULL,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL CHECK (json_valid(value)),
    updated_at TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    PRIMARY KEY (scope, key)
);

-- Every change, append-only: `value` NULL is a reset (back to inheriting), `previous` NULL
-- means the scope did not set the key before.
CREATE TABLE setting_events (
    seq      INTEGER PRIMARY KEY AUTOINCREMENT,
    scope    TEXT NOT NULL,
    key      TEXT NOT NULL,
    value    TEXT CHECK (value IS NULL OR json_valid(value)),
    previous TEXT CHECK (previous IS NULL OR json_valid(previous)),
    at       TEXT NOT NULL,
    actor    TEXT NOT NULL
);

CREATE INDEX setting_events_scope ON setting_events (scope, seq);
