//! The archive tests' dataset: a row in every scoped table, written with inline literals both
//! backends accept (`tests/store_archive.rs`; the scope purge test seeds a scope with it).
#![allow(dead_code)]

use super::RawDb;

pub const P1: &str = "01900000-0000-7000-8000-000000000001";
pub const P2: &str = "01900000-0000-7000-8000-000000000002";
pub const TK0: &str = "01900000-0000-7000-8000-000000000101";
pub const TK1: &str = "01900000-0000-7000-8000-000000000102";
pub const A1: &str = "01900000-0000-7000-8000-000000000201";
pub const A2: &str = "01900000-0000-7000-8000-000000000202";
pub const A3: &str = "01900000-0000-7000-8000-000000000203";
pub const S1: &str = "01900000-0000-7000-8000-000000000301";
pub const S2: &str = "01900000-0000-7000-8000-000000000302";
pub const K1: &str = "01900000-0000-7000-8000-000000000401";
pub const K2: &str = "01900000-0000-7000-8000-000000000402";
pub const K3: &str = "01900000-0000-7000-8000-000000000403";
pub const M1: &str = "01900000-0000-7000-8000-000000000501";
pub const M2: &str = "01900000-0000-7000-8000-000000000502";
pub const M3: &str = "01900000-0000-7000-8000-000000000503";
pub const U1: &str = "01900000-0000-7000-8000-000000000601";
pub const R1: &str = "01900000-0000-7000-8000-000000000701";
pub const DG1: &str = "01900000-0000-7000-8000-000000000e01";
pub const DG2: &str = "01900000-0000-7000-8000-000000000e02";
pub const HF1: &str = "01900000-0000-7000-8000-000000000f01";
pub const HF2: &str = "01900000-0000-7000-8000-000000000f02";
pub const RJ1: &str = "01900000-0000-7000-8000-000000001c01";
pub const RR1: &str = "01900000-0000-7000-8000-000000001c02";
pub const EW1: &str = "01900000-0000-7000-8000-000000001d01";
pub const EM1: &str = "01900000-0000-7000-8000-000000001d02";
pub const EA1: &str = "01900000-0000-7000-8000-000000001d03";
pub const ED1: &str = "01900000-0000-7000-8000-000000001d04";
pub const EO1: &str = "01900000-0000-7000-8000-000000001d05";

pub fn ts(min: u32) -> String {
    format!("'2026-11-27T09:{min:02}:00.123456Z'")
}

/// Rows in every exported table, written with inline literals both backends accept: a
/// project folded into another (and its agent folded too), a parent task with a subtask
/// that waits on a later task, a plan, a quick-reply question, settings overrides with
/// their history, usage with allocations, wake data and delivery rows. Plus rows in tables
/// that must not travel.
pub async fn seed(raw: &RawDb) {
    let stmts = [
        format!(
            "INSERT INTO projects (id, key, display_name, created_at) VALUES \
             ('{P1}', 'github.com/acme/web', 'Web', {})",
            ts(0)
        ),
        format!(
            "INSERT INTO projects (id, key, display_name, created_at, local_host, local_folder, \
             adopt_key, merged_into) VALUES ('{P2}', 'local/mac/web', 'web', {}, 'mac', \
             'abcdef0123456789', 'github.com/acme/web', NULL)",
            ts(1)
        ),
        // The fold points at an older project; folding into a later one is covered by tasks.
        format!("UPDATE projects SET merged_into = '{P1}' WHERE id = '{P2}'"),
        format!(
            "INSERT INTO project_aliases (id, key, project_id, local_host, local_folder, \
             created_at) VALUES ('01900000-0000-7000-8000-000000000003', 'local/mac/web', \
             '{P1}', 'mac', 'abcdef0123456789', {})",
            ts(2)
        ),
        format!(
            "INSERT INTO tokens (id, label, hash, created_at, last_used_at, revoked_at, \
                                 replaced_by) VALUES \
             ('{TK0}', 'mac (local)', 'hash-0', {}, {}, NULL, NULL), \
             ('{TK1}', 'old laptop', 'hash-1', {}, NULL, {}, '{TK0}')",
            ts(0),
            ts(9),
            ts(0),
            ts(3)
        ),
        format!(
            "INSERT INTO host_aliases (token_id, host, to_host, created_at) VALUES \
             ('{TK0}', 'Mac', 'mac', {})",
            ts(4)
        ),
        format!(
            "INSERT INTO host_releases (id, host, token_id, renamed_to, agents, \
             projects, released_at) VALUES ('01900000-0000-7000-8000-000000000c01', 'Mac', \
             '{TK0}', 'mac', 1, 0, {})",
            ts(4)
        ),
        format!(
            "INSERT INTO agents (id, project_id, host, harness, created_at, merged_into) VALUES \
             ('{A1}', '{P1}', 'mac', 'claude-code', {}, NULL), \
             ('{A3}', NULL, 'linux', 'codex', {}, NULL)",
            ts(1),
            ts(1)
        ),
        format!(
            "INSERT INTO agents (id, project_id, host, harness, created_at, merged_into) VALUES \
             ('{A2}', '{P2}', 'mac', 'claude-code', {}, '{A1}')",
            ts(0)
        ),
        format!(
            "INSERT INTO agent_cursors (agent_id, project_id, acked_seq, updated_at) VALUES \
             ('{A1}', '{P1}', 1, {})",
            ts(4)
        ),
        format!(
            "INSERT INTO sessions (id, agent_id, token_id, started_at, last_heartbeat_at, \
             last_tool_call_at, turn_state, turn_state_at, wake_channel, wake_task_id, \
             wake_until, last_woken_at, run_id, turn_reported_at) VALUES \
             ('{S1}', '{A1}', '{TK0}', {}, {}, {}, 'idle', {}, 'claude-socket', '{K1}', {}, \
             {}, 'run-7', {}), \
             ('{S2}', '{A3}', '{TK0}', {}, {}, {}, 'unknown', NULL, 'none', NULL, NULL, NULL, \
             NULL, NULL)",
            ts(2),
            ts(8),
            ts(8),
            ts(8),
            ts(30),
            ts(5),
            ts(8),
            ts(3),
            ts(3),
            ts(3)
        ),
        format!(
            "INSERT INTO session_tools (session_id, tool, at) VALUES ('{S1}', 'Bash', {}), \
             ('{S2}', 'apply_patch', {})",
            ts(8),
            ts(3)
        ),
        format!(
            "INSERT INTO tasks (id, project_id, title, body, status, owner_session_id, \
             owner_agent_id, lease_expires_at, lease_ttl_secs, lease_epoch, eligible_harness, \
             created_by_agent_id, created_by_session_id, token_id, created_at, updated_at, \
             version, requires_plan, plan_state, sanctioned, request_depth, request_chain, \
             priority) \
             VALUES ('{K1}', '{P1}', 'Parent', 'Do the *thing*', 'claimed', '{S1}', '{A1}', {}, \
             900, 3, 'claude-code', '{A1}', '{S1}', '{TK0}', {}, {}, 4, TRUE, 'approved', \
             TRUE, 0, '[]', 'urgent')",
            ts(40),
            ts(5),
            ts(6)
        ),
        format!(
            "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at, done_at, \
             delivery_stage, origin_task_id, request_depth, request_chain, request_dedupe_key) \
             VALUES ('{K3}', '{P1}', 'Requested', 'done', {}, {}, {}, 'merged', '{K1}', 1, \
             '[\"{P1}\"]', 'dedupe-1')",
            ts(7),
            ts(9),
            ts(9)
        ),
        format!(
            "INSERT INTO tasks (id, project_id, parent_id, title, status, created_at, \
             updated_at, block_reason, blocked_at, waiting_kind, waiting_task_id, waiting_text, \
             unblock_text, acked_at) VALUES ('{K2}', '{P1}', '{K1}', 'Subtask', 'blocked', {}, \
             {}, 'waits', {}, 'task', '{K3}', NULL, 'when K3 lands', NULL)",
            ts(6),
            ts(8),
            ts(8)
        ),
        format!("INSERT INTO task_projects (task_id, project_id) VALUES ('{K1}', '{P2}')"),
        format!(
            "INSERT INTO task_links (task_id, target_id, kind, created_at) VALUES \
             ('{K2}', '{K3}', 'relates', {})",
            ts(9)
        ),
        format!(
            "INSERT INTO task_events (id, task_id, kind, actor_agent_id, actor_session_id, \
             token_id, note, payload, created_at) VALUES \
             ('01900000-0000-7000-8000-000000000801', '{K1}', 'created', NULL, NULL, NULL, \
             NULL, NULL, {}), \
             ('01900000-0000-7000-8000-000000000802', '{K2}', 'blocked', '{A1}', '{S1}', \
             '{TK0}', 'waits', '{{\"waiting_on\":{{\"task\":\"{K3}\"}},\"n\":[1,2.5,true]}}', {})",
            ts(5),
            ts(8)
        ),
        format!(
            "INSERT INTO task_workspaces (task_id, host, path, branch, explicit, pin_session, \
             updated_at) VALUES ('{K1}', 'mac', '/src/web', 'feat/x', TRUE, '{S1}', {})",
            ts(6)
        ),
        // Declared file reservations on the claimed task.
        format!(
            "INSERT INTO file_reservations (task_id, source, glob, agent_id, declared_at) VALUES \
             ('{K1}', 'declared', 'src/web/**', '{A1}', {}), \
             ('{K1}', 'declared', 'tests/web.rs', '{A1}', {})",
            ts(6),
            ts(6)
        ),
        format!(
            "INSERT INTO messages (id, project_id, from_agent_id, from_session_id, token_id, \
             to_kind, to_id, task_id, subject, body, importance, reply_to, archived_at, \
             created_at, kind, options) VALUES \
             ('{M1}', '{P1}', '{A1}', '{S1}', '{TK0}', 'project', '{P1}', NULL, 'Hello', \
             'Body one', 'high', NULL, NULL, {}, 'message', NULL)",
            ts(10)
        ),
        format!(
            "INSERT INTO messages (id, project_id, to_kind, to_id, task_id, body, importance, \
             created_at, kind) VALUES ('{M2}', '{P1}', 'task', '{K1}', '{K1}', '# Plan', \
             'normal', {}, 'plan')",
            ts(11)
        ),
        format!(
            "INSERT INTO messages (id, project_id, from_agent_id, from_session_id, token_id, \
             to_kind, to_id, body, importance, reply_to, archived_at, created_at, kind, \
             options) VALUES ('{M3}', '{P1}', '{A1}', '{S1}', '{TK0}', 'human', NULL, \
             'Ship it?', 'urgent', '{M1}', {}, {}, 'message', '[\"yes\",\"no\"]')",
            ts(13),
            ts(12)
        ),
        format!(
            "INSERT INTO message_recipients (message_id, recipient_agent_id, \
             recipient_session_id, delivered_at, read_at, acked_at, acked_by_session_id) VALUES \
             ('{M3}', NULL, NULL, {}, NULL, NULL, NULL), \
             ('{M1}', '{A3}', NULL, {}, {}, {}, '{S2}')",
            ts(12),
            ts(10),
            ts(11),
            ts(11)
        ),
        format!(
            "INSERT INTO settings (scope, key, value, updated_at, updated_by) VALUES \
             ('user', 'done.auto_ack_days', '7', {}, 'human'), \
             ('{P1}', 'work.auto_start_peer_requests', 'true', {}, 'human')",
            ts(14),
            ts(15)
        ),
        format!(
            "INSERT INTO setting_events (scope, key, value, previous, at, actor) VALUES \
             ('user', 'done.auto_ack_days', '3', NULL, {}, 'human'), \
             ('user', 'done.auto_ack_days', '7', '3', {}, 'human'), \
             ('{P1}', 'work.auto_start_peer_requests', 'true', NULL, {}, 'migration')",
            ts(13),
            ts(14),
            ts(15)
        ),
        format!(
            "INSERT INTO usage_records (id, harness, dedupe_key, session_id, agent_id, \
             project_id, token_id, model, input_tokens, output_tokens, cache_write_5m_tokens, \
             cache_write_1h_tokens, cache_read_tokens, reasoning_tokens, speed, billing, \
             cost_micros, price_ref, parser, harness_session_id, occurred_at, received_at) \
             VALUES ('{U1}', 'claude-code', 'req-1', '{S1}', '{A1}', '{P1}', '{TK0}', \
             'claude-opus-5-5', 100, 2000, 30, 0, 9000000000, 10, 'fast', 'api', 123456, \
             'builtin:2026-11-28#claude-opus-5-5', 'claude-code/1', 'hs-1', {}, {})",
            ts(16),
            ts(17)
        ),
        format!(
            "INSERT INTO usage_allocations (usage_id, task_id, parts) VALUES \
             ('{U1}', '{K1}', 2), ('{U1}', NULL, 2)"
        ),
        format!(
            "INSERT INTO project_wake_settings (project_id, headless_enabled, headless_harness, \
             max_concurrent_runs, daily_run_cap, max_run_minutes, max_budget_usd, updated_at) \
             VALUES ('{P1}', TRUE, 'codex', 2, 5, 30, 2.5, {})",
            ts(18)
        ),
        format!(
            "INSERT INTO runners (id, host, harnesses, projects, paused, can_deliver, \
             last_seen_at, created_at) VALUES ('{R1}', 'linux', '[\"codex\"]', '[\"{P1}\"]', \
             FALSE, TRUE, {}, {})",
            ts(19),
            ts(18)
        ),
        format!(
            "INSERT INTO wake_attempts (id, kind, trigger, task_id, session_id, from_agent_id, \
             runner_id, run_id, outcome, detail, pr_url, created_at) VALUES \
             ('01900000-0000-7000-8000-000000000901', 'wake', 'task', '{K1}', '{S1}', '{A3}', \
             '{R1}', '01900000-0000-7000-8000-000000000902', 'sent', 'ok', NULL, {})",
            ts(19)
        ),
        format!(
            "INSERT INTO pending_wakes (session_id, task_id, trigger, from_agent_id, at) VALUES \
             ('{S1}', '{K1}', 'peer_post', '{A3}', {})",
            ts(19)
        ),
        format!(
            "INSERT INTO server_settings (id, wake_paused, headless_paused, updated_at) VALUES \
             (1, TRUE, FALSE, {})",
            ts(20)
        ),
        format!(
            "INSERT INTO project_delivery (project_id, stages, repo, github_enabled, \
             release_source, tag_pattern, deploy_source, required_environment, updated_at) \
             VALUES ('{P1}', '[\"in_pr\",\"merged\"]', 'acme/web', TRUE, 'github_tags', 'v*', \
             'none', 'production', {})",
            ts(21)
        ),
        format!(
            "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, head_ref, \
             base_ref, head_sha, title, state, merged_at, merge_commit_sha, ci_state, \
             ci_failing, checked_at, mergeable, review_state, review_comment_cursor, \
             review_cursor, review_rounds, linked_at) VALUES ('{K3}', '{P1}', 'acme/web', 12, \
             'https://github.com/acme/web/pull/12', 'agent', 'feat/x', 'main', 'abc', 'PR', \
             'merged', {}, 'def', 'failing', '[\"lint\"]', {}, 'clean', 'approved', 77, 5, 3, \
             {})",
            ts(22),
            ts(23),
            ts(23)
        ),
        format!(
            "INSERT INTO pending_pr_merges (task_id, pr_url, uuid, head_sha, method) \
             VALUES ('{K3}', 'https://github.com/acme/web/pull/12', \
             '00000000-0000-4000-8000-000000000789', 'abc', 'squash')"
        ),
        format!(
            "INSERT INTO untracked_prs (project_id, repo, number, url, title, author, is_bot, \
             head_ref, base_ref, head_sha, trouble, first_seen_at, last_seen_at, dismissed_at, \
             adopted_task) VALUES ('{P1}', 'acme/web', 13, \
             'https://github.com/acme/web/pull/13', 'Bump deps', 'renovate[bot]', TRUE, \
             'renovate/x', 'main', 'fed', '[\"ci_failing\"]', {}, {}, NULL, NULL)",
            ts(22),
            ts(23)
        ),
        format!(
            "INSERT INTO task_stages (task_id, stage, reached_at, implied, signal_id, detail) \
             VALUES ('{K3}', 'in_pr', {}, FALSE, NULL, '{{\"url\":\"x\"}}'), \
             ('{K3}', 'merged', {}, TRUE, '01900000-0000-7000-8000-000000000a01', NULL)",
            ts(21),
            ts(22)
        ),
        format!(
            "INSERT INTO delivery_signals (id, project_id, kind, source, version, sha, \
             environment, url, delivery_id, outcome, matched, received_at) VALUES \
             ('01900000-0000-7000-8000-000000000a01', '{P1}', 'merged', 'github', NULL, 'def', \
             NULL, NULL, 'gh-1', 'applied', 1, {})",
            ts(22)
        ),
        format!(
            "INSERT INTO delivery_versions (project_id, version, commit_sha, url, released_at, \
             task_ids) VALUES ('{P1}', 'v1.0.0', 'def', NULL, {}, '[\"{K3}\"]')",
            ts(24)
        ),
        format!(
            "INSERT INTO review_findings (task_id, repo, number, comment_id, severity, state, \
             author, title, path, line, url, created_at, updated_at) VALUES \
             ('{K3}', 'acme/web', 12, 9001, 'P1', 'answered', 'codex', 'Race on import', \
             'src/a.rs', 187, 'https://github.com/acme/web/pull/12#r9001', {}, {}), \
             ('{K3}', 'acme/web', 12, 9002, 'P3', 'open', 'codex', 'Nit', NULL, NULL, NULL, \
             {}, {})",
            ts(23),
            ts(24),
            ts(23),
            ts(23)
        ),
        // One delegation still running on the source (it arrives `lost`), one finished.
        format!(
            "INSERT INTO delegations (id, session_id, agent_id, project_id, task_id, call_id, \
             harness_agent_id, description, brief, model, subagent_type, isolation, \
             output_path, status, created_at, last_activity_at, last_tool, finished_at) VALUES \
             ('{DG1}', '{S1}', '{A1}', '{P1}', '{K1}', 'toolu_1', 'agent-a1', 'Build it', \
             'You are building it.', 'opus', 'general-purpose', 'worktree', \
             '/tmp/out-1.txt', 'active', {}, {}, 'Bash', NULL), \
             ('{DG2}', '{S1}', '{A1}', NULL, NULL, 'toolu_2', NULL, 'Look', 'Find it.', NULL, \
             NULL, NULL, NULL, 'done', {}, {}, NULL, {})",
            ts(26),
            ts(27),
            ts(26),
            ts(28),
            ts(28)
        ),
        // Session handoffs: one consumed by another session, one still live.
        format!(
            "INSERT INTO session_handoffs (id, project_id, agent_id, session_id, \
             to_session_id, trigger, requested_by, task_id, state, context_percent, body, \
             reset_mode, driver, compose_count, detail, created_at, composed_at, saved_at, \
             reset_at, consumed_at, updated_at) VALUES \
             ('{HF1}', '{P1}', '{A1}', '{S1}', '{S2}', 'context', 'axle', '{K1}', 'consumed', \
             72.5, '## Goal\nShip it', 'driver', 'herdr', 1, NULL, {}, {}, {}, {}, {}, {}), \
             ('{HF2}', '{P1}', '{A1}', '{S1}', NULL, 'human', 'human', NULL, 'requested', \
             NULL, NULL, NULL, NULL, 0, NULL, {}, NULL, NULL, NULL, NULL, {})",
            ts(26),
            ts(27),
            ts(28),
            ts(28),
            ts(29),
            ts(29),
            ts(30),
            ts(30)
        ),
        // A Needs you card the human dismissed, and one snoozed.
        format!(
            "INSERT INTO needs_you_hides (card_key, fingerprint, until, created_at) VALUES \
             ('stalled:delegation:{DG1}', 'before:x', NULL, {}), \
             ('plan:{K1}', '0011223344556677', {}, {})",
            ts(29),
            ts(40),
            ts(29)
        ),
        // Tables that never travel.
        format!(
            "INSERT INTO enrollments (id, kind, secret_hash, label, host, status, created_at, \
             expires_at) VALUES ('01900000-0000-7000-8000-000000000b01', 'code', 'sh', 'x', \
             'mac', 'pending', {}, {})",
            ts(25),
            ts(40)
        ),
        format!(
            "INSERT INTO github_cache (key, etag, fetched_at) VALUES ('GET /x', 'W/1', {})",
            ts(25)
        ),
        format!(
            "INSERT INTO session_runtime (session_id, harness_pid, pane_id, context_percent, \
             context_source, context_at, updated_at) VALUES ('{S1}', 4242, 'w1:p1', 41.0, \
             'claude_transcript', {}, {})",
            ts(25),
            ts(25)
        ),
    ];
    for s in stmts {
        raw.execute(&s).await;
    }
}

/// Rows in the task-source tables, including a retryable effect that must survive archive
/// moves along with its external identity.
pub async fn seed_task_sources(raw: &RawDb) {
    raw.execute(&format!(
        "INSERT INTO project_task_sources (project_id, source, host, external_project_id, \
         enabled, trigger, config_json, updated_at) VALUES ('{P1}', 'github', 'github.com', \
         '', TRUE, 'label:axle', '{{\"repo\":\"acme/web\"}}', {})",
        ts(22)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO external_refs (source, host, external_id, task_id, project_id, \
         canonical_url, metadata_json, created_at, updated_at) VALUES ('github', \
         'github.com', 'I_42', '{K1}', '{P1}', \
         'https://github.com/acme/web/issues/42', '{{\"repository\":\"acme/web\",\"number\":42}}', {}, {})",
        ts(22),
        ts(23)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO task_source_effects (id, source, host, external_id, effect_key, kind, \
         payload_json, attempts, available_at, created_at) VALUES \
         ('01900000-0000-7000-8000-000000001301', 'github', 'github.com', 'I_42', \
         'task:{K1}:completed:github.com:I_42', 'comment_completed_close', \
         '{{\"task_id\":\"{K1}\",\"metadata\":{{\"repository\":\"acme/web\",\"number\":42}}}}', \
         2, {}, {})",
        ts(24),
        ts(24)
    ))
    .await;
}

/// Rows in the forge tables, created after the scope migrations (so `seed`, which the
/// backfill test runs on an older schema, cannot write them): an App installation bound to
/// the scope with one repository link, a current stored token and a revoked one (sealed values travel as they are;
/// revoked rows hold none).
pub async fn seed_forge(raw: &RawDb) {
    let stmts = [
        format!(
            "INSERT INTO forge_accounts (id, forge, host, external_id, account_login, \
             account_kind, app_id, repo_selection, repositories, permissions, events, status, \
             binding, bound_at, refreshed_at, created_at, updated_at) VALUES \
             ('01900000-0000-7000-8000-000000001e01', 'github', 'github.com', '7', 'acme', \
             'organization', '123', 'selected', '[\"acme/web\"]', \
             '{{\"pull_requests\":\"write\"}}', '[\"pull_request\"]', 'active', 'auto', {}, \
             {}, {}, {})",
            ts(30),
            ts(31),
            ts(30),
            ts(31)
        ),
        // The installation's repository, linked to the live project; seen, then gone.
        format!(
            "INSERT INTO project_forge_repos (project_id, forge, host, account_external_id, \
             repo_id, full_name, visible, archived_upstream, first_seen_at, last_seen_at, \
             gone_at) VALUES ('{P1}', 'github', 'github.com', '7', 4242, 'acme/web', FALSE, \
             TRUE, {}, {}, {})",
            ts(30),
            ts(31),
            ts(33)
        ),
        format!(
            "INSERT INTO forge_credentials (id, forge, host, kind, purpose, sealed, key_id, \
             last4, account_login, permissions, expires_at, last_used_at, status, \
             status_reason, created_by, created_at, updated_at) VALUES \
             ('01900000-0000-7000-8000-000000001e02', 'github', 'github.com', 'pat', 'read', \
             '', 'k1', 'abcd', 'mario', NULL, NULL, NULL, 'revoked', NULL, 'owner', \
             {}, {}), \
             ('01900000-0000-7000-8000-000000001e03', 'github', 'github.com', 'pat', 'read', \
             'c2VhbGVkMg==', 'k1', 'wxyz', 'mario', '{{\"contents\":\"read\"}}', {}, {}, \
             'active', NULL, 'owner', {}, {})",
            ts(30),
            ts(31),
            ts(45),
            ts(32),
            ts(31),
            ts(32)
        ),
    ];
    for s in stmts {
        raw.execute(&s).await;
    }
}

/// Rows in the five tables `seed` leaves empty, so every scoped table holds one.
pub async fn seed_rest(raw: &RawDb) {
    let blob = if raw.is_sqlite() {
        "X'0102'"
    } else {
        "'\\x0102'::bytea"
    };
    for s in [
        format!(
            "INSERT INTO outbox (kind, payload, created_at) VALUES ('TaskChanged', '{{}}', {})",
            ts(30)
        ),
        format!(
            "INSERT INTO account_limits (host, harness, account_ref, window_minutes, \
             used_percent, source, observed_at, received_at) VALUES ('mac', 'codex', \
             'default', 300, 12.5, 'codex_rollout', {}, {})",
            ts(30),
            ts(30)
        ),
        format!(
            "INSERT INTO session_limit_accounts (session_id, host, harness, account_ref, \
             observed_at) VALUES ('{S1}', 'mac', 'codex', 'default', {})",
            ts(30)
        ),
        format!(
            "INSERT INTO github_health (scope, state, since) VALUES ('token', 'ok', {})",
            ts(30)
        ),
        format!(
            "INSERT INTO delivery_hooks (project_id, hook_id, secret_sealed, \
             secret_fingerprint, created_at) VALUES ('{P1}', 'hook-1', {blob}, 'abcd1234', {})",
            ts(30)
        ),
    ] {
        raw.execute(&s).await;
    }
}

/// Rows in the scoped tables created after the scope migrations (so not in `seed_rest`,
/// which also runs on a database migrated only that far).
pub async fn seed_later(raw: &RawDb) {
    if raw.is_sqlite() {
        raw.execute(&format!(
            "INSERT INTO limit_stops (id, scope_id, host, harness, account_ref, session_id, \
             window_kind, model_family, stopped_at, resets_at, cooldown_until) VALUES \
             ('01900000-0000-7000-8000-000000002701', \
             (SELECT id FROM scopes WHERE name = 'default'), 'mac', 'codex', 'default', \
             '{S1}', 'weekly', '', {}, {}, {})",
            ts(30),
            ts(35),
            ts(35)
        ))
        .await;
        raw.execute(&format!(
            "INSERT INTO limit_continuations (scope_id, stop_id, session_id, due_at, chain_id, chain_count) \
             VALUES ((SELECT id FROM scopes WHERE name = 'default'), \
             '01900000-0000-7000-8000-000000002701', '{S1}', {}, 'archive-seed', 1)",
            ts(35)
        ))
        .await;
    } else {
        raw.execute(&format!(
            "INSERT INTO limit_stops (id, host, harness, account_ref, session_id, \
             window_kind, model_family, stopped_at, resets_at, cooldown_until) VALUES \
             ('01900000-0000-7000-8000-000000002701', 'mac', 'codex', 'default', \
             '{S1}', 'weekly', '', {}, {}, {})",
            ts(30),
            ts(35),
            ts(35)
        ))
        .await;
        raw.execute(&format!(
            "INSERT INTO limit_continuations (stop_id, session_id, due_at, chain_id, chain_count) \
             VALUES ('01900000-0000-7000-8000-000000002701', '{S1}', {}, 'archive-seed', 1)",
            ts(35)
        ))
        .await;
    }
    for s in [
        format!(
            "INSERT INTO process_observations (id, task_id, repo, pr_number, head_sha, \
             observed_at, kind, ci_state, item_count, check_names) VALUES \
             ('01900000-0000-7000-8000-000000001c03', '{K3}', 'acme/web', 12, 'def', {}, \
             'ci', 'failing', 1, '[\"lint\"]')",
            ts(32)
        ),
        format!(
            "INSERT INTO review_jobs (id, task_id, repo, number, head_sha, base_sha, base_ref, \
             reviewer, exclude_agent, state, lease_token, lease_holder, lease_until, attempts, \
             created_at, updated_at) VALUES ('{RJ1}', '{K3}', 'acme/web', 12, 'def', 'abc', \
             'main', 'codex', '{A1}', 'leased', '{RJ1}', '{TK1}', {}, 1, {}, {})",
            ts(40),
            ts(30),
            ts(30)
        ),
        format!(
            "INSERT INTO review_receipts (id, job_id, task_id, repo, number, head_sha, base_sha, \
             reviewer, reviewer_version, token_id, host, findings, max_severity, clean, \
             created_at) VALUES ('{RR1}', '{RJ1}', '{K3}', 'acme/web', 12, 'def', 'abc', \
             'codex', 'codex 0.50.0', '{TK1}', 'mac', '[]', NULL, TRUE, {})",
            ts(31)
        ),
        format!(
            "INSERT INTO engine_work (id, forge, host, repo_path, number, reason, state, \
             not_before, attempts, requeue, created_at, updated_at) VALUES ('{EW1}', 'github', \
             'github.com', 'acme/web', 12, 'reconcile', 'queued', {}, 0, FALSE, {}, {})",
            ts(32),
            ts(32),
            ts(32)
        ),
        format!(
            "INSERT INTO pr_snapshots (forge, host, repo_path, number, head_sha, base_sha, \
             state, draft, ci, merge_state, snapshot, credential, taken_at) VALUES ('github', \
             'github.com', 'acme/web', 12, 'def', 'abc', 'open', FALSE, 'passing', 'clean', \
             '{{}}', 'env:AXL_GITHUB_TOKEN', {})",
            ts(33)
        ),
        format!(
            "INSERT INTO pr_gone (forge, host, repo_path, number, gone_at) VALUES ('github', \
             'github.com', 'acme/web', 13, {})",
            ts(33)
        ),
        format!(
            "INSERT INTO engine_marks (id, forge, host, repo_path, number, head_sha, rule, \
             detail, created_at) VALUES ('{EM1}', 'github', 'github.com', 'acme/web', 12, \
             'def', 'rule', '{{}}', {})",
            ts(34)
        ),
        format!(
            "INSERT INTO engine_actions (id, forge, host, repo_path, number, head_sha, rule, \
             decision, reason, mode, outcome, detail, first_seen_at, last_seen_at, seen_count) \
             VALUES ('{EA1}', 'github', 'github.com', 'acme/web', 12, 'def', 'rule', 'skip', \
             'nothing to do', 'shadow', 'skipped', '{{}}', {}, {}, 1)",
            ts(35),
            ts(35)
        ),
        format!(
            "INSERT INTO engine_shadow_diffs (id, forge, host, repo_path, number, head_sha, \
             rule, verdict, engine_decision, engine_reason, old_reason, first_seen_at, \
             last_seen_at, seen_count) VALUES ('{ED1}', 'github', 'github.com', 'acme/web', 12, \
             'def', 'ci_note', 'match', 'skip', 'CI is passing', 'no note', {}, {}, 1)",
            ts(36),
            ts(36)
        ),
        format!(
            "INSERT INTO engine_observations (id, forge, host, repo_path, number, reason, \
             attempt, started_at, finished_at, duration_ms, outcome, prs_read, written, \
             truncated) VALUES ('{EO1}', 'github', 'github.com', 'acme/web', 0, 'reconcile', \
             0, {}, {}, 1200, 'ok', 3, 3, FALSE)",
            ts(37),
            ts(37)
        ),
        format!(
            "INSERT INTO engine_sends (send_key, forge, host, repo_path, number, head_sha, \
             rule, action_kind, state, attempts, reason, created_at, updated_at) VALUES \
             ('ci_note:github.com/acme/web#12@def', 'github', 'github.com', 'acme/web', 12, \
             'def', 'ci_note', 'note_ci_failing', 'sent', 1, 'noted', {}, {})",
            ts(38),
            ts(38)
        ),
        format!(
            "INSERT INTO turn_reminders (session_id, busy_since, sent_at) VALUES \
             ('{S1}', {}, {})",
            ts(20),
            ts(35)
        ),
        // Skipped by the archive; seeded so a purge has a ledger row to delete.
        format!(
            "INSERT INTO dependency_notices (dependent_id, blocker_id, stage, kind, version, \
             url, woke, reason, created_at) VALUES ('{K2}', '{K3}', 'merged', 'unblock', NULL, \
             NULL, 'sent', NULL, {})",
            ts(39)
        ),
    ] {
        raw.execute(&s).await;
    }
}

/// `seed`, `seed_rest`, `seed_later`, `seed_task_sources`, `seed_forge`, `seed_webhooks`,
/// `seed_rollups`, `seed_delivery_merges`, `seed_branch_hunks`, `seed_findings`,
/// `seed_standing_jobs`, `seed_registry`, `seed_agent_sources` and `seed_fleet`: a row in
/// every scoped table.
pub async fn seed_all(raw: &RawDb) {
    seed(raw).await;
    seed_rest(raw).await;
    seed_later(raw).await;
    seed_task_sources(raw).await;
    seed_forge(raw).await;
    seed_webhooks(raw).await;
    seed_rollups(raw).await;
    seed_delivery_merges(raw).await;
    seed_branch_hunks(raw).await;
    seed_findings(raw).await;
    seed_standing_jobs(raw).await;
    seed_registry(raw).await;
    seed_agent_sources(raw).await;
    seed_fleet(raw).await;
    raw.execute(&format!(
        "INSERT INTO operator_task_dispatches
           (token_id, request_id, task_id, payload, created_at)
         VALUES ('{TK1}', '01900000-0000-7000-8000-000000002701', '{K1}', 'agent', {})",
        ts(46)
    ))
    .await;
}

/// A repository source subscription in the current scope, and a project's switch-off of it.
pub async fn seed_agent_sources(raw: &RawDb) {
    raw.execute(&format!(
        "INSERT INTO sources (id, repo, path, ref, rev, policy, mode, applies_to, audience, \
         created_at, updated_at) VALUES ('01900000-0000-7000-8000-000000002601', \
         'acme/skills', '', 'main', '{}', 'review', 'serve', '[\"all\"]', '[]', {}, {})",
        "c".repeat(40),
        ts(46),
        ts(46)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO source_disables (project_id, kind, target, created_at) VALUES \
         ('{P1}', 'source', 'acme/skills', {})",
        ts(46)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO plugin_installs (id, host, harness, project_id, repo, plugin, installed, \
         reported_at) VALUES ('01900000-0000-7000-8000-000000002602', 'macmini', 'claude-code', \
         NULL, 'acme/skills', 'skills@acme', true, {})",
        ts(46)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO plugin_answers (id, host, harness, project_id, repo, plugin, answer, \
         approved_commit, answered_at) VALUES ('01900000-0000-7000-8000-000000002603', \
         'macmini', 'claude-code', NULL, 'acme/skills', 'skills', 'never', 'abc', {})",
        ts(46)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO session_skills (session_id, source, name, commit_sha, digest, served_at) \
         VALUES ('{S1}', 'acme/skills', 'review', '{}', 'abcdef012345', {})",
        "c".repeat(40),
        ts(46)
    ))
    .await;
}

/// A fleet node with token `TK1` and an ended run of task `K1` on it, bound to session
/// `S1`, with an event, a log line and a sealed GitHub token (after `seed`).
pub async fn seed_fleet(raw: &RawDb) {
    let node = "01900000-0000-7000-8000-000000002001";
    let run = "01900000-0000-7000-8000-000000002002";
    let credential = "seed-fleet-credential";
    let blob = if raw.is_sqlite() {
        "X'0102'"
    } else {
        "'\\x0102'::bytea"
    };
    raw.execute(&format!(
        "INSERT INTO fleet_nodes (id, name, token_id, created_at) \
         VALUES ('{node}', 'macmini', '{TK1}', {})",
        ts(40)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO fleet_runs (id, task_id, project_id, node_id, node_name, slot, session_id, \
         harness, purpose, status, requested_by, max_runtime_minutes, queued_at, \
         run_token_id) VALUES ('{run}', '{K1}', '{P1}', '{node}', 'macmini', 1, '{S1}', \
         'claude-code', 'work', 'finished', 'human', 120, {}, '{TK1}')",
        ts(40)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO fleet_run_events (id, run_id, at, kind) \
         VALUES ('01900000-0000-7000-8000-000000002003', '{run}', {}, 'queued')",
        ts(40)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO fleet_run_logs (run_id, seq, at, stream, text) \
         VALUES ('{run}', 1, {}, 'stdout', 'hello')",
        ts(41)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO fleet_run_github_tokens (id, run_id, sealed, key_id, expires_at, created_at) \
         VALUES ('01900000-0000-7000-8000-000000002004', '{run}', 'sealed', 'k1', {}, {})",
        ts(50),
        ts(41)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO fleet_credentials (id, provider, config_version, config_json, status, \
         sealed, key_id, created_at) VALUES ('{credential}', 'anthropic', 1, '{{}}', 'active', \
         {blob}, 'seed-key', {})",
        ts(42)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO fleet_credential_bindings (credential_id, harness, node_id) \
         VALUES ('{credential}', 'claude-code', '{node}')"
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO fleet_credential_fetches (run_id, node_id, lease_epoch, credential_id, \
         provider, config_version, config_json, sealed, key_id, harness, binding_node_id, \
         fetched_at) VALUES ('{run}', '{node}', 1, '{credential}', 'anthropic', 1, '{{}}', \
         {blob}, 'seed-key', 'claude-code', '{node}', {})",
        ts(43)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO fleet_credential_audit (id, action, actor, credential_id, provider, \
         config_version, harness, node_id, at) VALUES \
         ('01900000-0000-7000-8000-000000002005', 'create', 'human', '{credential}', \
          'anthropic', 1, NULL, NULL, {})",
        ts(42)
    ))
    .await;
}

/// A standing job on project `P1` that task `K1` and `P1`'s GitHub source route through
/// (after `seed` and `seed_task_sources`).
pub async fn seed_standing_jobs(raw: &RawDb) {
    let id = "01900000-0000-7000-8000-000000001f01";
    raw.execute(&format!(
        "INSERT INTO standing_jobs (id, project_id, name, instructions, pin_host, pin_harness, \
         enabled, created_at, updated_at) VALUES ('{id}', '{P1}', 'Issue intake', 'Triage.', \
         'mac', 'claude-code', TRUE, {}, {})",
        ts(32),
        ts(32)
    ))
    .await;
    raw.execute(&format!(
        "UPDATE tasks SET standing_job_id = '{id}' WHERE id = '{K1}'"
    ))
    .await;
    raw.execute(&format!(
        "UPDATE project_task_sources SET standing_job_id = '{id}' WHERE project_id = '{P1}'"
    ))
    .await;
}

/// A finding on project `P1` by agent `A1` about task `K1`, with its `posted` event.
pub async fn seed_findings(raw: &RawDb) {
    let id = "01900000-0000-7000-8000-000000001e01";
    raw.execute(&format!(
        "INSERT INTO project_findings (id, project_id, kind, title, body, evidence, paths, \
         symbol, fold_key, task_id, tags, status, pinned, author_agent_id, created_at, \
         updated_at) VALUES ('{id}', '{P1}', 'fact', 'CI needs Box::pin', '', 'test:x', \
         '[\"src/a.rs\"]', 'run', 'src/a.rs#run', '{K1}', '[]', 'open', FALSE, '{A1}', {}, {})",
        ts(31),
        ts(31)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO project_finding_events (finding_id, seq, event, agent_id, at) \
         VALUES ('{id}', 1, 'posted', '{A1}', {})",
        ts(31)
    ))
    .await;
}

/// Task `K1`'s branch hunks, as the push hook sent them.
pub async fn seed_branch_hunks(raw: &RawDb) {
    raw.execute(&format!(
        "INSERT INTO task_branch_hunks (task_id, branch, head, source, hunks, observed_at, \
         updated_at) VALUES ('{K1}', 'feat/x', '{}', 'hook', \
         '{{\"files\":[{{\"path\":\"src/a.rs\",\"status\":\"modified\",\"ranges\":[[3,9]]}}],\"truncated\":false}}', \
         {}, {})",
        "a".repeat(40),
        ts(30),
        ts(30)
    ))
    .await;
}

/// Two merges of `acme/web` (one reverting the other), a counted file of the first with a
/// changed line range, two wait episodes of task `K1` (a ready stretch the owner merged,
/// a plan still waiting) and two of its timeline spans.
pub async fn seed_delivery_merges(raw: &RawDb) {
    raw.execute(&format!(
        "INSERT INTO delivery_waits
           (id, task_id, kind, started_at, ended_at, outcome, repo, number)
           VALUES ('01900000-0000-7000-8000-000000002301', '{K1}', 'ready_to_merge', {}, {},
                   'answered', 'acme/web', 7),
                  ('01900000-0000-7000-8000-000000002302', '{K1}', 'plan_approval', {}, NULL,
                   NULL, NULL, NULL)",
        ts(20),
        ts(28),
        ts(21)
    ))
    .await;
    raw.execute(&format!(
        r#"INSERT INTO delivery_merges
           (project_id, repo, number, title, merge_sha, merged_at, merged_by_kind, is_release,
            is_revert, reverts_sha, reverts_number, followup_of_number, followup_kind,
            additions, deletions, opened_at)
           VALUES ('{P1}', 'acme/web', 7, 'feat: a', 'abc123', {}, 'ui', FALSE, FALSE, NULL,
                   NULL, NULL, NULL, 12, 3, {}),
                  ('{P1}', 'acme/web', 8, 'Revert "feat: a"', 'def456', {}, 'forge', FALSE,
                   TRUE, 'abc123', 7, 7, 'revert', NULL, NULL, NULL)"#,
        ts(28),
        ts(27),
        ts(29)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO merge_queue_events
           (id, project_id, repo, number, kind, reason, head, at, dedupe_key)
           VALUES ('01900000-0000-7000-8000-000000002501', '{P1}', 'acme/web', 7, 'dequeued',
                   'FAILED_CHECKS', 'abc999', {}, 'acme/web@abc999:dequeued')",
        ts(27)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO delivery_merge_files (repo, number, path, merged_at)
         VALUES ('acme/web', 7, 'src/a.rs', {})",
        ts(28)
    ))
    .await;
    raw.execute(
        "INSERT INTO delivery_merge_hunks (repo, number, path, start_line, end_line)
         VALUES ('acme/web', 7, 'src/a.rs', 3, 9)",
    )
    .await;
    // Task `K1`'s timeline: the plan wait's owner span (still open) and a push.
    raw.execute(&format!(
        "INSERT INTO task_spans (id, task_id, lane, kind, started_at, ended_at, ref, label)
           VALUES ('01900000-0000-7000-8000-000000002401', '{K1}', 'owner', 'plan_approval',
                   {}, NULL, '01900000-0000-7000-8000-000000002302', 'Plan approval'),
                  ('01900000-0000-7000-8000-000000002402', '{K1}', 'push', 'push', {}, {},
                   'acme/web#7@abc123', 'Pushed abc123 to #7')",
        ts(21),
        ts(22),
        ts(22)
    ))
    .await;
}

/// The derived rollup rows of `seed`'s usage record (its "no task" allocation's cell), a
/// task's flow facts and cell, a CI failure episode, the rollup state and autonomy's status snapshot. The archive never exports them, so only a purge needs them.
pub async fn seed_rollups(raw: &RawDb) {
    let stmts = [
        format!(
            "INSERT INTO usage_rollup (cell_key, bucket, session_id, model, billing, task_id, \
             agent_id, project_id, harness, input, output, cache_write, cache_read, \
             cost_micros, alloc_requests, lead_requests, alloc_unpriced, lead_unpriced) \
             VALUES ('2026-11-27T09|{S1}|-|{A1}|{P1}|api|11:claude-code|claude-opus-5-5', \
             '2026-11-27T09', '{S1}', 'claude-opus-5-5', 'api', NULL, '{A1}', '{P1}', \
             'claude-code', 50, 1000, 15, 4500000000, 61728, 1, 1, 0, 0)"
        ),
        format!(
            "INSERT INTO rollup_state (domain, version, cursor, rebuilt_at) \
             VALUES ('usage', 1, {}, {})",
            ts(17),
            ts(40)
        ),
        format!(
            "INSERT INTO task_flow (task_id, project_id, created_at, done_at) \
             VALUES ('{TK0}', '{P1}', {}, {})",
            ts(1),
            ts(5)
        ),
        format!(
            "INSERT INTO task_flow_rollup (cell_key, bucket, project_id, stage, completed_n, \
             completed_micros) \
             VALUES ('2026-11-27T09|{P1}|cycle_time', '2026-11-27T09', '{P1}', 'cycle_time', \
             1, 240000000)"
        ),
        format!(
            "INSERT INTO ci_episodes (id, task_id, repo, pr_number, head_sha, started_at, \
             recovered_at) \
             VALUES ('0190a000-0000-7000-8000-0000000000e1', '{TK0}', 'acme/web', 7, 'aaa', \
             {}, {})",
            ts(6),
            ts(7)
        ),
        format!(
            "INSERT INTO autonomy_snapshots (computed_at, payload) VALUES ({}, '{{}}')",
            ts(8)
        ),
    ];
    for s in stmts {
        raw.execute(&s).await;
    }
}

/// Rows in the webhook tables, the UI sessions, the rate buckets and the owner grants (skipped by the archive,
/// so not in `seed_forge`).
pub async fn seed_webhooks(raw: &RawDb) {
    let stmts = [
        format!(
            "INSERT INTO forge_webhook_deliveries (forge, host, delivery_id, received_at, \
             claimed_at, state) VALUES ('github', 'github.com', 'd-1', {}, {}, 'done')",
            ts(30),
            ts(30)
        ),
        format!(
            "INSERT INTO forge_webhook_health (forge, host, source, day, accepted, updated_at) \
             VALUES ('github', 'github.com', '7', '2026-11-28', 1, {})",
            ts(30)
        ),
        format!(
            "INSERT INTO ui_sessions (id, identity, realm, csrf, created_at, last_seen, \
             expires_at) VALUES ('{}', 'admin', 'realm', 'csrf', {}, {}, {})",
            "ab".repeat(32),
            ts(30),
            ts(30),
            ts(59)
        ),
        "INSERT INTO rate_buckets (limiter, key, tokens, at_ms, granted) \
         VALUES ('ui_login', '203.0.113.5', 9.0, 1795770000000, TRUE)"
            .to_string(),
        "INSERT INTO engine_patch_drift (day, field, event, patched) \
         VALUES ('2026-11-28', 'state', 'pull_request', 1)"
            .to_string(),
        format!(
            "INSERT INTO admin_grants (id, purpose, device_hash, user_code_hash, host, state, \
             created_at, expires_at) VALUES ('{}', 'move', 'dh', 'uh', 'mac', 'pending', {}, {})",
            "0190a000-0000-7000-8000-000000000001",
            ts(30),
            ts(59)
        ),
    ];
    for s in stmts {
        raw.execute(&s).await;
    }
}

/// Rows in the config snapshot and extension registry tables, all linked within scope.
pub async fn seed_registry(raw: &RawDb) {
    let blob = "registry-fixture-blob";
    let snapshot = "01900000-0000-7000-8000-000000002501";
    let registry = "01900000-0000-7000-8000-000000002502";
    raw.execute(&format!(
        "INSERT INTO config_blobs (sha, content, size, created_at) \
         VALUES ('{blob}', '', 0, {})",
        ts(40)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO config_snapshots (id, project_id, commit_sha, path, blob_sha, parsed_json, \
         state, created_at) VALUES ('{snapshot}', '{P1}', '{}', 'axle.toml', '{blob}', \
         '{{}}', 'ready', {})",
        "a".repeat(40),
        ts(40)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO snapshot_files (snapshot_id, path, blob_sha) \
         VALUES ('{snapshot}', 'axle.toml', '{blob}')"
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO pending_changes (id, kind, subject, snapshot_id, state, created_at) \
         VALUES ('01900000-0000-7000-8000-000000002503', 'setting', 'registry-fixture', \
         '{snapshot}', 'open', {})",
        ts(41)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO extension_registries (id, forge, host, repo, commit_sha, state, \
         created_at, updated_at) VALUES ('{registry}', 'github', 'github.com', \
         'acme/extensions', '{}', 'active', {}, {})",
        "b".repeat(40),
        ts(42),
        ts(42)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO extension_approvals (project_id, registry_id, name, version, checksum, \
         mode, state, created_at, updated_at) VALUES ('{P1}', '{registry}', 'fixture', '1', \
         'sha256:fixture', 'shadow', 'approved', {}, {})",
        ts(43),
        ts(43)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO event_sinks (project_id, registry_id, name, cursor_seq, created_at, \
         updated_at) VALUES ('{P1}', '{registry}', 'fixture', 0, {}, {})",
        ts(43),
        ts(43)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO extension_audit (id, project_id, registry_id, extension_name, action, \
         outcome, actor, created_at) VALUES ('01900000-0000-7000-8000-000000002504', '{P1}', \
         '{registry}', 'fixture', 'install', 'ok', 'test', {})",
        ts(44)
    ))
    .await;
    raw.execute(&format!(
        "INSERT INTO config_bindings (repo_id, repo, branch, trust_merges, created_at, \
         updated_at) VALUES (9, 'acme/workspace', 'main', FALSE, {}, {})",
        ts(45),
        ts(45)
    ))
    .await;
}
