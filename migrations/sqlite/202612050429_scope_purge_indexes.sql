-- PostgreSQL adds the indexes a scope purge needs (`Storage::purge_scope`). SQLite holds one
-- scope and never purges it, so there is nothing to do here; the file keeps the two
-- directories' versions equal.
SELECT 1;
