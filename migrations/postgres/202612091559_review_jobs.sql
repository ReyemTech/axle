-- The local reviewer fallback (auto-merge plan, step 3), Postgres flavour. Kept in step with
-- migrations/sqlite/202612091559_review_jobs.sql.
--
-- `review_jobs`: one review of one PR head, queued by the poller and claimed under a lease by
-- a reviewer worker (`Store::claim_review_job`). `exclude_agent` is the agent that did the
-- work (the task's claimer): the claim refuses that agent and every token its sessions use,
-- so the author never reviews itself. At most one queued or leased job per head.
--
-- `review_receipts`: what a reviewer reported for a leased job, append-only. The head, base
-- and task are copied from the job by the guarded insert, and `token_id` is the job's lease
-- holder, so a receipt is bound to the head and the token that claimed it.
--
-- Both tables are scoped: `scope_id` defaults to the bound scope, row-level security is
-- enabled and forced under the `axl_scope` policy, and every foreign key to a scoped table
-- is composite `(scope_id, col)`.

SET LOCAL lock_timeout = '5s';

CREATE TABLE review_jobs (
    scope_id      uuid NOT NULL DEFAULT axl_current_scope(),
    id            uuid PRIMARY KEY,
    task_id       uuid NOT NULL,
    repo          text NOT NULL,
    number        bigint NOT NULL,
    head_sha      text NOT NULL,
    base_sha      text NOT NULL,
    base_ref      text NOT NULL,
    reviewer      text NOT NULL CHECK (reviewer IN ('codex', 'claude')),
    exclude_agent uuid,
    state         text NOT NULL DEFAULT 'queued'
                  CHECK (state IN ('queued', 'leased', 'done', 'failed', 'cancelled')),
    lease_token   uuid,
    lease_holder  uuid,
    lease_until   timestamptz,
    attempts      integer NOT NULL DEFAULT 0,
    created_at    timestamptz NOT NULL,
    updated_at    timestamptz NOT NULL,
    CONSTRAINT review_jobs_scope_id_key UNIQUE (scope_id, id),
    CONSTRAINT review_jobs_task_id_fkey FOREIGN KEY (scope_id, task_id)
        REFERENCES tasks (scope_id, id),
    CONSTRAINT review_jobs_exclude_agent_fkey FOREIGN KEY (scope_id, exclude_agent)
        REFERENCES agents (scope_id, id)
);
CREATE UNIQUE INDEX review_jobs_active ON review_jobs (scope_id, repo, number, head_sha)
    WHERE state IN ('queued', 'leased');
CREATE INDEX review_jobs_claim ON review_jobs (scope_id, state, created_at);
CREATE INDEX review_jobs_pr ON review_jobs (scope_id, repo, number);
CREATE INDEX review_jobs_task ON review_jobs (scope_id, task_id);

CREATE TABLE review_receipts (
    scope_id         uuid NOT NULL DEFAULT axl_current_scope(),
    id               uuid PRIMARY KEY,
    job_id           uuid NOT NULL,
    task_id          uuid NOT NULL,
    repo             text NOT NULL,
    number           bigint NOT NULL,
    head_sha         text NOT NULL,
    base_sha         text NOT NULL,
    reviewer         text NOT NULL CHECK (reviewer IN ('codex', 'claude')),
    reviewer_version text NOT NULL,
    token_id         uuid NOT NULL,
    host             text NOT NULL,
    findings         jsonb NOT NULL,
    max_severity     text CHECK (max_severity IN ('P0', 'P1', 'P2', 'P3')),
    clean            boolean NOT NULL,
    created_at       timestamptz NOT NULL,
    CONSTRAINT review_receipts_job_id_fkey FOREIGN KEY (scope_id, job_id)
        REFERENCES review_jobs (scope_id, id),
    CONSTRAINT review_receipts_task_id_fkey FOREIGN KEY (scope_id, task_id)
        REFERENCES tasks (scope_id, id)
);
CREATE INDEX review_receipts_pr ON review_receipts (scope_id, repo, number, head_sha);
CREATE INDEX review_receipts_job ON review_receipts (scope_id, job_id);
CREATE INDEX review_receipts_task ON review_receipts (scope_id, task_id);

ALTER TABLE review_jobs ENABLE ROW LEVEL SECURITY;
ALTER TABLE review_jobs FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON review_jobs
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());

ALTER TABLE review_receipts ENABLE ROW LEVEL SECURITY;
ALTER TABLE review_receipts FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON review_receipts
    USING (scope_id = axl_current_scope())
    WITH CHECK (scope_id = axl_current_scope());
