-- Tasks: manual rank, Postgres flavour. Kept in step with
-- migrations/sqlite/202612161613_task_rank.sql.
--
-- `rank` orders open work by hand within one priority (the board's Queue view): a
-- fractional index (base-62 digits in ASCII order). The "C" collation compares it byte by
-- byte, as SQLite and Rust do; a locale collation would not. NULL is unranked: after every
-- ranked task, oldest first.
ALTER TABLE tasks ADD COLUMN rank text COLLATE "C";
