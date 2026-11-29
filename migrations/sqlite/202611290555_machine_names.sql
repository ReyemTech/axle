-- Machine names (docs/superpowers/specs/2026-11-29-machine-names-design.md), SQLite
-- flavour. Kept in step with migrations/postgres/202611290555_machine_names.sql.
--
-- `tokens.replaced_by`: a re-login on the same machine (it presented its old token) records
-- the token that replaced it, so the old token's sessions are the same machine, not a clash.
--
-- `host_aliases`: after `axl host rename`, the old host name of that machine's token maps to
-- the new one, so a running bridge that still sends the old name keeps resolving to the
-- renamed agent (and its local projects) until its harness restarts.
ALTER TABLE tokens ADD COLUMN replaced_by TEXT REFERENCES tokens(id);

CREATE TABLE host_aliases (
    token_id    TEXT NOT NULL REFERENCES tokens(id),
    host        TEXT NOT NULL,
    to_host     TEXT NOT NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (token_id, host)
);
