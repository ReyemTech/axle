-- Host name releases (`axl host rename <name> --reclaim`), Postgres flavour. Kept in step with
-- migrations/sqlite/202611301500_host_releases.sql.
--
-- A machine renamed away from a name keeps it reserved: its old agents are folded into the
-- renamed ones and still hold the name. When the owner reclaims the name for another
-- machine, those folded rows move to a retired name (`<host>~retired-<id>`, keeping their
-- id, fold and history), so do its local projects and the folder aliases under the name
-- (each keeps its id, key and history; a folder alias under the new name keeps the renamed
-- machine finding its projects), and one row here records what was released, by which machine's
-- token, and when. Append-only. The renamed machine's own alias of the name (`host_aliases`,
-- per token) stays: it only routes that machine's still-running bridges.
CREATE TABLE host_releases (
    id           uuid PRIMARY KEY,
    host         text NOT NULL,
    token_id     uuid NOT NULL REFERENCES tokens(id),
    -- The host names the released name led to, comma-separated.
    renamed_to   text NOT NULL,
    agents       bigint NOT NULL,
    projects     bigint NOT NULL,
    released_at  timestamptz NOT NULL
);
CREATE INDEX host_releases_host ON host_releases (host);
