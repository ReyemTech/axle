-- The local reviewer fallback (auto-merge plan, step 3), SQLite flavour. Kept in step with
-- migrations/postgres/202612091559_review_jobs.sql.
--
-- `review_jobs`: one review of one PR head, queued by the poller and claimed under a lease by
-- a reviewer worker (`Store::claim_review_job`). `exclude_agent` is the agent that did the
-- work (the task's claimer): the claim refuses that agent and every token its sessions use,
-- so the author never reviews itself. At most one queued or leased job per head.
--
-- `review_receipts`: what a reviewer reported for a leased job, append-only. The head, base
-- and task are copied from the job by the guarded insert, and `token_id` is the job's lease
-- holder, so a receipt is bound to the head and the token that claimed it.

CREATE TABLE review_jobs (
    scope_id      TEXT NOT NULL DEFAULT '',
    id            TEXT PRIMARY KEY,
    task_id       TEXT NOT NULL REFERENCES tasks(id),
    repo          TEXT NOT NULL,
    number        INTEGER NOT NULL,
    head_sha      TEXT NOT NULL,
    base_sha      TEXT NOT NULL,
    base_ref      TEXT NOT NULL,
    reviewer      TEXT NOT NULL CHECK (reviewer IN ('codex', 'claude')),
    exclude_agent TEXT REFERENCES agents(id),
    state         TEXT NOT NULL DEFAULT 'queued'
                  CHECK (state IN ('queued', 'leased', 'done', 'failed', 'cancelled')),
    lease_token   TEXT,
    lease_holder  TEXT,
    lease_until   TEXT,
    attempts      INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL
);
CREATE UNIQUE INDEX review_jobs_active ON review_jobs (scope_id, repo, number, head_sha)
    WHERE state IN ('queued', 'leased');
CREATE INDEX review_jobs_claim ON review_jobs (scope_id, state, created_at);
CREATE INDEX review_jobs_pr ON review_jobs (scope_id, repo, number);
CREATE INDEX review_jobs_task ON review_jobs (scope_id, task_id);

CREATE TABLE review_receipts (
    scope_id         TEXT NOT NULL DEFAULT '',
    id               TEXT PRIMARY KEY,
    job_id           TEXT NOT NULL REFERENCES review_jobs(id),
    task_id          TEXT NOT NULL REFERENCES tasks(id),
    repo             TEXT NOT NULL,
    number           INTEGER NOT NULL,
    head_sha         TEXT NOT NULL,
    base_sha         TEXT NOT NULL,
    reviewer         TEXT NOT NULL CHECK (reviewer IN ('codex', 'claude')),
    reviewer_version TEXT NOT NULL,
    token_id         TEXT NOT NULL,
    host             TEXT NOT NULL,
    findings         TEXT NOT NULL CHECK (json_valid(findings)),
    max_severity     TEXT CHECK (max_severity IN ('P0', 'P1', 'P2', 'P3')),
    clean            INTEGER NOT NULL CHECK (clean IN (0, 1)),
    created_at       TEXT NOT NULL
);
CREATE INDEX review_receipts_pr ON review_receipts (scope_id, repo, number, head_sha);
CREATE INDEX review_receipts_job ON review_receipts (scope_id, job_id);
CREATE INDEX review_receipts_task ON review_receipts (scope_id, task_id);

CREATE TRIGGER review_jobs_scope_required BEFORE INSERT ON review_jobs WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER review_jobs_scope_fixed BEFORE UPDATE OF scope_id ON review_jobs WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
CREATE TRIGGER review_receipts_scope_required BEFORE INSERT ON review_receipts WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER review_receipts_scope_fixed BEFORE UPDATE OF scope_id ON review_receipts WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
