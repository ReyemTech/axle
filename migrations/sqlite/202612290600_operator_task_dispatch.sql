-- Durable idempotency ledger for explicit operator task dispatch requests.
CREATE TABLE operator_task_dispatches (
    scope_id TEXT NOT NULL REFERENCES scopes(id) ON DELETE CASCADE,
    token_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    completed INTEGER NOT NULL DEFAULT 0 CHECK (completed IN (0, 1)),
    created_at TEXT NOT NULL,
    PRIMARY KEY (scope_id, token_id, request_id)
);

CREATE TRIGGER operator_task_dispatches_scope_required
BEFORE INSERT ON operator_task_dispatches WHEN NEW.scope_id = ''
BEGIN SELECT RAISE(ABORT, 'scope_id is required'); END;
CREATE TRIGGER operator_task_dispatches_scope_fixed
BEFORE UPDATE OF scope_id ON operator_task_dispatches WHEN NEW.scope_id <> OLD.scope_id
BEGIN SELECT RAISE(ABORT, 'scope_id never changes'); END;
