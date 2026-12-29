-- Durable idempotency ledger for explicit operator task dispatch requests.
CREATE TABLE operator_task_dispatches (
    scope_id uuid NOT NULL DEFAULT axl_current_scope() REFERENCES scopes(id) ON DELETE CASCADE,
    token_id uuid NOT NULL,
    request_id uuid NOT NULL,
    task_id uuid NOT NULL,
    payload text NOT NULL,
    completed boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL,
    PRIMARY KEY (scope_id, token_id, request_id)
);

ALTER TABLE operator_task_dispatches ENABLE ROW LEVEL SECURITY;
ALTER TABLE operator_task_dispatches FORCE ROW LEVEL SECURITY;
CREATE POLICY axl_scope ON operator_task_dispatches
    USING (scope_id = (SELECT axl_current_scope())) WITH CHECK (scope_id = axl_current_scope());
