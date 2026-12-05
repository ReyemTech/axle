-- Composite scope foreign keys, step 3 of 3: validation
-- (docs/superpowers/plans/2026-11-30-scoped-storage.md, Task 5). Kept in step with
-- migrations/sqlite/202612050231_scope_fk_validate.sql (a no-op there).
--
-- Checks the rows written before step 2 against the 74 composite keys it added NOT VALID. A
-- row that names another scope's parent fails validation, naming the constraint and the key,
-- and the server does not start: such a row must be removed or moved by hand first.
--
-- VALIDATE CONSTRAINT takes SHARE UPDATE EXCLUSIVE on the child (reads and writes go on) and
-- ROW SHARE on the parent while it scans the child. But its check query runs as the
-- migrating role, under that role's row-level security: an owner of a table with FORCE ROW
-- LEVEL SECURITY would check only the rows of the scope it has bound (none bound: 42501) and
-- still mark the key valid. So a role that does not bypass row-level security lifts FORCE
-- from the child and the parent for the check (the owner then sees every row) and restores
-- it straight after. Nobody else sees the lifted state: it is never committed, and
-- `NO FORCE` holds ACCESS EXCLUSIVE on both tables until commit, which also means this role
-- blocks reads and writes on them while the scans run. The server migrates before it
-- serves, so nothing waits on it then; a superuser or BYPASSRLS role takes the weak locks.
--
-- The list is step 2's literal: child, constraint, parent.

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    fk text[];
    exempt boolean;
BEGIN
    SELECT rolsuper OR rolbypassrls INTO exempt FROM pg_roles WHERE rolname = current_user;
    FOREACH fk SLICE 1 IN ARRAY ARRAY[
        ['delegations', 'delegations_task_id_fkey', 'tasks'],
        ['file_reservations', 'file_reservations_task_id_fkey', 'tasks'],
        ['messages', 'messages_task_id_fkey', 'tasks'],
        ['pending_wakes', 'pending_wakes_task_id_fkey', 'tasks'],
        ['review_findings', 'review_findings_task_id_fkey', 'tasks'],
        ['session_handoffs', 'session_handoffs_task_id_fkey', 'tasks'],
        ['task_events', 'task_events_task_id_fkey', 'tasks'],
        ['task_links', 'task_links_target_id_fkey', 'tasks'],
        ['task_links', 'task_links_task_id_fkey', 'tasks'],
        ['task_projects', 'task_projects_task_id_fkey', 'tasks'],
        ['task_prs', 'task_prs_stacked_on_task_fkey', 'tasks'],
        ['task_prs', 'task_prs_task_id_fkey', 'tasks'],
        ['task_stages', 'task_stages_task_id_fkey', 'tasks'],
        ['task_workspaces', 'task_workspaces_task_id_fkey', 'tasks'],
        ['tasks', 'tasks_origin_task_id_fkey', 'tasks'],
        ['tasks', 'tasks_parent_id_fkey', 'tasks'],
        ['tasks', 'tasks_waiting_task_id_fkey', 'tasks'],
        ['untracked_prs', 'untracked_prs_adopted_task_fkey', 'tasks'],
        ['usage_allocations', 'usage_allocations_task_id_fkey', 'tasks'],
        ['wake_attempts', 'wake_attempts_task_id_fkey', 'tasks'],
        ['agent_cursors', 'agent_cursors_project_id_fkey', 'projects'],
        ['agents', 'agents_project_id_fkey', 'projects'],
        ['delegations', 'delegations_project_id_fkey', 'projects'],
        ['delivery_hooks', 'delivery_hooks_project_id_fkey', 'projects'],
        ['delivery_signals', 'delivery_signals_project_id_fkey', 'projects'],
        ['delivery_versions', 'delivery_versions_project_id_fkey', 'projects'],
        ['messages', 'messages_project_id_fkey', 'projects'],
        ['outbox', 'outbox_project_id_fkey', 'projects'],
        ['project_aliases', 'project_aliases_project_id_fkey', 'projects'],
        ['project_delivery', 'project_delivery_project_id_fkey', 'projects'],
        ['project_wake_settings', 'project_wake_settings_project_id_fkey', 'projects'],
        ['projects', 'projects_merged_into_fkey', 'projects'],
        ['session_handoffs', 'session_handoffs_project_id_fkey', 'projects'],
        ['task_projects', 'task_projects_project_id_fkey', 'projects'],
        ['task_prs', 'task_prs_project_id_fkey', 'projects'],
        ['tasks', 'tasks_project_id_fkey', 'projects'],
        ['untracked_prs', 'untracked_prs_project_id_fkey', 'projects'],
        ['usage_records', 'usage_records_project_id_fkey', 'projects'],
        ['account_limits', 'account_limits_session_id_fkey', 'sessions'],
        ['delegations', 'delegations_session_id_fkey', 'sessions'],
        ['message_recipients', 'message_recipients_acked_by_session_id_fkey', 'sessions'],
        ['message_recipients', 'message_recipients_recipient_session_id_fkey', 'sessions'],
        ['messages', 'messages_from_session_id_fkey', 'sessions'],
        ['pending_wakes', 'pending_wakes_session_id_fkey', 'sessions'],
        ['session_handoffs', 'session_handoffs_session_id_fkey', 'sessions'],
        ['session_handoffs', 'session_handoffs_to_session_id_fkey', 'sessions'],
        ['session_limit_accounts', 'session_limit_accounts_session_id_fkey', 'sessions'],
        ['session_runtime', 'session_runtime_session_id_fkey', 'sessions'],
        ['session_tools', 'session_tools_session_id_fkey', 'sessions'],
        ['task_events', 'task_events_actor_session_id_fkey', 'sessions'],
        ['task_workspaces', 'task_workspaces_pin_session_fkey', 'sessions'],
        ['tasks', 'tasks_created_by_session_id_fkey', 'sessions'],
        ['tasks', 'tasks_owner_session_id_fkey', 'sessions'],
        ['usage_records', 'usage_records_session_id_fkey', 'sessions'],
        ['wake_attempts', 'wake_attempts_session_id_fkey', 'sessions'],
        ['agent_cursors', 'agent_cursors_agent_id_fkey', 'agents'],
        ['agents', 'agents_merged_into_fkey', 'agents'],
        ['delegations', 'delegations_agent_id_fkey', 'agents'],
        ['file_reservations', 'file_reservations_agent_id_fkey', 'agents'],
        ['message_recipients', 'message_recipients_recipient_agent_id_fkey', 'agents'],
        ['messages', 'messages_from_agent_id_fkey', 'agents'],
        ['pending_wakes', 'pending_wakes_from_agent_id_fkey', 'agents'],
        ['session_handoffs', 'session_handoffs_agent_id_fkey', 'agents'],
        ['sessions', 'sessions_agent_id_fkey', 'agents'],
        ['task_events', 'task_events_actor_agent_id_fkey', 'agents'],
        ['tasks', 'tasks_created_by_agent_id_fkey', 'agents'],
        ['tasks', 'tasks_owner_agent_id_fkey', 'agents'],
        ['usage_records', 'usage_records_agent_id_fkey', 'agents'],
        ['wake_attempts', 'wake_attempts_from_agent_id_fkey', 'agents'],
        ['message_recipients', 'message_recipients_message_id_fkey', 'messages'],
        ['messages', 'messages_reply_to_fkey', 'messages'],
        ['wake_attempts', 'wake_attempts_runner_id_fkey', 'runners'],
        ['usage_allocations', 'usage_allocations_usage_id_fkey', 'usage_records'],
        ['pending_pr_merges', 'pending_pr_merges_task_id_pr_url_fkey', 'task_prs']
    ]
    LOOP
        IF exempt THEN
            EXECUTE format('ALTER TABLE %I VALIDATE CONSTRAINT %I', fk[1], fk[2]);
        ELSE
            EXECUTE format('ALTER TABLE %I NO FORCE ROW LEVEL SECURITY', fk[1]);
            EXECUTE format('ALTER TABLE %I NO FORCE ROW LEVEL SECURITY', fk[3]);
            EXECUTE format('ALTER TABLE %I VALIDATE CONSTRAINT %I', fk[1], fk[2]);
            EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', fk[1]);
            EXECUTE format('ALTER TABLE %I FORCE ROW LEVEL SECURITY', fk[3]);
        END IF;
    END LOOP;
END $$;
