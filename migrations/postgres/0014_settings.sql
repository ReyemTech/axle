-- Settings: user defaults with per-project overrides
-- (docs/superpowers/specs/2026-11-28-settings-design.md), Postgres flavour. Kept in step with
-- migrations/sqlite/0014_settings.sql.
--
-- `scope` is `user` (the owner's defaults) or a project id as text: a project's key changes
-- when its folder is adopted, its id does not. A project fold moves the folded project's rows
-- to the survivor (the survivor's own value wins on the same key). `value` is the key's typed
-- value, validated by the registry in `src/settings.rs`; the store never interprets it.
CREATE TABLE settings (
    scope      text NOT NULL,
    key        text NOT NULL,
    value      jsonb NOT NULL,
    updated_at timestamptz NOT NULL,
    updated_by text NOT NULL,
    PRIMARY KEY (scope, key)
);

-- Every change, append-only: `value` NULL is a reset (back to inheriting), `previous` NULL
-- means the scope did not set the key before.
CREATE TABLE setting_events (
    seq      bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    scope    text NOT NULL,
    key      text NOT NULL,
    value    jsonb,
    previous jsonb,
    at       timestamptz NOT NULL,
    actor    text NOT NULL
);

CREATE INDEX setting_events_scope ON setting_events (scope, seq);
