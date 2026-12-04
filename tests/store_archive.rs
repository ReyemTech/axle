//! The `axl move` archive at store level: every migrated table has a decision, a rich
//! dataset round-trips exactly between and within backends (SQLite to Postgres, Postgres to
//! SQLite, same to same), counters move past imported seqs, and an import that conflicts or
//! is cut short commits nothing.

#[macro_use]
mod common;

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use axle::archive::{ArchiveReader, LineReader};
use axle::domain::{ProjectId, TaskId};
use axle::settings::SettingScope;
use axle::store::archive::{
    ArchiveFault, ArchiveRow, ArchiveSink, ArchiveSnapshot, ArchiveSource, Decision, ImportOutcome,
    ImportPlan, MergeOptions, TABLES, exported_tables, table_spec,
};
use axle::store::{Store, StoreError, StoreResult};
use common::RawDb;
use time::macros::datetime;

type Cleanup = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

struct Db {
    store: Arc<dyn Store>,
    raw: RawDb,
    cleanup: Cleanup,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Sqlite,
    #[cfg(feature = "pg-tests")]
    Postgres,
}

async fn open(kind: Kind) -> Db {
    match kind {
        Kind::Sqlite => {
            let (store, file) = common::sqlite_store().await;
            let raw = RawDb::sqlite(&file).await;
            let closing = raw.clone();
            Db {
                store,
                raw,
                cleanup: Box::new(move || {
                    Box::pin(async move {
                        closing.close().await;
                        drop(file);
                    })
                }),
            }
        }
        #[cfg(feature = "pg-tests")]
        Kind::Postgres => {
            let (store, schema) = common::pg_store().await;
            let raw = RawDb::Postgres(schema.pool().await);
            let closing = raw.clone();
            Db {
                store,
                raw,
                cleanup: Box::new(move || {
                    Box::pin(async move {
                        closing.close().await;
                        schema.drop().await;
                    })
                }),
            }
        }
    }
}

/// Runs `body` on two fresh stores, cleaning both up even if it panics.
async fn with_two<F, Fut>(a: Kind, b: Kind, body: F)
where
    F: FnOnce(Arc<dyn Store>, RawDb, Arc<dyn Store>, RawDb) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (x, y) = (open(a).await, open(b).await);
    let outcome = common::catch_body(body(
        x.store.clone(),
        x.raw.clone(),
        y.store.clone(),
        y.raw.clone(),
    ))
    .await;
    drop((x.store, y.store));
    (x.cleanup)().await;
    (y.cleanup)().await;
    common::resume(outcome);
}

#[derive(Default)]
struct VecSink {
    snapshot: Option<ArchiveSnapshot>,
    rows: Vec<(String, ArchiveRow)>,
}

#[async_trait]
impl ArchiveSink for VecSink {
    async fn begin(&mut self, snapshot: &ArchiveSnapshot) -> StoreResult<()> {
        self.snapshot = Some(snapshot.clone());
        Ok(())
    }
    async fn row(&mut self, table: &'static str, row: ArchiveRow) -> StoreResult<()> {
        self.rows.push((table.to_string(), row));
        Ok(())
    }
}

struct VecSource(std::vec::IntoIter<(String, ArchiveRow)>);

#[async_trait]
impl ArchiveSource for VecSource {
    async fn next_row(&mut self) -> StoreResult<Option<(String, ArchiveRow)>> {
        Ok(self.0.next())
    }
}

async fn export(store: &dyn Store) -> VecSink {
    let mut sink = VecSink::default();
    store.archive_export(&mut sink).await.expect("export");
    sink
}

fn plan(outbox_seq: i64) -> ImportPlan {
    ImportPlan {
        outbox_seq,
        require_empty: true,
        merge: None,
    }
}

async fn import(
    store: &dyn Store,
    sink: &VecSink,
    plan: &ImportPlan,
) -> StoreResult<ImportOutcome> {
    store
        .archive_import(plan, &mut VecSource(sink.rows.clone().into_iter()))
        .await
}

/// Rows per table, each table's rows sorted, so backends' NULL ordering does not matter.
fn by_table(rows: &[(String, ArchiveRow)]) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (t, r) in rows {
        out.entry(t.clone())
            .or_default()
            .push(serde_json::to_string(r).unwrap());
    }
    for v in out.values_mut() {
        v.sort();
    }
    out
}

// ---------------------------------------------------------------- the dataset

const P1: &str = "01900000-0000-7000-8000-000000000001";
const P2: &str = "01900000-0000-7000-8000-000000000002";
const TK0: &str = "01900000-0000-7000-8000-000000000101";
const TK1: &str = "01900000-0000-7000-8000-000000000102";
const A1: &str = "01900000-0000-7000-8000-000000000201";
const A2: &str = "01900000-0000-7000-8000-000000000202";
const A3: &str = "01900000-0000-7000-8000-000000000203";
const S1: &str = "01900000-0000-7000-8000-000000000301";
const S2: &str = "01900000-0000-7000-8000-000000000302";
const K1: &str = "01900000-0000-7000-8000-000000000401";
const K2: &str = "01900000-0000-7000-8000-000000000402";
const K3: &str = "01900000-0000-7000-8000-000000000403";
const M1: &str = "01900000-0000-7000-8000-000000000501";
const M2: &str = "01900000-0000-7000-8000-000000000502";
const M3: &str = "01900000-0000-7000-8000-000000000503";
const U1: &str = "01900000-0000-7000-8000-000000000601";
const R1: &str = "01900000-0000-7000-8000-000000000701";
const DG1: &str = "01900000-0000-7000-8000-000000000e01";
const DG2: &str = "01900000-0000-7000-8000-000000000e02";
const HF1: &str = "01900000-0000-7000-8000-000000000f01";
const HF2: &str = "01900000-0000-7000-8000-000000000f02";

fn ts(min: u32) -> String {
    format!("'2026-11-27T09:{min:02}:00.123456Z'")
}

/// Rows in every exported table, written with inline literals both backends accept: a
/// project folded into another (and its agent folded too), a parent task with a subtask
/// that waits on a later task, a plan, a quick-reply question, settings overrides with
/// their history, usage with allocations, wake data and delivery rows. Plus rows in tables
/// that must not travel.
async fn seed(raw: &RawDb) {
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

async fn seed_store(store: &dyn Store, raw: &RawDb) {
    seed(raw).await;
    for kind in ["TaskChanged", "MessageCreated", "TaskChanged"] {
        store
            .insert_outbox(
                kind,
                None,
                &serde_json::json!({}),
                datetime!(2026-11-27 9:30 UTC),
            )
            .await
            .unwrap();
    }
}

// ---------------------------------------------------------------- coverage

/// Every table the migrations create has an export decision, and every exported table's
/// columns match the spec exactly: a new table or column without a decision fails here.
async fn coverage(store: Arc<dyn Store>) {
    let schema = store.archive_schema().await.unwrap();
    let undecided: Vec<&String> = schema
        .tables
        .keys()
        .filter(|t| table_spec(t).is_none())
        .collect();
    assert!(
        undecided.is_empty(),
        "tables without an export decision in src/store/archive.rs TABLES: {undecided:?}"
    );
    for spec in TABLES {
        let Decision::Export(e) = spec.decision else {
            continue;
        };
        let mut have: Vec<&str> = schema
            .tables
            .get(spec.name)
            .unwrap_or_else(|| panic!("exported table {} is not in the schema", spec.name))
            .iter()
            .map(String::as_str)
            // `scope_id` is implicit: export leaves it out, import takes the target's.
            .filter(|c| !e.generated.contains(c) && *c != "scope_id")
            .collect();
        let mut want: Vec<&str> = e.columns.iter().map(|(c, _)| *c).collect();
        have.sort_unstable();
        want.sort_unstable();
        assert_eq!(
            have, want,
            "{}: the archive spec's columns differ from the migrated schema",
            spec.name
        );
    }
    assert!(!schema.migrations.is_empty());
}

store_matrix!(
    every_table_has_a_decision,
    |store: Arc<dyn Store>| async move {
        coverage(store).await;
    }
);

// ---------------------------------------------------------------- round trip

async fn round_trip(src: Arc<dyn Store>, src_raw: RawDb, dst: Arc<dyn Store>, dst_raw: RawDb) {
    seed_store(&*src, &src_raw).await;
    let first = export(&*src).await;
    let snapshot = first.snapshot.clone().unwrap();
    assert_eq!(snapshot.outbox_seq, 3);
    assert_eq!(
        snapshot.counts.values().sum::<u64>() as usize,
        first.rows.len()
    );
    for (table, _) in exported_tables() {
        assert!(
            snapshot.counts[table] > 0,
            "the dataset leaves {table} empty; seed it"
        );
    }
    assert!(
        !first
            .rows
            .iter()
            .any(|(t, _)| t == "enrollments" || t == "github_cache")
    );

    let outcome = import(&*dst, &first, &plan(snapshot.outbox_seq))
        .await
        .unwrap();
    assert_eq!(outcome, ImportOutcome::Imported(snapshot.counts.clone()));
    assert_eq!(dst.archive_counts().await.unwrap(), snapshot.counts);

    // Exactly the same rows, ids, timestamps and history.
    let second = export(&*dst).await;
    // The one change an import makes: the running delegation arrives `lost`.
    let mut expected = first.rows.clone();
    for (table, row) in &mut expected {
        axle::store::archive::adjust_on_import(table, row);
    }
    assert_eq!(by_table(&second.rows), by_table(&expected));
    let statuses: BTreeMap<String, String> = second
        .rows
        .iter()
        .filter(|(t, _)| t == "delegations")
        .map(|(_, r)| {
            (
                r["id"].as_str().unwrap().into(),
                r["status"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(statuses[DG1], "lost");
    assert_eq!(statuses[DG2], "done");
    let dg1 = second
        .rows
        .iter()
        .find(|(_, r)| r.get("id").and_then(|v| v.as_str()) == Some(DG1));
    assert_eq!(dg1.unwrap().1["harness_agent_id"], "agent-a1");
    assert_eq!(dg1.unwrap().1["output_path"], "/tmp/out-1.txt");

    // And the same through Store reads.
    for id in [K1, K2, K3] {
        let id: TaskId = id.parse().unwrap();
        assert_eq!(
            format!("{:?}", src.get_task(id).await.unwrap()),
            format!("{:?}", dst.get_task(id).await.unwrap())
        );
        assert_eq!(
            format!("{:?}", src.task_events(id).await.unwrap()),
            format!("{:?}", dst.task_events(id).await.unwrap())
        );
    }
    let k2 = dst.get_task(K2.parse().unwrap()).await.unwrap().unwrap();
    assert_eq!(k2.parent_id, Some(K1.parse().unwrap()));
    assert_eq!(
        format!("{:?}", src.list_projects().await.unwrap()),
        format!("{:?}", dst.list_projects().await.unwrap())
    );
    let p2: ProjectId = P2.parse().unwrap();
    assert_eq!(
        format!("{:?}", src.get_project(p2).await.unwrap()),
        format!("{:?}", dst.get_project(p2).await.unwrap())
    );
    assert_eq!(
        format!("{:?}", src.list_agents(100).await.unwrap()),
        format!("{:?}", dst.list_agents(100).await.unwrap())
    );
    assert_eq!(
        format!("{:?}", src.list_tokens().await.unwrap()),
        format!("{:?}", dst.list_tokens().await.unwrap())
    );
    assert_eq!(
        format!("{:?}", src.all_settings().await.unwrap()),
        format!("{:?}", dst.all_settings().await.unwrap())
    );
    assert_eq!(
        format!(
            "{:?}",
            src.setting_events(SettingScope::User, 50).await.unwrap()
        ),
        format!(
            "{:?}",
            dst.setting_events(SettingScope::User, 50).await.unwrap()
        )
    );
    assert_eq!(
        format!("{:?}", src.list_messages(None, None, 50).await.unwrap()),
        format!("{:?}", dst.list_messages(None, None, 50).await.unwrap())
    );
    assert_eq!(
        format!("{:?}", src.task_prs(&[K3.parse().unwrap()]).await.unwrap()),
        format!("{:?}", dst.task_prs(&[K3.parse().unwrap()]).await.unwrap())
    );
    assert_eq!(
        src.pending_pr_merge(K3.parse().unwrap()).await.unwrap(),
        dst.pending_pr_merge(K3.parse().unwrap()).await.unwrap(),
    );
    // Search still finds imported messages (SQLite's FTS index is rebuilt by its triggers).
    assert_eq!(
        dst.search_messages("ship", None, 10).await.unwrap().len(),
        src.search_messages("ship", None, 10).await.unwrap().len()
    );

    // Counters moved past the imported maximum: new rows do not collide.
    dst_raw
        .execute(&format!(
            "INSERT INTO messages (id, to_kind, to_id, body, importance, created_at, kind) \
             VALUES ('01900000-0000-7000-8000-000000000c01', 'project', '{P1}', 'after', \
             'normal', {}, 'message')",
            ts(50)
        ))
        .await;
    assert_eq!(
        dst_raw
            .count("SELECT seq FROM messages WHERE id = '01900000-0000-7000-8000-000000000c01'")
            .await,
        4
    );
    dst_raw
        .execute(&format!(
            "INSERT INTO setting_events (scope, key, value, previous, at, actor) VALUES \
             ('user', 'k', NULL, NULL, {}, 'human')",
            ts(50)
        ))
        .await;
    assert_eq!(
        dst_raw.count("SELECT MAX(seq) FROM setting_events").await,
        4
    );
    dst.insert_outbox(
        "TaskChanged",
        None,
        &serde_json::json!({}),
        datetime!(2026-11-27 10:00 UTC),
    )
    .await
    .unwrap();
    assert_eq!(dst_raw.count("SELECT MAX(seq) FROM outbox").await, 4);
    assert_eq!(dst_raw.count("SELECT COUNT(*) FROM outbox").await, 1);
}

// ---------------------------------------------------------------- refusals

/// Counts in every exported table, for "nothing changed" checks.
async fn all_counts(store: &dyn Store) -> BTreeMap<String, u64> {
    store.archive_counts().await.unwrap()
}

async fn refuses_non_empty(src: Arc<dyn Store>, src_raw: RawDb, dst: Arc<dyn Store>, _: RawDb) {
    seed_store(&*src, &src_raw).await;
    let archive = export(&*src).await;
    dst.upsert_project(
        "github.com/acme/other",
        "Other",
        datetime!(2026-11-27 9:00 UTC),
    )
    .await
    .unwrap();
    let before = all_counts(&*dst).await;
    let outcome = import(&*dst, &archive, &plan(3)).await.unwrap();
    let ImportOutcome::NotEmpty(blocking) = outcome else {
        panic!("a target with a project must be refused: {outcome:?}");
    };
    assert_eq!(blocking, BTreeMap::from([("projects".to_string(), 1)]));
    assert_eq!(all_counts(&*dst).await, before);
}

/// A conflicting row aborts the whole import with an error naming the table and key, and
/// rolls everything back. The emptiness check is bypassed so the conflict is reached.
async fn conflict_rolls_back(
    src: Arc<dyn Store>,
    src_raw: RawDb,
    dst: Arc<dyn Store>,
    dst_raw: RawDb,
) {
    seed_store(&*src, &src_raw).await;
    let archive = export(&*src).await;
    // Same project key as P1 under another id: a natural-key clash, after other rows of
    // the archive would already have been inserted had they come first.
    dst_raw
        .execute(&format!(
            "INSERT INTO projects (id, key, display_name, created_at) VALUES \
             ('01900000-0000-7000-8000-00000000ff01', 'local/mac/web', 'clash', {})",
            ts(0)
        ))
        .await;
    let before = all_counts(&*dst).await;
    let err = dst
        .archive_import(
            &ImportPlan {
                outbox_seq: 3,
                require_empty: false,
                merge: None,
            },
            &mut VecSource(archive.rows.clone().into_iter()),
        )
        .await
        .unwrap_err();
    match &err {
        StoreError::Archive(ArchiveFault::Conflict { table, key, .. }) => {
            assert_eq!(table, "projects");
            assert_eq!(key, &format!("id={P2}"));
        }
        other => panic!("expected a conflict, got {other:?}"),
    }
    assert!(err.to_string().contains("projects"), "{err}");
    assert_eq!(
        all_counts(&*dst).await,
        before,
        "nothing of the import may remain"
    );
    assert_eq!(dst_raw.count("SELECT COUNT(*) FROM projects").await, 1);

    // A token hash already on the target (tokens are allowed there) is a conflict too.
    let clean_before = all_counts(&*dst).await;
    dst_raw.execute("DELETE FROM projects").await;
    dst_raw
        .execute(&format!(
            "INSERT INTO tokens (id, label, hash, created_at) VALUES \
             ('01900000-0000-7000-8000-00000000ff02', 'mine', 'hash-1', {})",
            ts(0)
        ))
        .await;
    let err = import(&*dst, &archive, &plan(3)).await.unwrap_err();
    match &err {
        StoreError::Archive(ArchiveFault::Conflict { table, key, .. }) => {
            assert_eq!(table, "tokens");
            assert_eq!(key, &format!("id={TK1}"));
        }
        other => panic!("expected a token conflict, got {other:?}"),
    }
    let mut after = all_counts(&*dst).await;
    assert_eq!(after.remove("tokens"), Some(1));
    assert!(
        after.values().all(|n| *n == 0),
        "{after:?} {clean_before:?}"
    );
}

/// An archive cut short (no end line) is refused inside the transaction.
async fn truncated_rolls_back(src: Arc<dyn Store>, src_raw: RawDb, dst: Arc<dyn Store>, _: RawDb) {
    seed_store(&*src, &src_raw).await;
    let (tx, mut rx) = tokio::sync::mpsc::channel(1024);
    let mut sink = axle::archive::ChannelSink::new(tx, "test", datetime!(2026-11-27 10:00 UTC));
    let exporter = src.clone();
    let task = tokio::spawn(async move {
        exporter.archive_export(&mut sink).await.unwrap();
        // No `finish`: the end line never comes.
        drop(sink);
    });
    let mut chunks = Vec::new();
    while let Some(c) = rx.recv().await {
        chunks.push(c);
    }
    task.await.unwrap();
    let stream = futures_util::stream::iter(chunks);
    let mut lines = LineReader::new(stream);
    let manifest = lines.manifest().await.unwrap();
    assert_eq!(manifest.outbox_seq, 3);
    assert!(manifest.token_hashes_included);
    assert!(manifest.excluded.contains_key("enrollments"));
    let mut source = ArchiveReader::new(lines, manifest);
    let err = dst.archive_import(&plan(3), &mut source).await.unwrap_err();
    assert!(err.to_string().contains("truncated"), "{err}");
    assert!(all_counts(&*dst).await.values().all(|n| *n == 0));
}

// ---------------------------------------------------------------- races

/// A one-project archive row with id and key of its own.
fn project_row(n: u32) -> (String, ArchiveRow) {
    let row = serde_json::json!({
        "id": format!("01900000-0000-7000-8000-0000000d{n:04}"),
        "key": format!("github.com/acme/race-{n}"),
        "display_name": format!("Race {n}"),
        "created_at": "2026-11-27T09:00:00.000000Z",
        "local_host": null, "local_folder": null, "adopt_key": null, "merged_into": null,
    });
    let serde_json::Value::Object(row) = row else {
        unreachable!()
    };
    ("projects".to_string(), row)
}

/// Yields its rows, says so once the first is out (the import holds its locks by then),
/// then waits `hold` before reporting the end, keeping the import's transaction open.
struct SlowSource {
    rows: std::vec::IntoIter<(String, ArchiveRow)>,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    hold: std::time::Duration,
}

#[async_trait]
impl ArchiveSource for SlowSource {
    async fn next_row(&mut self) -> StoreResult<Option<(String, ArchiveRow)>> {
        if let Some(row) = self.rows.next() {
            return Ok(Some(row));
        }
        if let Some(tx) = self.started.take() {
            let _ = tx.send(());
        }
        tokio::time::sleep(self.hold).await;
        Ok(None)
    }
}

fn slow(n: u32, hold_ms: u64) -> (SlowSource, tokio::sync::oneshot::Receiver<()>) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    (
        SlowSource {
            rows: vec![project_row(n)].into_iter(),
            started: Some(tx),
            hold: std::time::Duration::from_millis(hold_ms),
        },
        rx,
    )
}

// Two imports with disjoint keys into one empty target: the second waits for the first to
// commit, then finds the target not empty. They never both land.
store_matrix!(
    concurrent_imports_one_wins,
    |store: Arc<dyn Store>| async move {
        let (mut first, started) = slow(1, 400);
        let a = store.clone();
        let one = tokio::spawn(async move { a.archive_import(&plan(0), &mut first).await });
        started.await.unwrap();
        let (mut second, _started) = slow(2, 0);
        let two = store.archive_import(&plan(0), &mut second).await.unwrap();
        let one = one.await.unwrap().unwrap();
        assert!(matches!(one, ImportOutcome::Imported(_)), "{one:?}");
        assert_eq!(
            two,
            ImportOutcome::NotEmpty(BTreeMap::from([("projects".to_string(), 1)]))
        );
        let projects = store.list_projects().await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].key, "github.com/acme/race-1");
    }
);

// A normal write racing an import waits until the import commits, so it lands after it
// (a write that commits before the import's locks makes the import refuse; see
// `refuses_non_empty`).
store_matrix!(
    write_during_import_lands_after,
    |store: Arc<dyn Store>| async move {
        let (mut source, started) = slow(1, 400);
        let a = store.clone();
        let import = tokio::spawn(async move { a.archive_import(&plan(0), &mut source).await });
        started.await.unwrap();
        let b = store.clone();
        let write = tokio::spawn(async move {
            b.upsert_project(
                "github.com/acme/late",
                "Late",
                datetime!(2026-11-27 9:00 UTC),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(!write.is_finished(), "the write must wait for the import");
        assert!(!import.is_finished());
        let outcome = import.await.unwrap().unwrap();
        assert!(matches!(outcome, ImportOutcome::Imported(_)), "{outcome:?}");
        write.await.unwrap().unwrap();
        let keys: Vec<String> = store
            .list_projects()
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.key)
            .collect();
        assert_eq!(keys, ["github.com/acme/late", "github.com/acme/race-1"]);
    }
);

/// An empty server exports a manifest whose counts are all zero, and imports into another
/// empty server with nothing written.
async fn empty_round_trip(src: Arc<dyn Store>, _: RawDb, dst: Arc<dyn Store>, dst_raw: RawDb) {
    let archive = export(&*src).await;
    assert!(archive.rows.is_empty());
    let snap = archive.snapshot.clone().unwrap();
    assert!(snap.counts.values().all(|n| *n == 0));
    assert_eq!(snap.outbox_seq, 0);
    assert!(!snap.migrations.is_empty());
    let outcome = import(&*dst, &archive, &plan(snap.outbox_seq))
        .await
        .unwrap();
    assert_eq!(outcome, ImportOutcome::Imported(snap.counts.clone()));
    assert!(all_counts(&*dst).await.values().all(|n| *n == 0));
    // No counter was touched: the first new rows start at 1.
    dst.insert_outbox(
        "TaskChanged",
        None,
        &serde_json::json!({}),
        datetime!(2026-11-27 10:00 UTC),
    )
    .await
    .unwrap();
    assert_eq!(dst_raw.count("SELECT MAX(seq) FROM outbox").await, 1);
    dst_raw
        .execute(&format!(
            "INSERT INTO messages (id, to_kind, body, importance, created_at, kind) VALUES \
             ('01900000-0000-7000-8000-000000000f01', 'human', 'first', 'normal', {}, \
             'message')",
            ts(50)
        ))
        .await;
    assert_eq!(dst_raw.count("SELECT MAX(seq) FROM messages").await, 1);
}

/// Runs a two-store test on every backend pair: SQLite to SQLite always; with `pg-tests`
/// also Postgres to Postgres and both cross directions.
macro_rules! pair_matrix {
    ($module:ident, $body:ident) => {
        mod $module {
            use super::*;

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite_to_sqlite() {
                with_two(Kind::Sqlite, Kind::Sqlite, super::$body).await;
            }

            #[cfg(feature = "pg-tests")]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres_to_postgres() {
                with_two(Kind::Postgres, Kind::Postgres, super::$body).await;
            }

            #[cfg(feature = "pg-tests")]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite_to_postgres() {
                with_two(Kind::Sqlite, Kind::Postgres, super::$body).await;
            }

            #[cfg(feature = "pg-tests")]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres_to_sqlite() {
                with_two(Kind::Postgres, Kind::Sqlite, super::$body).await;
            }
        }
    };
}

/// The whole dataset merged into a target that already holds the same project (by key), the
/// same machine token (by hash), the same agent, an older value of one setting, the same
/// usage line and messages of its own: every table's rows are imported or matched, and the
/// table counts grow by exactly what the merge reports.
async fn merge_round_trip(
    src: Arc<dyn Store>,
    src_raw: RawDb,
    dst: Arc<dyn Store>,
    dst_raw: RawDb,
) {
    seed_store(&*src, &src_raw).await;
    let archive = export(&*src).await;
    let counts = archive.snapshot.clone().unwrap().counts;
    let (tp, tt, ta, ts_) = (
        "01900000-0000-7000-8000-00000000f001",
        "01900000-0000-7000-8000-00000000f101",
        "01900000-0000-7000-8000-00000000f201",
        "01900000-0000-7000-8000-00000000f301",
    );
    for s in [
        format!(
            "INSERT INTO projects (id, key, display_name, created_at) VALUES ('{tp}', \
             'github.com/acme/web', 'Web (target)', {})",
            ts(0)
        ),
        format!(
            "INSERT INTO tokens (id, label, hash, created_at) VALUES ('{tt}', 'mac (target)', \
             'hash-0', {})",
            ts(0)
        ),
        format!(
            "INSERT INTO agents (id, project_id, host, harness, created_at) VALUES ('{ta}', \
             '{tp}', 'mac', 'claude-code', {})",
            ts(0)
        ),
        format!(
            "INSERT INTO sessions (id, agent_id, token_id, started_at, last_heartbeat_at, \
             last_tool_call_at) VALUES ('{ts_}', '{ta}', '{tt}', {}, {}, {})",
            ts(0),
            ts(0),
            ts(0)
        ),
        format!(
            "INSERT INTO messages (id, project_id, to_kind, to_id, body, importance, \
             created_at, kind) VALUES ('01900000-0000-7000-8000-00000000f401', '{tp}', \
             'project', '{tp}', 'target hello', 'normal', {}, 'message')",
            ts(1)
        ),
        format!(
            "INSERT INTO settings (scope, key, value, updated_at, updated_by) VALUES \
             ('user', 'done.auto_ack_days', '2', {}, 'human')",
            ts(1)
        ),
        format!(
            "INSERT INTO usage_records (id, harness, dedupe_key, session_id, agent_id, \
             project_id, token_id, model, input_tokens, output_tokens, cache_write_5m_tokens, \
             cache_write_1h_tokens, cache_read_tokens, reasoning_tokens, billing, parser, \
             occurred_at, received_at) VALUES ('01900000-0000-7000-8000-00000000f501', \
             'claude-code', 'req-1', '{ts_}', '{ta}', '{tp}', '{tt}', 'm', 1, 1, 0, 0, 0, 0, \
             'api', 'p/1', {}, {})",
            ts(1),
            ts(1)
        ),
        format!(
            "INSERT INTO server_settings (id, wake_paused, headless_paused, updated_at) VALUES \
             (1, FALSE, FALSE, {})",
            ts(1)
        ),
    ] {
        dst_raw.execute(&s).await;
    }
    let before = all_counts(&*dst).await;
    let outcome = dst
        .archive_import(
            &ImportPlan {
                outbox_seq: 3,
                require_empty: true,
                merge: Some(MergeOptions {
                    dry_run: false,
                    now: datetime!(2026-11-29 12:00 UTC),
                }),
            },
            &mut VecSource(archive.rows.clone().into_iter()),
        )
        .await
        .unwrap();
    let ImportOutcome::Merged(report) = outcome else {
        panic!("a merge reports as merged: {outcome:?}");
    };
    for (table, sent) in &counts {
        assert_eq!(
            report.imported[table] + report.matched[table],
            *sent,
            "{table}: every archive row is imported or matched"
        );
    }
    let after = all_counts(&*dst).await;
    for (table, n) in &after {
        assert_eq!(
            *n,
            before[table] + report.imported[table] + report.added[table],
            "{table}"
        );
    }
    for (table, n) in [
        ("projects", 1),
        ("tokens", 1),
        ("agents", 1),
        ("settings", 1),
        ("usage_records", 1),
        ("usage_allocations", 2),
        ("server_settings", 1),
    ] {
        assert_eq!(report.matched[table], n, "{table}: {report:?}");
    }
    assert_eq!(report.message_seq_offset, 1);
    assert_eq!(report.added["setting_events"], 1);
    // References follow the folds: the source's session runs as the target's agent under
    // the target's token, its task sits in the target's project, the folded project points
    // at the target's.
    assert_eq!(
        dst_raw
            .count(&format!(
                "SELECT COUNT(*) FROM sessions WHERE id = '{S1}' AND agent_id = '{ta}' AND \
                 token_id = '{tt}'"
            ))
            .await,
        1
    );
    assert_eq!(
        dst_raw
            .count(&format!(
                "SELECT COUNT(*) FROM tasks WHERE id = '{K1}' AND project_id = '{tp}'"
            ))
            .await,
        1
    );
    assert_eq!(
        dst_raw
            .count(&format!(
                "SELECT COUNT(*) FROM projects WHERE id = '{P2}' AND merged_into = '{tp}'"
            ))
            .await,
        1
    );
    assert_eq!(
        dst_raw
            .count(&format!(
                "SELECT COUNT(*) FROM agents WHERE id = '{A2}' AND merged_into = '{ta}'"
            ))
            .await,
        1
    );
    // The source's messages follow the target's, in their own order.
    assert_eq!(
        dst_raw
            .count(&format!("SELECT seq FROM messages WHERE id = '{M1}'"))
            .await,
        2
    );
    // Search still finds them (SQLite's FTS triggers, Postgres's generated column).
    assert_eq!(
        dst.search_messages("ship", None, 10).await.unwrap().len(),
        1
    );
}

pair_matrix!(round_trips, round_trip);
pair_matrix!(merge_round_trips, merge_round_trip);
pair_matrix!(non_empty_targets_refused, refuses_non_empty);
pair_matrix!(conflicts_roll_back, conflict_rolls_back);
pair_matrix!(truncation_rolls_back, truncated_rolls_back);
pair_matrix!(empty_round_trips, empty_round_trip);
pair_matrix!(archive_carries_priority, carries_priority);
pair_matrix!(
    archive_without_priority_imports_normal,
    without_priority_imports_normal
);

// The outbox counter moves past the source's highest seq even when no row moves: SQLite
// through `sqlite_sequence`, Postgres through `setval` on the serial sequence. A target
// whose own outbox is further on keeps its own value.
store_matrix_raw!(
    outbox_counter_moves_past_source_seq,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let empty = export(&*store).await;
        let outcome = import(&*store, &empty, &plan(41)).await.unwrap();
        assert!(matches!(outcome, ImportOutcome::Imported(_)), "{outcome:?}");
        store
            .insert_outbox(
                "TaskChanged",
                None,
                &serde_json::json!({}),
                datetime!(2026-11-27 10:00 UTC),
            )
            .await
            .unwrap();
        assert_eq!(raw.count("SELECT MAX(seq) FROM outbox").await, 42);
        // A lower source seq never moves the counter back (only tokens may be on a target,
        // and the outbox is not counted, so this import is allowed).
        let outcome = import(&*store, &empty, &plan(5)).await.unwrap();
        assert!(matches!(outcome, ImportOutcome::Imported(_)), "{outcome:?}");
        store
            .insert_outbox(
                "TaskChanged",
                None,
                &serde_json::json!({}),
                datetime!(2026-11-27 10:01 UTC),
            )
            .await
            .unwrap();
        assert_eq!(raw.count("SELECT MAX(seq) FROM outbox").await, 43);
    }
);

// ---------------------------------------------------------------- task priority

/// A task's priority is exported and imported as it was.
async fn carries_priority(
    src: Arc<dyn Store>,
    src_raw: RawDb,
    dst: Arc<dyn Store>,
    dst_raw: RawDb,
) {
    seed_store(&*src, &src_raw).await;
    let sink = export(&*src).await;
    let tasks: Vec<&ArchiveRow> = sink
        .rows
        .iter()
        .filter(|(t, _)| t == "tasks")
        .map(|(_, r)| r)
        .collect();
    assert!(
        tasks
            .iter()
            .any(|r| r.get("priority") == Some(&"urgent".into()))
    );
    let seq = sink.snapshot.as_ref().unwrap().outbox_seq;
    import(&*dst, &sink, &plan(seq)).await.expect("import");
    for raw in [&src_raw, &dst_raw] {
        assert_eq!(
            raw.count("SELECT COUNT(*) FROM tasks WHERE priority = 'urgent'")
                .await,
            1
        );
    }
}

/// An archive written before tasks had a priority (no `priority` key) imports as `normal`.
async fn without_priority_imports_normal(
    src: Arc<dyn Store>,
    src_raw: RawDb,
    dst: Arc<dyn Store>,
    dst_raw: RawDb,
) {
    seed_store(&*src, &src_raw).await;
    let mut sink = export(&*src).await;
    for (table, row) in &mut sink.rows {
        if table == "tasks" {
            row.remove("priority");
        }
    }
    let seq = sink.snapshot.as_ref().unwrap().outbox_seq;
    import(&*dst, &sink, &plan(seq)).await.expect("import");
    let tasks = dst_raw.count("SELECT COUNT(*) FROM tasks").await;
    assert!(tasks > 0);
    assert_eq!(
        dst_raw
            .count("SELECT COUNT(*) FROM tasks WHERE priority = 'normal'")
            .await,
        tasks
    );
}

// ---------------------------------------------------------------- scope backfill

/// The last migration before scopes: the backfill test seeds a database migrated this far.
const BEFORE_SCOPES: i64 = 202612040432;

/// A temp copy of `migrations/<backend>/` up to and including `last`, removed on drop.
struct MigrationsUpTo(std::path::PathBuf);

impl MigrationsUpTo {
    fn new(backend: &str, last: i64) -> Self {
        let dir = std::env::temp_dir().join(format!("axl-mig-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("migrations")
            .join(backend);
        for entry in std::fs::read_dir(&src).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let version: i64 = name.split('_').next().unwrap().parse().unwrap();
            if version <= last {
                std::fs::copy(src.join(&name), dir.join(&name)).unwrap();
            }
        }
        Self(dir)
    }
}

impl Drop for MigrationsUpTo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Rows in the five tables `seed` leaves empty, so every scoped table holds one.
async fn seed_rest(raw: &RawDb) {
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

/// After the scope migrations, every row the older database held is in the default scope,
/// every token, enrollment and hook key maps to it, and every token is granted it.
async fn check_backfill(raw: &RawDb) {
    let scope = raw
        .text("SELECT CAST(id AS TEXT) FROM scopes WHERE name = 'default'")
        .await;
    let tables = if raw.is_sqlite() {
        raw.texts(
            "SELECT m.name FROM sqlite_master m WHERE m.type = 'table'
               AND EXISTS (SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'scope_id')
               AND m.name NOT IN ('scope_keys', 'token_grants')",
        )
        .await
    } else {
        raw.texts(
            "SELECT table_name::text FROM information_schema.columns
              WHERE table_schema = current_schema() AND column_name = 'scope_id'
                AND table_name NOT IN ('scope_keys', 'token_grants')",
        )
        .await
    };
    assert_eq!(tables.len(), 44, "{tables:?}");
    for t in &tables {
        let all = raw.count(&format!("SELECT COUNT(*) FROM {t}")).await;
        assert!(all > 0, "{t}: seed a row");
        let elsewhere = raw
            .count(&format!(
                "SELECT COUNT(*) FROM {t} WHERE CAST(scope_id AS TEXT) <> '{scope}'"
            ))
            .await;
        assert_eq!(elsewhere, 0, "{t}: rows outside the default scope");
    }
    let keys = raw
        .texts(&format!(
            "SELECT kind || ':' || hash FROM scope_keys
              WHERE CAST(scope_id AS TEXT) = '{scope}' ORDER BY 1"
        ))
        .await;
    // The revoked token has no key; the live one, the enrollment and the hook do.
    assert_eq!(keys, ["enroll_secret:sh", "hook:hook-1", "token:hash-0"]);
    let granted = raw
        .texts(&format!(
            "SELECT CAST(token_id AS TEXT) FROM token_grants
              WHERE CAST(scope_id AS TEXT) = '{scope}' ORDER BY 1"
        ))
        .await;
    assert_eq!(granted, [TK0, TK1]);
}

#[tokio::test]
async fn migrate_backfills_scope_id() {
    let dir = MigrationsUpTo::new("sqlite", BEFORE_SCOPES);
    let file = common::sqlite_file();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(file.path())
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    sqlx::migrate::Migrator::new(dir.0.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();
    let raw = RawDb::Sqlite(pool.clone());
    seed(&raw).await;
    seed_rest(&raw).await;
    // The store migrates the rest, rebuilds included, with foreign keys clean.
    let store = axle::store::sqlite::SqliteStore::from_pool(pool.clone())
        .await
        .unwrap();
    let broken: Vec<(String,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(broken.is_empty(), "{broken:?}");
    check_backfill(&raw).await;
    // And the store reads what was there.
    assert!(!store.list_tokens().await.unwrap().is_empty());
    raw.close().await;
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn migrate_backfills_scope_id_postgres() {
    let schema = common::pg_bare_schema().await;
    let dir = MigrationsUpTo::new("postgres", BEFORE_SCOPES);
    let path = dir.0.clone();
    let outcome = common::catch_body({
        let options = schema.options();
        async move {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_with(options.clone())
                .await
                .unwrap();
            sqlx::migrate::Migrator::new(path.as_path())
                .await
                .unwrap()
                .run(&pool)
                .await
                .unwrap();
            let raw = RawDb::Postgres(pool.clone());
            seed(&raw).await;
            seed_rest(&raw).await;
            let store = axle::store::postgres::PostgresStore::from_pool(pool.clone())
                .await
                .unwrap();
            check_backfill(&raw).await;
            assert!(!store.list_tokens().await.unwrap().is_empty());
            pool.close().await;
        }
    })
    .await;
    drop(dir);
    schema.drop().await;
    common::resume(outcome);
}

/// A token whose grant of the exported scope was taken away still travels with the rows that
/// reference it (a session's `token_id`), so the archive restores; it arrives revoked, so the
/// restore does not give back the access that was taken.
async fn referenced_token_travels(
    src: Arc<dyn Store>,
    src_raw: RawDb,
    dst: Arc<dyn Store>,
    _: RawDb,
) {
    let now = datetime!(2026-11-27 9:00 UTC);
    let token = axle::domain::TokenId::new();
    src.insert_token(token, "moved", "hash-moved", now)
        .await
        .unwrap();
    let agent = src.upsert_agent(None, "mac", "codex", now).await.unwrap();
    src.create_session(axle::domain::SessionId::new(), agent.id, token, now)
        .await
        .unwrap();
    // The token keeps another scope, and loses this one.
    let other = axle::domain::ScopeId::new();
    src_raw
        .execute(&format!(
            "INSERT INTO scopes (id, name, state, created_at)
             VALUES ('{other}', 'other', 'active', '2026-11-27T09:00:00.000000Z')"
        ))
        .await;
    assert!(src.grant_token_scope(token, other, now).await.unwrap());
    let default = src.token_scopes(token).await.unwrap();
    let default = default.iter().find(|s| s.name == "default").unwrap().id;
    assert!(src.revoke_token_scope(token, default).await.unwrap());
    assert!(src.list_tokens().await.unwrap().is_empty());

    let archive = export(&*src).await;
    let tokens: Vec<&ArchiveRow> = archive
        .rows
        .iter()
        .filter(|(t, _)| t == "tokens")
        .map(|(_, r)| r)
        .collect();
    assert_eq!(tokens.len(), 1, "the referenced token is exported");
    assert!(
        !matches!(
            tokens[0].get("revoked_at"),
            None | Some(serde_json::Value::Null)
        ),
        "it is exported revoked: {:?}",
        tokens[0]
    );
    let snap = archive.snapshot.clone().unwrap();
    assert_eq!(snap.counts.get("tokens").copied(), Some(1));
    let outcome = import(&*dst, &archive, &plan(snap.outbox_seq))
        .await
        .expect("the archive restores");
    assert!(matches!(outcome, ImportOutcome::Imported(_)), "{outcome:?}");
    assert_eq!(dst.use_token("hash-moved", now).await.unwrap(), None);
    let listed = dst.list_tokens().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert!(listed[0].revoked_at.is_some());
}

pair_matrix!(referenced_token_travels_pairs, referenced_token_travels);
