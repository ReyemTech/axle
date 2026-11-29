# Plan: delegations (subagent dispatches, liveness, heartbeats, where they show)

Spec: `docs/superpowers/specs/2026-11-29-delegations-design.md`.

## Step 1: store, hook capture, liveness, lease renewal (#38)

1. Migration `202611290304_delegations` (SQLite and Postgres): `delegations`, unique
   `(session_id, call_id)` and partial unique `(session_id, harness_agent_id)`, task index.
2. Store area `delegations` (`src/store/delegations.rs`, `src/store/{sqlite,postgres}/
   delegations.rs`; trait block in `src/store/mod.rs`, delegates in both `mod.rs`,
   `tests/common/pausing_store.rs`): `record_delegation`, `delegation_activity`,
   `mark_delegations_lost`, `list_delegations`; `quiet` computed at read time. Locks: MERGE_LOCK,
   the per-session delegation lock, then TASK_LOCK where a task is linked. Project merges and
   agent folds move the rows (`projects.rs`, both backends).
   Tests (`tests/store_delegations.rs`, `store_matrix!`): task linking by full and short id
   and the only-claimed fallback; launch pairing by call id; id-less launches pairing with the
   attached row (background, and Stop before Post); attach, bump and finish; quiet at read
   time; lost and revival; a corrected guess moving the done state; one subagent id per
   delegation under concurrent reports; merge following.
3. Service `src/service/delegations.rs`: `HookActivity`, brief cut to 64 KB, task hints from
   the brief. Unit tests for hints, cuts and labels.
4. `/v1/activity` (`src/http/v1.rs`): `touch_tool_call` + `renew_by_heartbeat`, then the
   service. Test (`tests/http_v1.rs`): leases kept past the idle cap, the full dispatch
   sequence, brief cap, 403.
5. Hook (`src/hook/mod.rs`, `src/main.rs`): `pre-tool-use`, `subagent-start`,
   `subagent-stop`; activity report from every hook but SessionEnd and Notification, fail-open.
   Tests (`tests/hook.rs`): the real binary through a dispatch to SubagentStop, printing
   nothing; fail-open on no session, dead server, bad input.
6. Install (`src/install/claude_code.rs`): PreToolUse (`Agent|Task`), SubagentStart,
   SubagentStop; `tests/install_claude_code.rs` and the re-blessed goldens.
7. Docs: `architecture.md`, `configuration.md`, `http-api.md`, `cli.md`,
   `harnesses/claude-code.md`, the spec.

## Step 2: resume block, task page, Overview, MCP (#44)

1. Migration `202611290425_session_tools` (both dialects): one row per session, its last
   hook-reported tool.
2. Store: `DelegationQuery` gains `agent` and `newest`; `get_delegation`,
   `record_session_tool`, `session_tools` (same files as step 1). Test
   (`reads_by_agent_newest_and_id_and_session_tools`): filters, newest-but-oldest-first,
   get and its read-time status, a newer tool replacing an older one and never the reverse.
3. Service: `for_resume` (lost, quiet, active, done; newest first; at most 5), `resumed`;
   `record` stores the session's last tool.
4. `/v1/resume`: `source` marks lost first; `delegations` and `delegations_total` per task.
   Test (`resume_lists_delegations_lost_first`): ordering, cap and total, lost marking.
5. Hook: sends `source`; `delegation_lines` in the resume block (framed, re-dispatch line,
   "and N more"). Tests: unit test of framing, defusing and the cap; `tests/hook.rs`
   end to end after a compaction.
6. MCP (`src/mcp/delegations.rs`, two `#[tool]`s in `src/mcp/tools.rs`): `delegation_list`,
   `delegation_get`, brief framed. Tests (`tests/mcp_tools.rs`): defaults and filters,
   framing, a forged frame defused, errors; tool count 21.
7. UI: task page Delegations section (`src/ui/task_page.rs`, `templates/task.html`), chip
   styles (`static/app.css`); Overview activity line (`src/ui/views.rs`,
   `templates/_overview_panel.html`). Tests (`tests/ui/delegations.rs`): one chip per status
   with its word, escaping, the lost hint; the activity line with and without a tool.
8. Docs: `mcp-tools.md`, `web-ui.md`, `http-api.md`, `harnesses/claude-code.md`,
   `architecture.md`, `configuration.md`, tool counts (`AGENTS.md`, `README.md`,
   `docs/README.md`, `harnesses/codex.md`, `harnesses/opencode.md`), the spec.
9. `cargo fmt --check`, clippy with `pg-tests`, the full `cargo test --features pg-tests`.

## Step 3: stalled work in Needs you (this PR)

1. Migration `202611290508_stall_dismissals` (both dialects): one row per dismissed
   delegation or task.
2. Store (delegations area, same files as step 1): `open_delegations`, `release_delegation`,
   `dismiss_stall`, `stall_dismissals`; `StallKind`, `StallDismissal`. Test
   (`open_delegations_release_and_stall_dismissals`): open only, status at read time, release
   once, a later dismissal replacing an earlier one and never the reverse.
3. Settings (`src/settings.rs`): `work.stall_minutes` enforced, `stall_minutes()`.
   `tests/ui_settings.rs` no longer lists it as coming later.
4. Service `src/service/stalls.rs`: `stalls` (per-project minutes, task activity from session,
   events and posts, dismissals), `redispatch`, `release`. Tests (`tests/stalls.rs`,
   `store_matrix!`): project override and default; task activity from a post and from the
   session; only claimed tasks; dismissal lasting until new activity; re-dispatch note (human,
   high, thread or agent, no agent text); release of both kinds.
5. UI: `Need::Stalled` cards (`src/ui/needs.rs`, `templates/_needs_you.html`), the three
   actions (`src/ui/actions.rs`, routes in `src/ui/mod.rs`). Test (`tests/ui/stalls.rs`): the
   cards after the threshold, escaping, which actions each kind offers, CSRF refusal, dismiss,
   re-dispatch, release, unknown kind.
6. Docs: `web-ui.md`, `configuration.md`, the spec, this plan.
7. `cargo fmt --check`, clippy with `pg-tests`, the full `cargo test --features pg-tests`.
