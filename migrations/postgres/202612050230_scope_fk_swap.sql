-- Composite scope foreign keys, step 2 of 3: the swap
-- (docs/superpowers/plans/2026-11-30-scoped-storage.md, Task 5). Kept in step with
-- migrations/sqlite/202612050230_scope_fk_swap.sql (a no-op there).
--
-- Each of the 74 foreign keys to a scoped table is dropped and re-added under the same name
-- as `(scope_id, col) -> parent (scope_id, id)`, so a row can only name a parent of its own
-- scope: scope B naming A's task is checked against (B, A's id), which does not exist, and
-- fails with 23503. `pending_pr_merges -> task_prs` gains `scope_id` as a third column.
-- `account_limits.session_id` keeps SET NULL but names its column (PostgreSQL 15+): a bare
-- SET NULL would null `scope_id` too, which is NOT NULL.
--
-- The 12 foreign keys to `tokens` (server-level) and `scopes` stay single-column.
--
-- The new keys are NOT VALID: enforced for every new or updated row at once, existing rows
-- checked by step 3, after this step's locks are released. Drop and add in one transaction
-- leave no window without a check. Each drop takes ACCESS EXCLUSIVE on child and parent
-- (metadata only, held to commit), hence `lock_timeout`: a contended start fails with 55P03
-- rather than queueing every other statement behind it.
--
-- The list is a literal, so a foreign key added later is not silently included: it is
-- written composite in its own migration (tests/pg_rls.rs, `catalogue_fks_are_composite`).
-- Each entry: child, constraint, child columns, parent, parent columns, ON DELETE action.

SET LOCAL lock_timeout = '5s';

DO $$
DECLARE
    fk text[];
BEGIN
    FOREACH fk SLICE 1 IN ARRAY ARRAY[
        ['delegations', 'delegations_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['file_reservations', 'file_reservations_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['messages', 'messages_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['pending_wakes', 'pending_wakes_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['review_findings', 'review_findings_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['session_handoffs', 'session_handoffs_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['task_events', 'task_events_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['task_links', 'task_links_target_id_fkey', 'target_id', 'tasks', 'id', ''],
        ['task_links', 'task_links_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['task_projects', 'task_projects_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['task_prs', 'task_prs_stacked_on_task_fkey', 'stacked_on_task', 'tasks', 'id', ''],
        ['task_prs', 'task_prs_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['task_stages', 'task_stages_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['task_workspaces', 'task_workspaces_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['tasks', 'tasks_origin_task_id_fkey', 'origin_task_id', 'tasks', 'id', ''],
        ['tasks', 'tasks_parent_id_fkey', 'parent_id', 'tasks', 'id', ''],
        ['tasks', 'tasks_waiting_task_id_fkey', 'waiting_task_id', 'tasks', 'id', ''],
        ['untracked_prs', 'untracked_prs_adopted_task_fkey', 'adopted_task', 'tasks', 'id', ''],
        ['usage_allocations', 'usage_allocations_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['wake_attempts', 'wake_attempts_task_id_fkey', 'task_id', 'tasks', 'id', ''],
        ['agent_cursors', 'agent_cursors_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['agents', 'agents_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['delegations', 'delegations_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['delivery_hooks', 'delivery_hooks_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['delivery_signals', 'delivery_signals_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['delivery_versions', 'delivery_versions_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['messages', 'messages_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['outbox', 'outbox_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['project_aliases', 'project_aliases_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['project_delivery', 'project_delivery_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['project_wake_settings', 'project_wake_settings_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['projects', 'projects_merged_into_fkey', 'merged_into', 'projects', 'id', ''],
        ['session_handoffs', 'session_handoffs_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['task_projects', 'task_projects_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['task_prs', 'task_prs_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['tasks', 'tasks_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['untracked_prs', 'untracked_prs_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['usage_records', 'usage_records_project_id_fkey', 'project_id', 'projects', 'id', ''],
        ['account_limits', 'account_limits_session_id_fkey', 'session_id', 'sessions', 'id', 'ON DELETE SET NULL (session_id)'],
        ['delegations', 'delegations_session_id_fkey', 'session_id', 'sessions', 'id', ''],
        ['message_recipients', 'message_recipients_acked_by_session_id_fkey', 'acked_by_session_id', 'sessions', 'id', ''],
        ['message_recipients', 'message_recipients_recipient_session_id_fkey', 'recipient_session_id', 'sessions', 'id', ''],
        ['messages', 'messages_from_session_id_fkey', 'from_session_id', 'sessions', 'id', ''],
        ['pending_wakes', 'pending_wakes_session_id_fkey', 'session_id', 'sessions', 'id', ''],
        ['session_handoffs', 'session_handoffs_session_id_fkey', 'session_id', 'sessions', 'id', ''],
        ['session_handoffs', 'session_handoffs_to_session_id_fkey', 'to_session_id', 'sessions', 'id', ''],
        ['session_limit_accounts', 'session_limit_accounts_session_id_fkey', 'session_id', 'sessions', 'id', 'ON DELETE CASCADE'],
        ['session_runtime', 'session_runtime_session_id_fkey', 'session_id', 'sessions', 'id', ''],
        ['session_tools', 'session_tools_session_id_fkey', 'session_id', 'sessions', 'id', ''],
        ['task_events', 'task_events_actor_session_id_fkey', 'actor_session_id', 'sessions', 'id', ''],
        ['task_workspaces', 'task_workspaces_pin_session_fkey', 'pin_session', 'sessions', 'id', ''],
        ['tasks', 'tasks_created_by_session_id_fkey', 'created_by_session_id', 'sessions', 'id', ''],
        ['tasks', 'tasks_owner_session_id_fkey', 'owner_session_id', 'sessions', 'id', ''],
        ['usage_records', 'usage_records_session_id_fkey', 'session_id', 'sessions', 'id', ''],
        ['wake_attempts', 'wake_attempts_session_id_fkey', 'session_id', 'sessions', 'id', ''],
        ['agent_cursors', 'agent_cursors_agent_id_fkey', 'agent_id', 'agents', 'id', ''],
        ['agents', 'agents_merged_into_fkey', 'merged_into', 'agents', 'id', ''],
        ['delegations', 'delegations_agent_id_fkey', 'agent_id', 'agents', 'id', ''],
        ['file_reservations', 'file_reservations_agent_id_fkey', 'agent_id', 'agents', 'id', ''],
        ['message_recipients', 'message_recipients_recipient_agent_id_fkey', 'recipient_agent_id', 'agents', 'id', ''],
        ['messages', 'messages_from_agent_id_fkey', 'from_agent_id', 'agents', 'id', ''],
        ['pending_wakes', 'pending_wakes_from_agent_id_fkey', 'from_agent_id', 'agents', 'id', ''],
        ['session_handoffs', 'session_handoffs_agent_id_fkey', 'agent_id', 'agents', 'id', ''],
        ['sessions', 'sessions_agent_id_fkey', 'agent_id', 'agents', 'id', ''],
        ['task_events', 'task_events_actor_agent_id_fkey', 'actor_agent_id', 'agents', 'id', ''],
        ['tasks', 'tasks_created_by_agent_id_fkey', 'created_by_agent_id', 'agents', 'id', ''],
        ['tasks', 'tasks_owner_agent_id_fkey', 'owner_agent_id', 'agents', 'id', ''],
        ['usage_records', 'usage_records_agent_id_fkey', 'agent_id', 'agents', 'id', ''],
        ['wake_attempts', 'wake_attempts_from_agent_id_fkey', 'from_agent_id', 'agents', 'id', ''],
        ['message_recipients', 'message_recipients_message_id_fkey', 'message_id', 'messages', 'id', ''],
        ['messages', 'messages_reply_to_fkey', 'reply_to', 'messages', 'id', ''],
        ['wake_attempts', 'wake_attempts_runner_id_fkey', 'runner_id', 'runners', 'id', ''],
        ['usage_allocations', 'usage_allocations_usage_id_fkey', 'usage_id', 'usage_records', 'id', ''],
        ['pending_pr_merges', 'pending_pr_merges_task_id_pr_url_fkey', 'task_id, pr_url', 'task_prs', 'task_id, url', 'ON DELETE CASCADE']
    ]
    LOOP
        EXECUTE format('ALTER TABLE %I DROP CONSTRAINT %I', fk[1], fk[2]);
        EXECUTE format(
            'ALTER TABLE %I ADD CONSTRAINT %I FOREIGN KEY (scope_id, %s) '
            'REFERENCES %I (scope_id, %s) %s NOT VALID',
            fk[1], fk[2], fk[3], fk[4], fk[5], fk[6]);
    END LOOP;
END $$;
