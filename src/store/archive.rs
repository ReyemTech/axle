//! The `archive` area (`axl move`): what each table is to an export, the record shape both
//! backends read and write, and the rules export and import share.
//!
//! Every table the migrations create has exactly one [`Decision`] in [`TABLES`]:
//! [`Decision::Export`] (its rows travel, column by column, typed as [`Col`]),
//! [`Decision::Rebuilt`] (the target derives it again) or [`Decision::Skipped`] (it never
//! travels, for the stated reason). `tests/store_archive.rs` fails when a migrated table has
//! no decision, or an exported table's columns differ from the spec, so a new table or column
//! cannot silently stay behind.
//!
//! A record is a JSON object keyed by column name. Values are backend-neutral: uuids as
//! hyphenated text, timestamps as fixed-width UTC RFC 3339 text
//! (`2026-11-27T09:00:00.000000Z`), integers and floats as numbers, booleans as booleans and
//! JSON columns as embedded JSON. So a SQLite export imports into Postgres and back.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::StoreResult;

pub mod merge;

pub use merge::{
    AgentMove, COLLISIONS, HostTask, MergeAction, MergeDb, MergeNote, MergeOptions, MergeReport,
    Merger, NOT_REFERENCES, REFERENCES, REMAPPABLE, RefKind, SeqShift, Step, late_references,
    redirect,
};

/// How one column travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Col {
    Uuid,
    Text,
    /// A timestamp: `timestamptz` on Postgres, fixed-width text on SQLite.
    Ts,
    Int,
    Float,
    Bool,
    /// `jsonb` on Postgres, JSON text on SQLite; embedded as JSON in a record.
    Json,
}

/// What an export does with a table.
#[derive(Debug, Clone, Copy)]
pub enum Decision {
    Export(&'static Exported),
    /// The target derives it again; the reason says how.
    Rebuilt(&'static str),
    /// It never travels; the reason says why.
    Skipped(&'static str),
}

/// An exported table.
#[derive(Debug)]
pub struct Exported {
    /// Every column, in the order records are read.
    pub columns: &'static [(&'static str, Col)],
    /// The columns that identify a row, named in a conflict error.
    pub key: &'static [&'static str],
    /// `ORDER BY` for a deterministic export (and, for self-references, a workable order).
    pub order_by: &'static str,
    /// Self-referencing columns: inserted as NULL, then set once every row is in, so a row
    /// may point at one later in the archive.
    pub deferred: &'static [&'static str],
    /// A generated identity column whose values are preserved and whose counter is moved
    /// past the imported maximum (`messages.seq`, `setting_events.seq`).
    pub identity: Option<&'static str>,
    /// Columns the database computes itself and an export leaves out (Postgres only).
    pub generated: &'static [&'static str],
}

#[derive(Debug)]
pub struct TableSpec {
    pub name: &'static str,
    pub decision: Decision,
}

impl TableSpec {
    pub fn exported(&self) -> Option<&'static Exported> {
        match self.decision {
            Decision::Export(e) => Some(e),
            _ => None,
        }
    }
}

macro_rules! export {
    ($name:literal, key: [$($k:literal),*], order: $order:literal,
     deferred: [$($d:literal),*], identity: $identity:expr,
     columns: [$($c:literal => $t:ident),* $(,)?]) => {
        TableSpec {
            name: $name,
            decision: Decision::Export(&Exported {
                columns: &[$(($c, Col::$t)),*],
                key: &[$($k),*],
                order_by: $order,
                deferred: &[$($d),*],
                identity: $identity,
                generated: &[],
            }),
        }
    };
}

/// Every table, exported ones in dependency order (a row's references come before it,
/// except the `deferred` self-references).
pub const TABLES: &[TableSpec] = &[
    export!("projects", key: ["id"], order: "created_at, id", deferred: ["merged_into"],
        identity: None, columns: [
        "id" => Uuid, "key" => Text, "display_name" => Text, "created_at" => Ts,
        "local_host" => Text, "local_folder" => Text, "adopt_key" => Text,
        "merged_into" => Uuid,
    ]),
    export!("project_aliases", key: ["id"], order: "created_at, id", deferred: [],
        identity: None, columns: [
        "id" => Uuid, "key" => Text, "project_id" => Uuid, "local_host" => Text,
        "local_folder" => Text, "created_at" => Ts,
    ]),
    export!("tokens", key: ["id"], order: "created_at, id", deferred: ["replaced_by"],
        identity: None, columns: [
        "id" => Uuid, "label" => Text, "hash" => Text, "created_at" => Ts,
        "last_used_at" => Ts, "revoked_at" => Ts, "replaced_by" => Uuid,
    ]),
    export!("host_aliases", key: ["token_id", "host"], order: "token_id, host", deferred: [],
        identity: None, columns: [
        "token_id" => Uuid, "host" => Text, "to_host" => Text, "created_at" => Ts,
    ]),
    // `axl host rename --reclaim`: the audit trail of released host names.
    export!("host_releases", key: ["id"], order: "released_at, id", deferred: [],
        identity: None, columns: [
        "id" => Uuid, "host" => Text, "token_id" => Uuid, "renamed_to" => Text,
        "agents" => Int, "projects" => Int, "released_at" => Ts,
    ]),
    export!("agents", key: ["id"], order: "created_at, id", deferred: ["merged_into"],
        identity: None, columns: [
        "id" => Uuid, "project_id" => Uuid, "host" => Text, "harness" => Text,
        "created_at" => Ts, "merged_into" => Uuid,
    ]),
    export!("agent_cursors", key: ["agent_id", "project_id"], order: "agent_id, project_id",
        deferred: [], identity: None, columns: [
        "agent_id" => Uuid, "project_id" => Uuid, "acked_seq" => Int, "updated_at" => Ts,
    ]),
    export!("sessions", key: ["id"], order: "started_at, id", deferred: [], identity: None,
        columns: [
        "id" => Uuid, "agent_id" => Uuid, "token_id" => Uuid, "started_at" => Ts,
        "last_heartbeat_at" => Ts, "last_tool_call_at" => Ts, "turn_state" => Text,
        "turn_state_at" => Ts, "wake_channel" => Text, "wake_task_id" => Uuid,
        "wake_until" => Ts, "last_woken_at" => Ts, "run_id" => Text,
        "turn_reported_at" => Ts, "receiver_id" => Text, "receiver_until" => Ts,
    ]),
    export!("session_tools", key: ["session_id"], order: "session_id", deferred: [],
        identity: None, columns: [
        "session_id" => Uuid, "tool" => Text, "at" => Ts,
    ]),
    export!("tasks", key: ["id"], order: "created_at, id",
        deferred: ["parent_id", "waiting_task_id", "origin_task_id"], identity: None,
        columns: [
        "id" => Uuid, "project_id" => Uuid, "parent_id" => Uuid, "title" => Text,
        "body" => Text, "status" => Text, "owner_session_id" => Uuid,
        "owner_agent_id" => Uuid, "lease_expires_at" => Ts, "lease_ttl_secs" => Int,
        "lease_epoch" => Int, "eligible_harness" => Text, "eligible_host" => Text,
        "created_by_agent_id" => Uuid, "created_by_session_id" => Uuid, "token_id" => Uuid,
        "created_at" => Ts, "updated_at" => Ts, "version" => Int, "requires_plan" => Bool,
        "plan_state" => Text, "done_at" => Ts, "acked_at" => Ts, "block_reason" => Text,
        "blocked_at" => Ts, "waiting_kind" => Text, "waiting_task_id" => Uuid,
        "waiting_text" => Text, "unblock_text" => Text, "sanctioned" => Bool,
        "request_depth" => Int, "origin_task_id" => Uuid, "request_chain" => Json,
        "request_dedupe_key" => Text, "delivery_stage" => Text, "auto_parent" => Bool,
        "priority" => Text,
    ]),
    export!("task_projects", key: ["task_id", "project_id"], order: "task_id, project_id",
        deferred: [], identity: None, columns: [
        "task_id" => Uuid, "project_id" => Uuid,
    ]),
    export!("task_links", key: ["task_id", "target_id"], order: "task_id, target_id",
        deferred: [], identity: None, columns: [
        "task_id" => Uuid, "target_id" => Uuid, "kind" => Text, "created_at" => Ts,
    ]),
    export!("task_events", key: ["id"], order: "created_at, id", deferred: [],
        identity: None, columns: [
        "id" => Uuid, "task_id" => Uuid, "kind" => Text, "actor_agent_id" => Uuid,
        "actor_session_id" => Uuid, "token_id" => Uuid, "note" => Text, "payload" => Json,
        "created_at" => Ts,
    ]),
    export!("task_workspaces", key: ["task_id"], order: "task_id", deferred: [],
        identity: None, columns: [
        "task_id" => Uuid, "host" => Text, "path" => Text, "branch" => Text,
        "explicit" => Bool, "pin_session" => Uuid, "updated_at" => Ts,
    ]),
    // File reservations (declared, and each PR's); whether one is live is read at query time.
    export!("file_reservations", key: ["task_id", "source", "pr_repo", "pr_number", "glob"],
        order: "task_id, source, pr_repo, pr_number, glob", deferred: [], identity: None,
        columns: [
        "task_id" => Uuid, "source" => Text, "glob" => Text, "agent_id" => Uuid,
        "declared_at" => Ts, "pr_repo" => Text, "pr_number" => Int,
    ]),
    // A delegation that was running on the source cannot be alive on the target: see
    // `adjust_on_import`.
    export!("delegations", key: ["id"], order: "created_at, id", deferred: [], identity: None,
        columns: [
        "id" => Uuid, "session_id" => Uuid, "agent_id" => Uuid, "project_id" => Uuid,
        "task_id" => Uuid, "call_id" => Text, "harness_agent_id" => Text,
        "description" => Text, "brief" => Text, "model" => Text, "subagent_type" => Text,
        "isolation" => Text, "output_path" => Text, "status" => Text, "created_at" => Ts,
        "last_activity_at" => Ts, "last_tool" => Text, "finished_at" => Ts, "finished_by" => Text,
    ]),
    // Session handoffs: the agent-written body stays readable after a move.
    export!("session_handoffs", key: ["id"], order: "created_at, id", deferred: [],
        identity: None, columns: [
        "id" => Uuid, "project_id" => Uuid, "agent_id" => Uuid, "session_id" => Uuid,
        "to_session_id" => Uuid, "trigger" => Text, "requested_by" => Text, "task_id" => Uuid,
        "state" => Text, "context_percent" => Float, "body" => Text, "reset_mode" => Text,
        "driver" => Text, "compose_count" => Int, "detail" => Text, "created_at" => Ts,
        "composed_at" => Ts, "saved_at" => Ts, "reset_at" => Ts, "consumed_at" => Ts,
        "updated_at" => Ts,
    ]),
    // The human's snoozed and dismissed Needs you cards. `card_key` names its subject by id
    // in text (no foreign key); a key that no longer names a card is pruned on read.
    export!("needs_you_hides", key: ["card_key"], order: "card_key", deferred: [],
        identity: None, columns: [
        "card_key" => Text, "fingerprint" => Text, "until" => Ts, "created_at" => Ts,
    ]),
    TableSpec {
        name: "messages",
        decision: Decision::Export(&Exported {
            columns: &[
                ("seq", Col::Int),
                ("id", Col::Uuid),
                ("project_id", Col::Uuid),
                ("from_agent_id", Col::Uuid),
                ("from_session_id", Col::Uuid),
                ("token_id", Col::Uuid),
                ("to_kind", Col::Text),
                ("to_id", Col::Uuid),
                ("task_id", Col::Uuid),
                ("subject", Col::Text),
                ("body", Col::Text),
                ("importance", Col::Text),
                ("reply_to", Col::Uuid),
                ("archived_at", Col::Ts),
                ("created_at", Col::Ts),
                ("kind", Col::Text),
                // JSON kept as text in both backends: it travels as the exact text.
                ("options", Col::Text),
            ],
            key: &["id"],
            // A reply always follows the message it answers.
            order_by: "seq",
            deferred: &[],
            identity: Some("seq"),
            // Postgres's full-text column; SQLite's FTS index is rebuilt by its triggers.
            generated: &["search"],
        }),
    },
    export!("message_recipients",
        key: ["message_id", "recipient_agent_id", "recipient_session_id"],
        order: "message_id, recipient_agent_id, recipient_session_id", deferred: [],
        identity: None, columns: [
        "message_id" => Uuid, "recipient_agent_id" => Uuid, "recipient_session_id" => Uuid,
        "delivered_at" => Ts, "read_at" => Ts, "acked_at" => Ts,
        "acked_by_session_id" => Uuid,
    ]),
    export!("settings", key: ["scope", "key"], order: "scope, key", deferred: [],
        identity: None, columns: [
        "scope" => Text, "key" => Text, "value" => Json, "updated_at" => Ts,
        "updated_by" => Text,
    ]),
    export!("setting_events", key: ["seq"], order: "seq", deferred: [], identity: Some("seq"),
        columns: [
        "seq" => Int, "scope" => Text, "key" => Text, "value" => Json, "previous" => Json,
        "at" => Ts, "actor" => Text,
    ]),
    export!("usage_records", key: ["id"], order: "received_at, id", deferred: [],
        identity: None, columns: [
        "id" => Uuid, "harness" => Text, "dedupe_key" => Text, "session_id" => Uuid,
        "agent_id" => Uuid, "project_id" => Uuid, "token_id" => Uuid, "model" => Text,
        "input_tokens" => Int, "output_tokens" => Int, "cache_write_5m_tokens" => Int,
        "cache_write_1h_tokens" => Int, "cache_read_tokens" => Int,
        "reasoning_tokens" => Int, "speed" => Text, "billing" => Text,
        "cost_micros" => Int, "price_ref" => Text, "parser" => Text,
        "harness_session_id" => Text, "occurred_at" => Ts, "received_at" => Ts,
    ]),
    export!("usage_allocations", key: ["usage_id", "task_id"], order: "usage_id, task_id",
        deferred: [], identity: None, columns: [
        "usage_id" => Uuid, "task_id" => Uuid, "parts" => Int,
    ]),
    export!("project_wake_settings", key: ["project_id"], order: "project_id", deferred: [],
        identity: None, columns: [
        "project_id" => Uuid, "headless_enabled" => Bool, "headless_harness" => Text,
        "max_concurrent_runs" => Int, "daily_run_cap" => Int, "max_run_minutes" => Int,
        "max_budget_usd" => Float, "updated_at" => Ts,
    ]),
    export!("runners", key: ["id"], order: "created_at, id", deferred: [], identity: None,
        columns: [
        "id" => Uuid, "host" => Text, "harnesses" => Json, "projects" => Json,
        "paused" => Bool, "can_deliver" => Bool, "last_seen_at" => Ts, "created_at" => Ts,
    ]),
    export!("wake_attempts", key: ["id"], order: "created_at, id", deferred: [],
        identity: None, columns: [
        "id" => Uuid, "kind" => Text, "trigger" => Text, "task_id" => Uuid,
        "session_id" => Uuid, "from_agent_id" => Uuid, "runner_id" => Uuid,
        "run_id" => Uuid, "outcome" => Text, "detail" => Text, "pr_url" => Text,
        "created_at" => Ts,
    ]),
    // Wakes deferred while their session was busy; sent once it is idle again.
    export!("pending_wakes", key: ["session_id", "task_id"], order: "session_id, task_id",
        deferred: [], identity: None, columns: [
        "session_id" => Uuid, "task_id" => Uuid, "trigger" => Text, "from_agent_id" => Uuid,
        "at" => Ts,
    ]),
    export!("server_settings", key: ["id"], order: "id", deferred: [], identity: None,
        columns: [
        "id" => Int, "wake_paused" => Bool, "headless_paused" => Bool, "updated_at" => Ts,
    ]),
    export!("project_delivery", key: ["project_id"], order: "project_id", deferred: [],
        identity: None, columns: [
        "project_id" => Uuid, "stages" => Json, "repo" => Text, "github_enabled" => Bool,
        "release_source" => Text, "tag_pattern" => Text, "deploy_source" => Text,
        "required_environment" => Text, "updated_at" => Ts,
    ]),
    export!("task_prs", key: ["task_id", "url"], order: "task_id, url", deferred: [],
        identity: None,
        columns: [
        "task_id" => Uuid, "project_id" => Uuid, "repo" => Text, "number" => Int,
        "url" => Text, "linked_by" => Text, "head_ref" => Text, "base_ref" => Text,
        "head_sha" => Text, "title" => Text, "state" => Text, "merged_at" => Ts,
        "merge_commit_sha" => Text, "ci_state" => Text, "ci_failing" => Json,
        "checked_at" => Ts, "mergeable" => Text, "review_state" => Text,
        "review_comment_cursor" => Int, "review_cursor" => Int, "review_rounds" => Int,
        "linked_at" => Ts, "stacked_on_task" => Uuid, "stacked_on_number" => Int,
        "restack_sha" => Text, "default_branch" => Text, "ci_failing_since" => Ts,
        "closed_at" => Ts, "codex_commits" => Text, "review_requested_head" => Text,
        "review_wanted_head" => Text, "review_cap_reached" => Bool, "review_cap_noted" => Bool, "review_diff_head" => Text,
        "review_diff_hash" => Text,
    ]),
    export!("pending_pr_merges", key: ["task_id"], order: "task_id", deferred: [],
        identity: None, columns: [
        "task_id" => Uuid, "pr_url" => Text, "uuid" => Text, "head_sha" => Text,
        "method" => Text,
    ]),
    export!("untracked_prs", key: ["repo", "number"], order: "repo, number", deferred: [],
        identity: None, columns: [
        "project_id" => Uuid, "repo" => Text, "number" => Int, "url" => Text,
        "title" => Text, "author" => Text, "is_bot" => Bool, "head_ref" => Text,
        "base_ref" => Text, "head_sha" => Text, "trouble" => Json, "first_seen_at" => Ts,
        "last_seen_at" => Ts, "dismissed_at" => Ts, "adopted_task" => Uuid,
    ]),
    export!("review_findings", key: ["task_id", "comment_id"], order: "task_id, comment_id",
        deferred: [], identity: None, columns: [
        "task_id" => Uuid, "repo" => Text, "number" => Int, "comment_id" => Int,
        "severity" => Text, "state" => Text, "author" => Text, "title" => Text,
        "path" => Text, "line" => Int, "url" => Text, "created_at" => Ts, "updated_at" => Ts,
    ]),
    export!("task_stages", key: ["task_id", "stage"], order: "task_id, stage", deferred: [],
        identity: None, columns: [
        "task_id" => Uuid, "stage" => Text, "reached_at" => Ts, "implied" => Bool,
        "signal_id" => Uuid, "detail" => Json,
    ]),
    export!("delivery_signals", key: ["id"], order: "received_at, id", deferred: [],
        identity: None, columns: [
        "id" => Uuid, "project_id" => Uuid, "kind" => Text, "source" => Text,
        "version" => Text, "sha" => Text, "environment" => Text, "url" => Text,
        "delivery_id" => Text, "outcome" => Text, "matched" => Int, "received_at" => Ts,
        "claim_expires_at" => Ts, "claim_token" => Uuid,
    ]),
    export!("delivery_versions", key: ["project_id", "version"], order: "project_id, version",
        deferred: [], identity: None, columns: [
        "project_id" => Uuid, "version" => Text, "commit_sha" => Text, "url" => Text,
        "released_at" => Ts, "task_ids" => Json,
    ]),
    // ---------------------------------------------------------------- not exported
    TableSpec {
        name: "outbox",
        decision: Decision::Rebuilt(
            "event hints for live streams, never read back; the target's outbox sequence is \
             moved past the source's highest seq so seq stays increasing across the move",
        ),
    },
    TableSpec {
        name: "github_cache",
        decision: Decision::Rebuilt("ETag cache; the GitHub poller fills it again"),
    },
    TableSpec {
        name: "github_health",
        decision: Decision::Rebuilt("the GitHub poller reports its health again on its next pass"),
    },
    TableSpec {
        name: "messages_fts",
        decision: Decision::Rebuilt(
            "SQLite full-text index; its triggers index each imported message",
        ),
    },
    TableSpec {
        name: "messages_fts_config",
        decision: Decision::Rebuilt("SQLite FTS5 shadow table of messages_fts"),
    },
    TableSpec {
        name: "messages_fts_data",
        decision: Decision::Rebuilt("SQLite FTS5 shadow table of messages_fts"),
    },
    TableSpec {
        name: "messages_fts_docsize",
        decision: Decision::Rebuilt("SQLite FTS5 shadow table of messages_fts"),
    },
    TableSpec {
        name: "messages_fts_idx",
        decision: Decision::Rebuilt("SQLite FTS5 shadow table of messages_fts"),
    },
    TableSpec {
        name: "sqlite_sequence",
        decision: Decision::Rebuilt("SQLite AUTOINCREMENT counters; moved past imported seqs"),
    },
    TableSpec {
        name: "enrollments",
        decision: Decision::Skipped(
            "one-time codes and device logins: short-lived secrets, useless on another server",
        ),
    },
    TableSpec {
        name: "delivery_hooks",
        decision: Decision::Skipped(
            "sealed webhook secrets; rotate each generic deploy hook on the new server",
        ),
    },
    TableSpec {
        name: "session_runtime",
        decision: Decision::Skipped(
            "live session state; the next SessionStart and heartbeat rebuild it",
        ),
    },
    TableSpec {
        name: "account_limits",
        decision: Decision::Skipped("latest harness readings; agents report again within minutes"),
    },
    TableSpec {
        name: "session_limit_accounts",
        decision: Decision::Skipped(
            "which account each session last reported; sessions report again within minutes",
        ),
    },
    TableSpec {
        name: "review_jobs",
        decision: Decision::Skipped(
            "queued and leased local reviews; the poller queues a job again for any head \
             still waiting on a review",
        ),
    },
    TableSpec {
        name: "review_receipts",
        decision: Decision::Skipped(
            "local review receipts are bound to this server's tokens; a moved PR without one \
             is reviewed again before it may auto-merge",
        ),
    },
    TableSpec {
        name: "_sqlx_migrations",
        decision: Decision::Skipped("the target's own migration record; versions must match"),
    },
    TableSpec {
        name: "scopes",
        decision: Decision::Skipped(
            "the target's own scopes; every row is imported into the target handle's scope",
        ),
    },
    TableSpec {
        name: "scope_keys",
        decision: Decision::Skipped(
            "the target's own key index; import writes the keys of imported tokens",
        ),
    },
    TableSpec {
        name: "token_grants",
        decision: Decision::Skipped(
            "the target's own grants; import grants imported tokens the target scope",
        ),
    },
];

/// The scoped tables whose `token_id` references `tokens`. A scope's archive carries every
/// token its rows reference, granted the scope or not, so the archive restores on its own.
pub const TOKEN_REFERENCES: &[&str] = &[
    "sessions",
    "tasks",
    "task_events",
    "messages",
    "usage_records",
    "host_releases",
    "host_aliases",
    "enrollments",
];

/// Which tokens a scope's archive carries, and how: the SQL condition that the token whose id
/// is `id` is granted the scope (`granted`, built by the backend) or referenced by one of the
/// scope's rows (`referenced(table)` is the backend's `EXISTS` over `table`'s `token_id`).
pub fn token_in_export(
    id: &str,
    granted: impl Fn(&str) -> String,
    referenced: impl Fn(&str, &str) -> String,
) -> String {
    let mut terms = vec![granted(id)];
    terms.extend(TOKEN_REFERENCES.iter().map(|t| referenced(t, id)));
    format!("({})", terms.join(" OR "))
}

/// The select list of the `tokens` export from `list` (each column as `"name"`). A token the
/// scope references but does not grant is exported revoked (at its last use, or creation), so
/// a restore keeps the reference without restoring access; `replaced_by` is kept only when
/// that token is exported too, so the archive never names a token it does not carry.
pub fn token_select_list(list: &str, granted: &str, exported_replacement: &str) -> String {
    list.replacen(
        "\"revoked_at\"",
        &format!(
            "CASE WHEN {granted} THEN \"revoked_at\"
                  ELSE COALESCE(\"revoked_at\", \"last_used_at\", \"created_at\") END
                 AS \"revoked_at\""
        ),
        1,
    )
    .replacen(
        "\"replaced_by\"",
        &format!("CASE WHEN {exported_replacement} THEN \"replaced_by\" END AS \"replaced_by\""),
        1,
    )
}

/// Whether exported table `name` carries `scope_id`. Every one does but `tokens`, which is
/// server-level (`token_grants` says where a token may act).
pub fn is_scoped(name: &str) -> bool {
    name != "tokens"
}

/// The spec for `name`, if it has one.
pub fn table_spec(name: &str) -> Option<&'static TableSpec> {
    TABLES.iter().find(|t| t.name == name)
}

/// The exported tables, in dependency order.
pub fn exported_tables() -> impl Iterator<Item = (&'static str, &'static Exported)> {
    TABLES
        .iter()
        .filter_map(|t| t.exported().map(|e| (t.name, e)))
}

/// `setting_events` and its spec: where a merge appends its settings decisions.
pub fn setting_events_spec() -> (&'static str, &'static Exported) {
    exported_tables()
        .find(|(t, _)| *t == "setting_events")
        .expect("setting_events is exported")
}

/// `{"from": from, "to": to}`: the values of a [`MergeDb::replace`], bound like a row's.
pub fn replace_values(from: &str, to: &str) -> ArchiveRow {
    let mut r = ArchiveRow::new();
    r.insert("from".into(), serde_json::Value::String(from.into()));
    r.insert("to".into(), serde_json::Value::String(to.into()));
    r
}

/// Rows gained (positive) or lost (negative) per table between two [`Store::archive_counts`]-
/// shaped snapshots; tables that did not change are left out.
pub fn count_delta(
    before: &BTreeMap<String, u64>,
    after: &BTreeMap<String, u64>,
) -> BTreeMap<String, i64> {
    after
        .iter()
        .filter_map(|(t, n)| {
            let d = *n as i64 - before.get(t).copied().unwrap_or(0) as i64;
            (d != 0).then(|| (t.clone(), d))
        })
        .collect()
}

/// Whether a record's `col` is NULL (or missing).
pub fn is_null(row: &ArchiveRow, col: &str) -> bool {
    matches!(row.get(col), None | Some(serde_json::Value::Null))
}

/// Exported tables that may hold rows on an import target: the tokens of machines already
/// enrolled on it (a fresh local service holds this machine's token). Imported tokens are
/// added beside them; any id or hash clash aborts the import.
pub const ALLOWED_ON_TARGET: &[&str] = &["tokens"];

/// The tables (with their counts) that make a store not empty for an import: any exported
/// table other than [`ALLOWED_ON_TARGET`] with at least one row.
pub fn blocking_rows(counts: &BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    counts
        .iter()
        .filter(|(t, n)| **n > 0 && !ALLOWED_ON_TARGET.contains(&t.as_str()))
        .map(|(t, n)| (t.clone(), *n))
        .collect()
}

/// What an export snapshot holds, read in the same transaction as its rows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveSnapshot {
    /// Rows per exported table.
    pub counts: BTreeMap<String, u64>,
    /// Applied migration versions, ascending.
    pub migrations: Vec<i64>,
    /// The highest outbox seq (0 when empty).
    pub outbox_seq: i64,
    /// The scope the rows were exported from. Rows carry no `scope_id`: an import takes the
    /// target handle's scope. Absent in archives written before scopes existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ArchiveScope>,
}

/// The scope an archive was exported from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArchiveScope {
    pub id: String,
    pub name: String,
}

/// The migrated schema as the database reports it.
#[derive(Debug, Clone, Default)]
pub struct ArchiveSchema {
    /// Applied migration versions, ascending.
    pub migrations: Vec<i64>,
    /// Every table with its columns (in no particular order).
    pub tables: BTreeMap<String, Vec<String>>,
}

/// One exported row.
pub type ArchiveRow = serde_json::Map<String, serde_json::Value>;

/// Where an export writes: the snapshot first, then each row in table order.
#[async_trait]
pub trait ArchiveSink: Send {
    async fn begin(&mut self, snapshot: &ArchiveSnapshot) -> StoreResult<()>;
    async fn row(&mut self, table: &'static str, row: ArchiveRow) -> StoreResult<()>;
}

/// Where an import reads: rows in table order; `None` at the end. The source checks the
/// archive's own framing (and that the counts add up) before returning `None`, so a
/// truncated archive fails inside the import's transaction.
#[async_trait]
pub trait ArchiveSource: Send {
    async fn next_row(&mut self) -> StoreResult<Option<(String, ArchiveRow)>>;
}

/// How an import runs.
#[derive(Debug, Clone)]
pub struct ImportPlan {
    /// The source's highest outbox seq: the target's outbox counter moves past it.
    pub outbox_seq: i64,
    /// Refuse when the target holds rows (see [`blocking_rows`]); checked inside the
    /// import's transaction. Only tests turn it off, to prove conflicts roll back.
    /// Ignored when merging.
    pub require_empty: bool,
    /// Merge into a target that holds data (`axl move --merge`) instead of a fresh import.
    pub merge: Option<MergeOptions>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    /// Committed; rows inserted per exported table.
    Imported(BTreeMap<String, u64>),
    /// Nothing written: these tables already hold rows.
    NotEmpty(BTreeMap<String, u64>),
    /// A merge: committed, or rolled back when it was a dry run.
    Merged(MergeReport),
}

/// Why an archive could not be read or loaded. Either way nothing was committed.
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ArchiveFault {
    /// A row clashes with one already present (or earlier in the archive) on a primary
    /// or unique key.
    #[error("import refused: {table} {key} conflicts with an existing row: {detail}")]
    Conflict {
        table: String,
        key: String,
        detail: String,
    },
    /// The archive is malformed, truncated, out of order or references a missing row.
    #[error("invalid archive: {0}")]
    Invalid(String),
}

/// Inside an import's transaction, before COMMIT: every exported table must hold exactly the
/// rows it held before plus the rows inserted. Otherwise the import fails and nothing commits.
pub fn verify_counts(
    before: &BTreeMap<String, u64>,
    inserted: &BTreeMap<String, u64>,
    after: &BTreeMap<String, u64>,
) -> Result<(), ArchiveFault> {
    let wrong: Vec<String> = after
        .iter()
        .filter_map(|(t, now)| {
            let want = before.get(t).copied().unwrap_or(0) + inserted.get(t).copied().unwrap_or(0);
            (*now != want).then(|| format!("{t}: expected {want}, found {now}"))
        })
        .collect();
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(ArchiveFault::Invalid(format!(
            "the count check before commit failed ({})",
            wrong.join("; ")
        )))
    }
}

/// The one change an import makes to a row: a delegation stored as `active` (shown as
/// `active` or `quiet`, which is computed from its last activity) becomes `lost`, since its
/// subagent ran against the source and cannot report to the target. Everything else, the
/// brief, `harness_agent_id` and the paths included, is kept as history.
pub fn adjust_on_import(table: &str, row: &mut ArchiveRow) {
    if table == "delegations"
        && matches!(
            row.get("status").and_then(|v| v.as_str()),
            Some("active" | "quiet")
        )
    {
        row.insert("status".into(), serde_json::Value::String("lost".into()));
    }
    // An archive from before tasks had a priority: take the column default.
    if table == "tasks" && is_null(row, "priority") {
        row.insert(
            "priority".into(),
            serde_json::Value::String("normal".into()),
        );
    }
}

/// `col=value, …` of a row's key columns, for errors.
pub fn key_text(spec: &Exported, row: &ArchiveRow) -> String {
    spec.key
        .iter()
        .map(|k| {
            let v = row.get(*k).cloned().unwrap_or(serde_json::Value::Null);
            match v {
                serde_json::Value::String(s) => format!("{k}={s}"),
                other => format!("{k}={other}"),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The error for a failed row insert: a conflict for a key violation, otherwise invalid.
pub fn insert_fault(
    table: &str,
    spec: &Exported,
    row: &ArchiveRow,
    e: &sqlx::Error,
) -> ArchiveFault {
    let key = key_text(spec, row);
    match e {
        sqlx::Error::Database(d) if d.is_unique_violation() => ArchiveFault::Conflict {
            table: table.to_string(),
            key,
            detail: d.message().to_string(),
        },
        _ => ArchiveFault::Invalid(format!("{table} {key}: {e}")),
    }
}

/// Checks the table order of an import: `table` must be exported and not come before
/// `previous` in [`TABLES`]. Returns its position, name and spec.
pub fn check_order(
    table: &str,
    previous: Option<usize>,
) -> Result<(usize, &'static str, &'static Exported), ArchiveFault> {
    let (pos, name, spec) = exported_tables()
        .enumerate()
        .find(|(_, (name, _))| *name == table)
        .map(|(i, (n, e))| (i, n, e))
        .ok_or_else(|| ArchiveFault::Invalid(format!("unknown or non-exported table {table:?}")))?;
    if previous.is_some_and(|p| pos < p) {
        return Err(ArchiveFault::Invalid(format!(
            "table {table:?} is out of dependency order"
        )));
    }
    Ok((pos, name, spec))
}

/// A record field as `Option<&str>` (`null` or missing is `None`), or why not.
pub fn field_str<'a>(
    row: &'a ArchiveRow,
    table: &str,
    col: &str,
) -> Result<Option<&'a str>, ArchiveFault> {
    match row.get(col) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(s)) => Ok(Some(s)),
        Some(v) => Err(ArchiveFault::Invalid(format!(
            "{table}.{col}: expected text, got {v}"
        ))),
    }
}

pub fn field_i64(row: &ArchiveRow, table: &str, col: &str) -> Result<Option<i64>, ArchiveFault> {
    match row.get(col) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => v.as_i64().map(Some).ok_or_else(|| {
            ArchiveFault::Invalid(format!("{table}.{col}: expected an integer, got {v}"))
        }),
    }
}

pub fn field_f64(row: &ArchiveRow, table: &str, col: &str) -> Result<Option<f64>, ArchiveFault> {
    match row.get(col) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => v.as_f64().map(Some).ok_or_else(|| {
            ArchiveFault::Invalid(format!("{table}.{col}: expected a number, got {v}"))
        }),
    }
}

pub fn field_bool(row: &ArchiveRow, table: &str, col: &str) -> Result<Option<bool>, ArchiveFault> {
    match row.get(col) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Bool(b)) => Ok(Some(*b)),
        Some(v) => Err(ArchiveFault::Invalid(format!(
            "{table}.{col}: expected a boolean, got {v}"
        ))),
    }
}

/// A JSON column's value as the text to store (`null` is SQL NULL).
pub fn field_json(row: &ArchiveRow, col: &str) -> Option<String> {
    match row.get(col) {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => Some(v.to_string()),
    }
}

pub fn field_uuid(
    row: &ArchiveRow,
    table: &str,
    col: &str,
) -> Result<Option<uuid::Uuid>, ArchiveFault> {
    field_str(row, table, col)?
        .map(|s| {
            uuid::Uuid::parse_str(s)
                .map_err(|e| ArchiveFault::Invalid(format!("{table}.{col}: {s:?}: {e}")))
        })
        .transpose()
}

pub fn field_ts(
    row: &ArchiveRow,
    table: &str,
    col: &str,
) -> Result<Option<time::OffsetDateTime>, ArchiveFault> {
    field_str(row, table, col)?
        .map(|s| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
                .map_err(|e| ArchiveFault::Invalid(format!("{table}.{col}: {s:?}: {e}")))
        })
        .transpose()
}

/// A timestamp as an archive value: fixed-width UTC text.
pub fn ts_text(t: time::OffsetDateTime) -> String {
    t.to_offset(time::UtcOffset::UTC)
        .format(time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6]Z"
        ))
        .expect("timestamp formats")
}

/// A JSON column's stored text as an archive value.
pub fn json_value(table: &str, col: &str, text: &str) -> StoreResult<serde_json::Value> {
    serde_json::from_str(text)
        .map_err(|e| super::StoreError::Corrupt(format!("{table}.{col}: stored JSON: {e}")))
}

/// Deferred self-references collected during an import, set once every row is in.
#[derive(Default)]
pub struct Deferred {
    /// (table, key column, key value, column, value)
    pub updates: Vec<(
        &'static str,
        &'static str,
        uuid::Uuid,
        &'static str,
        uuid::Uuid,
    )>,
}
