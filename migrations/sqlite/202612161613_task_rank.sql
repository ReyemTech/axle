-- Tasks: manual rank, SQLite flavour. Kept in step with
-- migrations/postgres/202612161613_task_rank.sql.
--
-- `rank` orders open work by hand within one priority (the board's Queue view): a
-- fractional index (base-62 digits in ASCII order, compared byte by byte), so moving one
-- task rewrites only its own row. NULL is unranked: after every ranked task, oldest first.
ALTER TABLE tasks ADD COLUMN rank TEXT;
