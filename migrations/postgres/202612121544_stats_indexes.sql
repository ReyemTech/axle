-- Indexes for the stats reads (top-bar pulse, Home, Engine Health). Kept in step with
-- migrations/sqlite/202612121544_stats_indexes.sql.
--
-- Plain `CREATE INDEX` (a SHARE lock while it builds), before the server serves, as the
-- scope purge indexes do; `lock_timeout` turns a wait behind a long writer into an error
-- instead of a queue.

SET LOCAL lock_timeout = '5s';

-- `list_live_sessions` reads the sessions heard from since a time: one index range, not
-- every session the prune has kept.
CREATE INDEX sessions_heartbeat ON sessions (scope_id, last_heartbeat_at);
-- `engine_observation_tally` counts a window's observations by outcome and error class. With
-- both columns included the count is an index-only scan. It replaces
-- `engine_observations_finished`, which it covers (the retention sweep's range included).
CREATE INDEX engine_observations_tally
    ON engine_observations (scope_id, finished_at) INCLUDE (outcome, error_class);
DROP INDEX engine_observations_finished;
-- `latest_engine_observations` lists the repos with a repo-level read (`number = 0`) and
-- takes each one's newest: only those rows, in the order the probe wants.
CREATE INDEX engine_observations_repo_reads
    ON engine_observations (scope_id, forge, host, repo_path, finished_at DESC, id DESC)
    WHERE number = 0;
-- `engine_snapshot_counts` groups the snapshots by repo and counts the open ones: an index
-- in that order holding `state`, so the large `snapshot` rows are never read.
CREATE INDEX pr_snapshots_repo_state
    ON pr_snapshots (scope_id, forge, host, repo_path) INCLUDE (state);
