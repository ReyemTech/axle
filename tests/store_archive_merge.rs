//! `axl move --merge` at store level: an archive imported into a target that already holds
//! data. One test per conflict class (project key and alias, agent, host alias, token hash,
//! seq shift with cursors, settings newer-wins both ways, unmatched rows with remapped
//! references, usage), plus rollback on failure and a dry run that writes nothing. Each runs
//! with the target on SQLite and on Postgres; the source is always a SQLite store seeded with
//! raw SQL and exported, so the archive is exactly what `axl move` sends.

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axle::store::archive::{
    ArchiveRow, ArchiveSink, ArchiveSnapshot, ArchiveSource, ImportOutcome, ImportPlan,
    MergeAction, MergeOptions, MergeReport,
};
use axle::store::{Store, StoreError, StoreResult};
use common::RawDb;
use serde_json::{Value, json};
use time::macros::datetime;

// ---------------------------------------------------------------- harness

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

/// A SQLite source store, seeded by `seed`, exported.
async fn archive_of(seed: &[String]) -> VecSink {
    let (store, file) = common::sqlite_store().await;
    let raw = RawDb::sqlite(&file).await;
    for s in seed {
        raw.execute(s).await;
    }
    let mut sink = VecSink::default();
    store.archive_export(&mut sink).await.expect("export");
    raw.close().await;
    drop(store);
    drop(file);
    sink
}

const NOW: time::OffsetDateTime = datetime!(2026-11-29 12:00 UTC);

fn merge_plan(archive: &VecSink, dry_run: bool) -> ImportPlan {
    ImportPlan {
        outbox_seq: archive.snapshot.as_ref().map_or(0, |s| s.outbox_seq),
        require_empty: false,
        merge: Some(MergeOptions { dry_run, now: NOW }),
    }
}

async fn try_merge(dst: &dyn Store, archive: &VecSink, dry_run: bool) -> StoreResult<MergeReport> {
    let outcome = dst
        .archive_import(
            &merge_plan(archive, dry_run),
            &mut VecSource(archive.rows.clone().into_iter()),
        )
        .await?;
    match outcome {
        ImportOutcome::Merged(report) => Ok(report),
        other => panic!("a merge must report as merged: {other:?}"),
    }
}

async fn merge(dst: &dyn Store, archive: &VecSink) -> MergeReport {
    let report = try_merge(dst, archive, false).await.expect("merge");
    assert!(!report.dry_run);
    // Every archive row was either inserted or matched.
    let counts = &archive.snapshot.as_ref().unwrap().counts;
    for (table, sent) in counts {
        let got = report.imported.get(table).copied().unwrap_or(0)
            + report.matched.get(table).copied().unwrap_or(0);
        assert_eq!(
            got, *sent,
            "{table}: imported + matched must equal the archive's count"
        );
    }
    report
}

/// The rows of `table` on `store`, as archive records.
async fn rows(store: &dyn Store, table: &str) -> Vec<ArchiveRow> {
    let mut sink = VecSink::default();
    store.archive_export(&mut sink).await.expect("export");
    sink.rows
        .into_iter()
        .filter(|(t, _)| t == table)
        .map(|(_, r)| r)
        .collect()
}

/// The one row of `table` where `col` is `value`.
async fn row(store: &dyn Store, table: &str, col: &str, value: &str) -> ArchiveRow {
    let found: Vec<ArchiveRow> = rows(store, table)
        .await
        .into_iter()
        .filter(|r| r.get(col).and_then(Value::as_str) == Some(value))
        .collect();
    assert_eq!(found.len(), 1, "{table} where {col} = {value}: {found:?}");
    found.into_iter().next().unwrap()
}

fn s<'a>(r: &'a ArchiveRow, col: &str) -> Option<&'a str> {
    r.get(col).and_then(Value::as_str)
}

fn note<'a>(report: &'a MergeReport, table: &str) -> Vec<&'a axle::store::archive::MergeNote> {
    report.notes.iter().filter(|n| n.table == table).collect()
}

// ---------------------------------------------------------------- rows as SQL

fn at(min: u32) -> String {
    format!("'2026-11-27T09:{min:02}:00.000000Z'")
}

fn project(id: &str, key: &str, min: u32) -> String {
    format!(
        "INSERT INTO projects (id, key, display_name, created_at) VALUES ('{id}', '{key}', \
         '{key}', {})",
        at(min)
    )
}

fn alias(id: &str, key: &str, project: &str) -> String {
    format!(
        "INSERT INTO project_aliases (id, key, project_id, created_at) VALUES ('{id}', '{key}', \
         '{project}', {})",
        at(1)
    )
}

fn agent(id: &str, project: Option<&str>, host: &str, harness: &str) -> String {
    let p = project.map_or("NULL".to_string(), |p| format!("'{p}'"));
    format!(
        "INSERT INTO agents (id, project_id, host, harness, created_at) VALUES ('{id}', {p}, \
         '{host}', '{harness}', {})",
        at(1)
    )
}

fn token(id: &str, label: &str, hash: &str) -> String {
    format!(
        "INSERT INTO tokens (id, label, hash, created_at) VALUES ('{id}', '{label}', '{hash}', \
         {})",
        at(0)
    )
}

fn session(id: &str, agent: &str, token: &str) -> String {
    format!(
        "INSERT INTO sessions (id, agent_id, token_id, started_at, last_heartbeat_at, \
         last_tool_call_at) VALUES ('{id}', '{agent}', '{token}', {}, {}, {})",
        at(2),
        at(2),
        at(2)
    )
}

fn message(id: &str, project: &str, body: &str) -> String {
    format!(
        "INSERT INTO messages (id, project_id, to_kind, to_id, body, importance, created_at, \
         kind) VALUES ('{id}', '{project}', 'project', '{project}', '{body}', 'normal', {}, \
         'message')",
        at(3)
    )
}

fn cursor(agent: &str, project: &str, acked: i64) -> String {
    format!(
        "INSERT INTO agent_cursors (agent_id, project_id, acked_seq, updated_at) VALUES \
         ('{agent}', '{project}', {acked}, {})",
        at(4)
    )
}

fn setting(scope: &str, key: &str, value: &str, min: u32) -> String {
    format!(
        "INSERT INTO settings (scope, key, value, updated_at, updated_by) VALUES ('{scope}', \
         '{key}', '{value}', {}, 'human')",
        at(min)
    )
}

fn setting_event(scope: &str, key: &str, value: &str, min: u32) -> String {
    format!(
        "INSERT INTO setting_events (scope, key, value, previous, at, actor) VALUES \
         ('{scope}', '{key}', '{value}', NULL, {}, 'human')",
        at(min)
    )
}

fn task(id: &str, project: &str, chain: &str) -> String {
    format!(
        "INSERT INTO tasks (id, project_id, title, status, created_at, updated_at, \
         request_depth, request_chain) VALUES ('{id}', '{project}', 'T', 'open', {}, {}, 0, \
         '{chain}')",
        at(5),
        at(5)
    )
}

fn usage(id: &str, dedupe: &str, session: &str, agent: &str, token: &str) -> String {
    format!(
        "INSERT INTO usage_records (id, harness, dedupe_key, session_id, agent_id, project_id, \
         token_id, model, input_tokens, output_tokens, cache_write_5m_tokens, \
         cache_write_1h_tokens, cache_read_tokens, reasoning_tokens, billing, parser, \
         occurred_at, received_at) VALUES ('{id}', 'claude-code', '{dedupe}', '{session}', \
         '{agent}', NULL, '{token}', 'm', 1, 2, 0, 0, 0, 0, 'api', 'p/1', {}, {})",
        at(6),
        at(6)
    )
}

fn alloc(usage: &str, task: Option<&str>, parts: i64) -> String {
    let t = task.map_or("NULL".to_string(), |t| format!("'{t}'"));
    format!(
        "INSERT INTO usage_allocations (usage_id, task_id, parts) VALUES ('{usage}', {t}, {parts})"
    )
}

async fn seed(raw: &RawDb, stmts: &[String]) {
    for s in stmts {
        raw.execute(s).await;
    }
}

// Ids: `1…` the source's, `2…` the target's.
const SP: &str = "01900000-0000-7000-8000-000000001001";
const SP2: &str = "01900000-0000-7000-8000-000000001002";
const SP3: &str = "01900000-0000-7000-8000-000000001003";
const TP: &str = "01900000-0000-7000-8000-000000002001";
const TP2: &str = "01900000-0000-7000-8000-000000002002";
const SA: &str = "01900000-0000-7000-8000-000000001101";
const SA2: &str = "01900000-0000-7000-8000-000000001102";
const SA3: &str = "01900000-0000-7000-8000-000000001103";
const TA: &str = "01900000-0000-7000-8000-000000002101";
const TA2: &str = "01900000-0000-7000-8000-000000002102";
const STK: &str = "01900000-0000-7000-8000-000000001201";
const STK2: &str = "01900000-0000-7000-8000-000000001202";
const TTK: &str = "01900000-0000-7000-8000-000000002201";
const SS: &str = "01900000-0000-7000-8000-000000001301";
const TS: &str = "01900000-0000-7000-8000-000000002301";
const SK: &str = "01900000-0000-7000-8000-000000001401";
const SK2: &str = "01900000-0000-7000-8000-000000001402";

// ---------------------------------------------------------------- project key

store_matrix_raw!(
    project_key_and_alias_fold,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                // Renamed on the target: its old key resolves through an alias.
                project(TP2, "github.com/acme/new", 0),
                alias(
                    "01900000-0000-7000-8000-000000002901",
                    "github.com/acme/old",
                    TP2,
                ),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            project(SP2, "github.com/acme/old", 5),
            project(SP3, "github.com/acme/fresh", 5),
            task(SK, SP, "[]"),
            task(SK2, SP2, "[]"),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["projects"], 2);
        assert_eq!(report.imported["projects"], 1);
        let projects = rows(&*dst, "projects").await;
        assert_eq!(projects.len(), 3, "{projects:?}");
        // The unmatched project kept its own id.
        assert_eq!(
            s(
                &row(&*dst, "projects", "key", "github.com/acme/fresh").await,
                "id"
            ),
            Some(SP3)
        );
        // Tasks point at the target's projects.
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK).await, "project_id"),
            Some(TP)
        );
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK2).await, "project_id"),
            Some(TP2)
        );
        let notes = note(&report, "projects");
        assert!(
            notes.iter().any(|n| n.key == "github.com/acme/web"
                && n.action == MergeAction::Matched
                && n.detail.contains(TP)),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.key == "github.com/acme/old" && n.detail.contains(TP2))
        );
    }
);

// ---------------------------------------------------------------- agent

store_matrix_raw!(
    agents_fold_on_project_host_and_harness,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                token(TTK, "target", "hash-t"),
                agent(TA, Some(TP), "mac", "claude-code"),
                // A project-less agent is an identity too: NULL matches NULL.
                agent(TA2, None, "linux", "codex"),
                session(TS, TA, TTK),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            token(STK, "source", "hash-s"),
            agent(SA, Some(SP), "mac", "claude-code"),
            agent(SA2, None, "linux", "codex"),
            // Another harness on the same machine is another agent.
            agent(SA3, Some(SP), "mac", "codex"),
            session(SS, SA, STK),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["agents"], 2);
        assert_eq!(report.imported["agents"], 1);
        assert_eq!(rows(&*dst, "agents").await.len(), 3);
        let sess = row(&*dst, "sessions", "id", SS).await;
        assert_eq!(s(&sess, "agent_id"), Some(TA));
        assert_eq!(
            s(&row(&*dst, "agents", "id", SA3).await, "project_id"),
            Some(TP)
        );
        let notes = note(&report, "agents");
        assert!(
            notes
                .iter()
                .any(|n| n.key == "mac/claude-code in github.com/acme/web" && n.detail.contains(TA)),
            "{notes:?}"
        );
    }
);

// ---------------------------------------------------------------- token and host alias

store_matrix_raw!(
    tokens_fold_on_hash_and_host_aliases_keep_the_targets,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                token(TTK, "mac (target)", "hash-mac"),
                format!(
                    "INSERT INTO host_aliases (token_id, host, to_host, created_at) VALUES \
                     ('{TTK}', 'Mac', 'macbook', {})",
                    at(1)
                ),
            ],
        )
        .await;
        let archive = archive_of(&[
            token(STK, "mac (source)", "hash-mac"),
            token(STK2, "laptop", "hash-laptop"),
            format!(
                "INSERT INTO host_aliases (token_id, host, to_host, created_at) VALUES \
                 ('{STK}', 'Mac', 'mac', {}), ('{STK}', 'MAC', 'mac', {})",
                at(2),
                at(2)
            ),
            project(SP, "github.com/acme/web", 5),
            agent(SA, Some(SP), "mac", "claude-code"),
            session(SS, SA, STK),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["tokens"], 1);
        assert_eq!(report.imported["tokens"], 1);
        // The target's row is kept as it is.
        let tok = row(&*dst, "tokens", "hash", "hash-mac").await;
        assert_eq!(s(&tok, "id"), Some(TTK));
        assert_eq!(s(&tok, "label"), Some("mac (target)"));
        assert_eq!(
            s(&row(&*dst, "sessions", "id", SS).await, "token_id"),
            Some(TTK)
        );
        // The clashing alias keeps the target's name; the other one moves under its token.
        assert_eq!(report.matched["host_aliases"], 1);
        assert_eq!(
            s(&row(&*dst, "host_aliases", "host", "Mac").await, "to_host"),
            Some("macbook")
        );
        assert_eq!(
            s(&row(&*dst, "host_aliases", "host", "MAC").await, "token_id"),
            Some(TTK)
        );
        assert!(
            note(&report, "tokens")
                .iter()
                .any(|n| n.key == "mac (source)")
        );
        assert!(
            note(&report, "host_aliases")
                .iter()
                .any(|n| n.action == MergeAction::KeptTarget),
            "{:?}",
            report.notes
        );
    }
);

// ---------------------------------------------------------------- seqs and cursors

store_matrix_raw!(
    seq_shift_and_cursors,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                agent(TA, Some(TP), "mac", "claude-code"),
                agent(TA2, Some(TP), "linux", "codex"),
                message("01900000-0000-7000-8000-000000002501", TP, "t1"),
                message("01900000-0000-7000-8000-000000002502", TP, "t2"),
                cursor(TA, TP, 1),
                cursor(TA2, TP, 50),
                setting_event("user", "x", "1", 1),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            agent(SA, Some(SP), "mac", "claude-code"),
            agent(SA2, Some(SP), "linux", "codex"),
            agent(SA3, Some(SP), "mac", "codex"),
            message("01900000-0000-7000-8000-000000001501", SP, "s1"),
            message("01900000-0000-7000-8000-000000001502", SP, "s2"),
            message("01900000-0000-7000-8000-000000001503", SP, "s3"),
            // Shared agents: the source's cursor (2, shifted to 4) beats the target's 1; the
            // target's 50 beats the source's 1 (shifted to 3). A source-only agent's moves.
            cursor(SA, SP, 2),
            cursor(SA2, SP, 1),
            cursor(SA3, SP, 3),
            setting_event("user", "y", "1", 2),
            setting_event("user", "y", "2", 3),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.message_seq_offset, 2);
        assert_eq!(report.setting_seq_offset, 1);
        let mut seqs: Vec<(i64, String)> = rows(&*dst, "messages")
            .await
            .iter()
            .map(|r| {
                (
                    r["seq"].as_i64().unwrap(),
                    s(r, "body").unwrap().to_string(),
                )
            })
            .collect();
        seqs.sort();
        let want: Vec<(i64, String)> = [(1, "t1"), (2, "t2"), (3, "s1"), (4, "s2"), (5, "s3")]
            .iter()
            .map(|(n, b)| (*n, b.to_string()))
            .collect();
        assert_eq!(seqs, want);
        let acked = |agent: &'static str| {
            let dst = dst.clone();
            async move {
                row(&*dst, "agent_cursors", "agent_id", agent).await["acked_seq"]
                    .as_i64()
                    .unwrap()
            }
        };
        assert_eq!(acked(TA).await, 4);
        assert_eq!(acked(TA2).await, 50);
        assert_eq!(acked(SA3).await, 5);
        assert_eq!(rows(&*dst, "agent_cursors").await.len(), 3);
        assert_eq!(report.matched["agent_cursors"], 2);
        // Counters moved past the new maximum.
        raw.execute(&message(
            "01900000-0000-7000-8000-000000002503",
            TP,
            "after",
        ))
        .await;
        assert_eq!(
            raw.count("SELECT seq FROM messages WHERE id = '01900000-0000-7000-8000-000000002503'")
                .await,
            6
        );
        let mut events: Vec<i64> = rows(&*dst, "setting_events")
            .await
            .iter()
            .map(|r| r["seq"].as_i64().unwrap())
            .collect();
        events.sort();
        assert_eq!(events, vec![1, 2, 3]);
        raw.execute(&setting_event("user", "z", "1", 9)).await;
        assert_eq!(raw.count("SELECT MAX(seq) FROM setting_events").await, 4);
    }
);

// ---------------------------------------------------------------- settings

store_matrix_raw!(
    settings_newer_wins_both_ways,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                setting("user", "a", "1", 10),
                setting("user", "b", "1", 30),
                setting("user", "d", "5", 10),
                setting(TP, "p", "true", 10),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            setting("user", "a", "2", 20), // newer: the source's wins
            setting("user", "b", "2", 20), // older: the target's is kept
            setting("user", "c", "3", 20), // only on the source
            setting("user", "d", "5", 40), // same value: nothing to record
            setting(SP, "p", "false", 20), // a project scope, remapped, newer
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        let value = |key: &'static str| {
            let dst = dst.clone();
            async move { row(&*dst, "settings", "key", key).await["value"].clone() }
        };
        assert_eq!(value("a").await, json!(2));
        assert_eq!(value("b").await, json!(1));
        assert_eq!(value("c").await, json!(3));
        assert_eq!(value("d").await, json!(5));
        let p = row(&*dst, "settings", "key", "p").await;
        assert_eq!(s(&p, "scope"), Some(TP));
        assert_eq!(p["value"], json!(false));
        assert_eq!(rows(&*dst, "settings").await.len(), 5);
        assert_eq!(report.matched["settings"], 4);
        assert_eq!(report.imported["settings"], 1);
        // One recorded decision per differing value, newest last.
        let events: Vec<ArchiveRow> = rows(&*dst, "setting_events")
            .await
            .into_iter()
            .filter(|r| s(r, "actor") == Some("axl move --merge"))
            .collect();
        assert_eq!(report.added["setting_events"], 3);
        assert_eq!(events.len(), 3, "{events:?}");
        let ev = |key: &str| events.iter().find(|r| s(r, "key") == Some(key)).unwrap();
        assert_eq!(
            (ev("a")["value"].clone(), ev("a")["previous"].clone()),
            (json!(2), json!(1))
        );
        assert_eq!(
            (ev("b")["value"].clone(), ev("b")["previous"].clone()),
            (json!(1), json!(2))
        );
        assert_eq!(s(ev("p"), "scope"), Some(TP));
        assert_eq!(s(ev("a"), "at"), Some("2026-11-29T12:00:00.000000Z"));
        let notes = note(&report, "settings");
        assert!(
            notes
                .iter()
                .any(|n| n.key == "user a" && n.action == MergeAction::TookSource)
        );
        assert!(
            notes
                .iter()
                .any(|n| n.key == "user b" && n.action == MergeAction::KeptTarget)
        );
    }
);

// ---------------------------------------------------------------- remapped references

store_matrix_raw!(
    unmatched_rows_import_with_remapped_refs,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                format!(
                    "INSERT INTO project_wake_settings (project_id, headless_enabled, \
                     headless_harness, max_concurrent_runs, daily_run_cap, max_run_minutes, \
                     max_budget_usd, updated_at) VALUES ('{TP}', FALSE, 'codex', 1, 1, 10, 1.0, \
                     {})",
                    at(1)
                ),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            project(SP2, "github.com/acme/api", 5),
            // A project folded into the one that matches: its reference is set last.
            format!("UPDATE projects SET merged_into = '{SP}' WHERE id = '{SP2}'"),
            task(SK, SP2, &format!("[\"{SP}\",\"{SP2}\"]")),
            format!("INSERT INTO task_projects (task_id, project_id) VALUES ('{SK}', '{SP}')"),
            format!(
                "INSERT INTO runners (id, host, harnesses, projects, paused, can_deliver, \
                 last_seen_at, created_at) VALUES ('01900000-0000-7000-8000-000000001601', \
                 'linux', '[\"codex\"]', '[\"{SP}\"]', FALSE, TRUE, {}, {})",
                at(1),
                at(1)
            ),
            format!(
                "INSERT INTO project_wake_settings (project_id, headless_enabled, \
                 headless_harness, max_concurrent_runs, daily_run_cap, max_run_minutes, \
                 max_budget_usd, updated_at) VALUES ('{SP}', TRUE, 'claude-code', 3, 9, 30, \
                 2.5, {})",
                at(8)
            ),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.imported["projects"], 1);
        let api = row(&*dst, "projects", "id", SP2).await;
        assert_eq!(s(&api, "merged_into"), Some(TP));
        let t = row(&*dst, "tasks", "id", SK).await;
        assert_eq!(s(&t, "project_id"), Some(SP2));
        assert_eq!(t["request_chain"], json!([TP, SP2]));
        assert_eq!(
            s(
                &row(&*dst, "task_projects", "task_id", SK).await,
                "project_id"
            ),
            Some(TP)
        );
        let runner = row(&*dst, "runners", "host", "linux").await;
        assert_eq!(runner["projects"], json!([TP]));
        // Per-project settings: the newer row wins as a whole.
        let wake = row(&*dst, "project_wake_settings", "project_id", TP).await;
        assert_eq!(wake["headless_enabled"], json!(true));
        assert_eq!(s(&wake, "headless_harness"), Some("claude-code"));
        assert_eq!(wake["max_concurrent_runs"], json!(3));
        assert_eq!(rows(&*dst, "project_wake_settings").await.len(), 1);
        assert!(
            note(&report, "project_wake_settings")
                .iter()
                .any(|n| n.action == MergeAction::TookSource)
        );
    }
);

// ---------------------------------------------------------------- usage

store_matrix_raw!(
    usage_records_fold_on_dedupe_key,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let tu = "01900000-0000-7000-8000-000000002701";
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                token(TTK, "t", "hash-t"),
                agent(TA, Some(TP), "mac", "claude-code"),
                session(TS, TA, TTK),
                usage(tu, "req-1", TS, TA, TTK),
                alloc(tu, None, 1),
            ],
        )
        .await;
        let (su1, su2) = (
            "01900000-0000-7000-8000-000000001701",
            "01900000-0000-7000-8000-000000001702",
        );
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            token(STK, "s", "hash-s"),
            agent(SA, Some(SP), "mac", "claude-code"),
            session(SS, SA, STK),
            task(SK, SP, "[]"),
            usage(su1, "req-1", SS, SA, STK),
            usage(su2, "req-2", SS, SA, STK),
            alloc(su1, Some(SK), 1),
            alloc(su1, None, 1),
            alloc(su2, Some(SK), 2),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["usage_records"], 1);
        assert_eq!(report.imported["usage_records"], 1);
        assert_eq!(report.matched["usage_allocations"], 2);
        assert_eq!(report.imported["usage_allocations"], 1);
        assert_eq!(rows(&*dst, "usage_records").await.len(), 2);
        let allocs = rows(&*dst, "usage_allocations").await;
        assert_eq!(allocs.len(), 2, "{allocs:?}");
        assert!(allocs.iter().all(|a| s(a, "usage_id") != Some(su1)));
        let new = row(&*dst, "usage_records", "id", su2).await;
        assert_eq!(s(&new, "session_id"), Some(SS));
        assert_eq!(s(&new, "agent_id"), Some(TA));
    }
);

// ---------------------------------------------------------------- failures

store_matrix_raw!(
    a_failing_row_rolls_back_the_whole_merge,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                setting("user", "a", "1", 1),
            ],
        )
        .await;
        // The target already holds a copy of a source task under the same id, in another
        // project: no natural key matches it, so it is a conflict.
        raw.execute(&project(TP2, "github.com/acme/other", 0)).await;
        raw.execute(&task(SK2, TP2, "[]")).await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            project(SP3, "github.com/acme/fresh", 5),
            setting("user", "a", "2", 9),
            task(SK, SP, "[]"),
            task(SK2, SP, "[]"),
        ])
        .await;
        let before = dst.archive_counts().await.unwrap();
        let err = try_merge(&*dst, &archive, false).await.unwrap_err();
        assert!(
            matches!(&err, StoreError::Archive(axle::store::archive::ArchiveFault::Conflict { table, .. }) if table == "tasks"),
            "{err:?}"
        );
        assert_eq!(dst.archive_counts().await.unwrap(), before);
        assert_eq!(row(&*dst, "settings", "key", "a").await["value"], json!(1));
    }
);

store_matrix_raw!(
    dry_run_writes_nothing,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                agent(TA, Some(TP), "mac", "claude-code"),
                message("01900000-0000-7000-8000-000000002501", TP, "t1"),
                setting("user", "a", "1", 1),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            project(SP3, "github.com/acme/fresh", 5),
            agent(SA, Some(SP), "mac", "claude-code"),
            message("01900000-0000-7000-8000-000000001501", SP, "s1"),
            cursor(SA, SP, 1),
            setting("user", "a", "2", 9),
        ])
        .await;
        let before: BTreeMap<String, Vec<ArchiveRow>> = {
            let mut sink = VecSink::default();
            dst.archive_export(&mut sink).await.unwrap();
            let mut m: BTreeMap<String, Vec<ArchiveRow>> = BTreeMap::new();
            for (t, r) in sink.rows {
                m.entry(t).or_default().push(r);
            }
            m
        };
        let preview = try_merge(&*dst, &archive, true).await.unwrap();
        assert!(preview.dry_run);
        let after: BTreeMap<String, Vec<ArchiveRow>> = {
            let mut sink = VecSink::default();
            dst.archive_export(&mut sink).await.unwrap();
            let mut m: BTreeMap<String, Vec<ArchiveRow>> = BTreeMap::new();
            for (t, r) in sink.rows {
                m.entry(t).or_default().push(r);
            }
            m
        };
        assert_eq!(after, before, "a dry run must write nothing");
        // The counters did not move either.
        raw.execute(&message("01900000-0000-7000-8000-000000002502", TP, "t2"))
            .await;
        assert_eq!(
            raw.count("SELECT seq FROM messages WHERE id = '01900000-0000-7000-8000-000000002502'")
                .await,
            2
        );
        // The real run reports what the preview did.
        let mut real = merge(&*dst, &archive).await;
        assert!(!real.dry_run);
        real.dry_run = true;
        // The target gained one message since the preview, so the offset differs by one.
        assert_eq!(real.message_seq_offset, preview.message_seq_offset + 1);
        real.message_seq_offset = preview.message_seq_offset;
        assert_eq!(real, preview);
        assert_eq!(preview.matched["projects"], 1);
        assert_eq!(preview.imported["projects"], 1);
        assert!(
            note(&preview, "settings")
                .iter()
                .any(|n| n.action == MergeAction::TookSource)
        );
    }
);

// A merge into an empty target is a plain import with the same result.
store_matrix_raw!(
    merge_into_an_empty_target_imports_everything,
    |dst: Arc<dyn Store>, _raw: RawDb| async move {
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            agent(SA, Some(SP), "mac", "claude-code"),
            message("01900000-0000-7000-8000-000000001501", SP, "s1"),
            setting("user", "a", "2", 9),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert!(report.matched.values().all(|n| *n == 0), "{report:?}");
        assert!(report.notes.is_empty());
        assert_eq!(report.message_seq_offset, 0);
        assert_eq!(
            dst.archive_counts().await.unwrap(),
            archive.snapshot.unwrap().counts
        );
    }
);

// ---------------------------------------------------------------- retired rows

// The target renamed its machine: the old agent `(project, mac, claude-code)` is kept,
// folded into the agent of the new name. A source agent of the old name resolves to the
// survivor, the agent the target's own reads (and ownership checks) use.
store_matrix_raw!(
    a_matched_agent_resolves_to_its_survivor_after_a_host_rename,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                token(TTK, "mac", "hash-t"),
                agent(TA, Some(TP), "mac", "claude-code"),
                session(TS, TA, TTK),
            ],
        )
        .await;
        let token_id = axle::domain::TokenId::from(uuid::Uuid::parse_str(TTK).unwrap());
        dst.rename_host(token_id, "macbook", NOW).await.unwrap();
        let survivor = row(&*dst, "agents", "host", "macbook").await;
        let survivor = s(&survivor, "id").unwrap().to_string();
        assert_eq!(
            s(&row(&*dst, "agents", "id", TA).await, "merged_into"),
            Some(survivor.as_str()),
            "the rename keeps the old agent, folded into the new one"
        );
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            token(STK, "laptop", "hash-s"),
            agent(SA, Some(SP), "mac", "claude-code"),
            session(SS, SA, STK),
            task(SK, SP, "[]"),
            format!("UPDATE tasks SET owner_agent_id = '{SA}' WHERE id = '{SK}'"),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["agents"], 1);
        assert_eq!(
            s(&row(&*dst, "sessions", "id", SS).await, "agent_id"),
            Some(survivor.as_str())
        );
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK).await, "owner_agent_id"),
            Some(survivor.as_str())
        );
        assert!(
            note(&report, "agents")
                .iter()
                .any(|n| n.detail.contains(&survivor)),
            "{:?}",
            report.notes
        );
    }
);

store_matrix_raw!(
    pending_merge_only_moves_with_its_pr,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let pr = |task_id: &str, project_id: &str, number: i32| {
            format!(
                "INSERT INTO task_prs (task_id, project_id, repo, number, url, linked_by, linked_at) \
                 VALUES ('{task_id}', '{project_id}', 'acme/web', {number}, \
                 'https://github.com/acme/web/pull/{number}', 'agent', {})",
                at(7)
            )
        };
        let pending = |task_id: &str, number: i32| {
            format!(
                "INSERT INTO pending_pr_merges (task_id, pr_url, uuid, head_sha, method) \
                 VALUES ('{task_id}', 'https://github.com/acme/web/pull/{number}', \
                 '00000000-0000-4000-8000-000000000789', 'abc', 'squash')"
            )
        };
        let target_task = "01900000-0000-7000-8000-000000002401";
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                task(target_task, TP, "[]"),
                pr(target_task, TP, 12),
            ],
        )
        .await;
        let source_other = "01900000-0000-7000-8000-000000001a13";
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            task(SK, SP, "[]"),
            task(source_other, SP, "[]"),
            pr(SK, SP, 12),
            pr(source_other, SP, 13),
            pending(SK, 12),
            pending(source_other, 13),
        ])
        .await;
        merge(&*dst, &archive).await;
        assert!(
            dst.pending_pr_merge(SK.parse().unwrap())
                .await
                .unwrap()
                .is_none()
        );
        let imported = dst
            .pending_pr_merge(source_other.parse().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(imported.pr_url, "https://github.com/acme/web/pull/13");
    }
);

// ---------------------------------------------------------------- late references

// `task_stages` is imported before `delivery_signals`: a stage's signal that folds into the
// target's (same project and delivery id) is matched after the stage is in, and still
// reaches it.
store_matrix_raw!(
    a_signal_remap_reaches_stages_imported_before_it,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let (tsig, ssig) = (
            "01900000-0000-7000-8000-000000002a01",
            "01900000-0000-7000-8000-000000001a01",
        );
        let signal = |id: &str, project: &str| {
            format!(
                "INSERT INTO delivery_signals (id, project_id, kind, source, sha, delivery_id, \
                 outcome, matched, received_at) VALUES ('{id}', '{project}', 'merged', 'github', \
                 'def', 'gh-1', 'applied', 1, {})",
                at(7)
            )
        };
        seed(
            &raw,
            &[project(TP, "github.com/acme/web", 0), signal(tsig, TP)],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            task(SK, SP, "[]"),
            signal(ssig, SP),
            format!(
                "INSERT INTO task_stages (task_id, stage, reached_at, implied, signal_id) VALUES \
                 ('{SK}', 'merged', {}, FALSE, '{ssig}')",
                at(7)
            ),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["delivery_signals"], 1);
        assert_eq!(rows(&*dst, "delivery_signals").await.len(), 1);
        assert_eq!(
            s(&row(&*dst, "task_stages", "task_id", SK).await, "signal_id"),
            Some(tsig)
        );
    }
);

/// `(table, column, referenced table)` for every foreign key in the migrated schema. On
/// Postgres a reference to a scoped table is `(scope_id, col)`; its `scope_id` names no row
/// an archive carries, so it is skipped.
async fn foreign_keys(raw: &RawDb) -> Vec<(String, String, String)> {
    match raw {
        RawDb::Sqlite(pool) => sqlx::query_as(
            "SELECT m.name, p.\"from\", p.\"table\" FROM sqlite_master m, \
             pragma_foreign_key_list(m.name) p WHERE m.type = 'table' \
               AND p.\"from\" <> 'scope_id'",
        )
        .fetch_all(pool)
        .await
        .unwrap(),
        #[cfg(feature = "pg-tests")]
        RawDb::Postgres(pool) => sqlx::query_as(
            "SELECT tc.table_name::text, kcu.column_name::text, ccu.table_name::text
               FROM information_schema.table_constraints tc
               JOIN information_schema.key_column_usage kcu
                 ON kcu.constraint_name = tc.constraint_name
                AND kcu.table_schema = tc.table_schema
               JOIN information_schema.constraint_column_usage ccu
                 ON ccu.constraint_name = tc.constraint_name
                AND ccu.table_schema = tc.table_schema
              WHERE tc.constraint_type = 'FOREIGN KEY' AND tc.table_schema = current_schema()
                AND kcu.column_name <> 'scope_id'",
        )
        .fetch_all(pool)
        .await
        .unwrap(),
    }
}

// The reference inventory a merge remaps through is complete, so a new table or column
// cannot miss a remap: every UUID column of every exported table is its row's own `id`, a
// listed reference or listed as not one; every foreign key in the schema is a listed
// reference to that table; and every column reference to a remappable table imported no
// later than the table it names is relinked after the rows are in.
store_matrix_raw!(
    every_reference_is_inventoried,
    |_dst: Arc<dyn Store>, raw: RawDb| async move {
        use axle::store::archive::{
            Col, NOT_REFERENCES, REFERENCES, REMAPPABLE, RefKind, exported_tables, late_references,
        };
        let listed = |t: &str, c: &str| {
            REFERENCES
                .iter()
                .find(|(rt, rc, _, _)| *rt == t && *rc == c)
        };
        for (table, spec) in exported_tables() {
            for (col, ty) in spec.columns {
                if *ty != Col::Uuid || *col == "id" {
                    continue;
                }
                assert!(
                    listed(table, col).is_some()
                        || NOT_REFERENCES
                            .iter()
                            .any(|(t, c, _)| *t == table && c == col),
                    "{table}.{col} is a UUID column with no entry in merge::REFERENCES (or \
                     NOT_REFERENCES)"
                );
            }
        }
        for (table, col, targets, _) in REFERENCES {
            let spec = exported_tables()
                .find(|(t, _)| t == table)
                .unwrap_or_else(|| panic!("{table} is not exported"))
                .1;
            assert!(
                spec.columns.iter().any(|(c, _)| c == col),
                "{table}.{col} is listed but not exported"
            );
            for t in *targets {
                assert!(
                    exported_tables().any(|(e, _)| e == *t),
                    "{table}.{col} → {t}"
                );
            }
        }
        let fks = foreign_keys(&raw).await;
        assert!(fks.len() > 20, "{fks:?}");
        for (table, col, target) in &fks {
            if exported_tables().all(|(t, _)| t != table) {
                continue;
            }
            let entry = listed(table, col)
                .unwrap_or_else(|| panic!("foreign key {table}.{col} → {target} is not listed"));
            assert!(
                entry.2.contains(&target.as_str()),
                "{table}.{col} → {target}"
            );
        }
        let pos = |t: &str| exported_tables().position(|(e, _)| e == t).unwrap();
        let late = late_references();
        for (table, col, targets, kind) in REFERENCES {
            for target in targets.iter().filter(|t| REMAPPABLE.contains(t)) {
                if pos(table) > pos(target) {
                    continue; // rewritten as the row arrives
                }
                assert_eq!(
                    *kind,
                    RefKind::Column,
                    "{table}.{col} (JSON) names {target}, imported later: it cannot be relinked"
                );
                assert!(
                    late.contains(&(*table, *col, *target)),
                    "{table}.{col} → {target}"
                );
            }
        }
        assert!(late.contains(&("task_stages", "signal_id", "delivery_signals")));
    }
);

// ---------------------------------------------------------------- mail and receipts

// An agent on both sides with a broadcast on the target it has not read yet (and no receipt
// for): the source's cursor, further on, wins, but the broadcast is still due afterwards, as
// a receipt the merge wrote before moving the cursor.
store_matrix_raw!(
    a_cursor_moved_by_the_merge_keeps_the_targets_unread_mail,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let unread = "01900000-0000-7000-8000-000000002501";
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                agent(TA, Some(TP), "mac", "claude-code"),
                cursor(TA, TP, 0),
                message(unread, TP, "unread on the target"),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            agent(SA, Some(SP), "mac", "claude-code"),
            message(
                "01900000-0000-7000-8000-000000001501",
                SP,
                "read on the source",
            ),
            message(
                "01900000-0000-7000-8000-000000001502",
                SP,
                "unread on the source",
            ),
            cursor(SA, SP, 1),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        // The cursor moved past every target message (to the source's 1, shifted by 1)...
        assert_eq!(
            row(&*dst, "agent_cursors", "agent_id", TA).await["acked_seq"],
            json!(2)
        );
        // ...and the target's unread broadcast became an unread receipt first.
        assert_eq!(report.added["message_recipients"], 1);
        let receipt = row(&*dst, "message_recipients", "message_id", unread).await;
        assert_eq!(s(&receipt, "recipient_agent_id"), Some(TA));
        assert_eq!(receipt["read_at"], Value::Null);
        assert_eq!(receipt["acked_at"], Value::Null);
        // The source's own unread broadcast is still after the cursor.
        assert_eq!(
            raw.count("SELECT seq FROM messages WHERE id = '01900000-0000-7000-8000-000000001502'")
                .await,
            3
        );
        // Only that one receipt was written.
        assert_eq!(rows(&*dst, "message_recipients").await.len(), 1);
    }
);

// Both names of a renamed machine exist on both sides: on the target the old agent is
// folded into the new one, so both source agents fold into that one survivor. The source
// holds a receipt of one broadcast under each name; they become one receipt with the
// furthest state of the two instead of a unique-key clash.
store_matrix_raw!(
    receipts_of_two_agents_folded_into_one_survivor_become_one,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                agent(TA2, Some(TP), "macbook", "claude-code"),
                agent(TA, Some(TP), "mac", "claude-code"),
                format!("UPDATE agents SET merged_into = '{TA2}' WHERE id = '{TA}'"),
            ],
        )
        .await;
        let m = "01900000-0000-7000-8000-000000001501";
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            agent(SA, Some(SP), "mac", "claude-code"),
            agent(SA2, Some(SP), "macbook", "claude-code"),
            message(m, SP, "hello"),
            format!(
                "INSERT INTO message_recipients (message_id, recipient_agent_id, delivered_at, \
                 read_at, acked_at) VALUES ('{m}', '{SA}', {}, {}, NULL), \
                 ('{m}', '{SA2}', {}, NULL, {})",
                at(10),
                at(11),
                at(12),
                at(14)
            ),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["agents"], 2);
        assert_eq!(report.matched["message_recipients"], 1);
        let receipts = rows(&*dst, "message_recipients").await;
        assert_eq!(receipts.len(), 1, "{receipts:?}");
        let r = &receipts[0];
        assert_eq!(s(r, "recipient_agent_id"), Some(TA2));
        assert_eq!(s(r, "delivered_at"), Some("2026-11-27T09:10:00.000000Z"));
        assert_eq!(s(r, "read_at"), Some("2026-11-27T09:11:00.000000Z"));
        assert_eq!(s(r, "acked_at"), Some("2026-11-27T09:14:00.000000Z"));
    }
);

/// The receipts on `dst` for `agent`, as `(message body, unread)`, sorted.
async fn receipts_of(dst: &dyn Store, agent: &str) -> Vec<(String, bool)> {
    let bodies: BTreeMap<String, String> = rows(dst, "messages")
        .await
        .iter()
        .map(|m| {
            (
                s(m, "id").unwrap().to_string(),
                s(m, "body").unwrap().to_string(),
            )
        })
        .collect();
    let mut out: Vec<(String, bool)> = rows(dst, "message_recipients")
        .await
        .iter()
        .filter(|r| s(r, "recipient_agent_id") == Some(agent))
        .map(|r| {
            (
                bodies[s(r, "message_id").unwrap()].clone(),
                r["read_at"].is_null() && r["acked_at"].is_null(),
            )
        })
        .collect();
    out.sort();
    out
}

const SM1: &str = "01900000-0000-7000-8000-000000001501";
const SM2: &str = "01900000-0000-7000-8000-000000001502";
const SM3: &str = "01900000-0000-7000-8000-000000001503";

// Two source agents (both names of a machine the target already joined by a rename) fold
// into one survivor with different cutoffs: the newer agent had read up to s3, the older one
// only up to s1. The survivor's cursor ends at s3, and s2 and s3, still due to the older
// agent, arrive as unread receipts.
store_matrix_raw!(
    collapsed_source_cursors_keep_the_lower_cutoffs_mail,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                agent(TA2, Some(TP), "macbook", "claude-code"),
                agent(TA, Some(TP), "mac", "claude-code"),
                format!("UPDATE agents SET merged_into = '{TA2}' WHERE id = '{TA}'"),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            agent(SA, Some(SP), "mac", "claude-code"),
            agent(SA2, Some(SP), "macbook", "claude-code"),
            message(SM1, SP, "s1"),
            message(SM2, SP, "s2"),
            message(SM3, SP, "s3"),
            cursor(SA2, SP, 3),
            cursor(SA, SP, 1),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["agent_cursors"], 1);
        let cursors = rows(&*dst, "agent_cursors").await;
        assert_eq!(cursors.len(), 1, "{cursors:?}");
        assert_eq!(s(&cursors[0], "agent_id"), Some(TA2));
        assert_eq!(cursors[0]["acked_seq"], json!(3));
        assert_eq!(
            receipts_of(&*dst, TA2).await,
            vec![("s2".to_string(), true), ("s3".to_string(), true)]
        );
        assert_eq!(report.added["message_recipients"], 2);
    }
);

// Three cursors on one row: the target's (read up to t1 of t1, t2) and two source agents'
// (up to s3 and up to s1). The row ends at the highest (s3, shifted), and each contributor's
// pending mail stays due: t2 for the target's, s2 and s3 for the lower source cursor.
store_matrix_raw!(
    a_three_way_cursor_collapse_keeps_every_contributors_mail,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                agent(TA2, Some(TP), "macbook", "claude-code"),
                agent(TA, Some(TP), "mac", "claude-code"),
                format!("UPDATE agents SET merged_into = '{TA2}' WHERE id = '{TA}'"),
                message("01900000-0000-7000-8000-000000002501", TP, "t1"),
                message("01900000-0000-7000-8000-000000002502", TP, "t2"),
                cursor(TA2, TP, 1),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            agent(SA, Some(SP), "mac", "claude-code"),
            agent(SA2, Some(SP), "macbook", "claude-code"),
            message(SM1, SP, "s1"),
            message(SM2, SP, "s2"),
            message(SM3, SP, "s3"),
            cursor(SA, SP, 1),
            cursor(SA2, SP, 3),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.message_seq_offset, 2);
        assert_eq!(report.matched["agent_cursors"], 2);
        let cursors = rows(&*dst, "agent_cursors").await;
        assert_eq!(cursors.len(), 1, "{cursors:?}");
        assert_eq!(cursors[0]["acked_seq"], json!(5));
        assert_eq!(
            receipts_of(&*dst, TA2).await,
            vec![
                ("s2".to_string(), true),
                ("s3".to_string(), true),
                ("t2".to_string(), true),
            ]
        );
    }
);

/// `(table, key columns)` for every unique key (primary key, unique constraint, unique
/// index, expression or partial) of every exported table, columns read from its definition.
async fn unique_keys(raw: &RawDb) -> Vec<(String, Vec<String>)> {
    use axle::store::archive::exported_tables;
    // (table, definition text) per unique key.
    let defs: Vec<(String, String)> = match raw {
        RawDb::Sqlite(pool) => {
            let mut out = Vec::new();
            for (table, _) in exported_tables() {
                let idx: Vec<(String, String)> = sqlx::query_as(
                    "SELECT name, origin FROM pragma_index_list(?) WHERE \"unique\" = 1",
                )
                .bind(table)
                .fetch_all(pool)
                .await
                .unwrap();
                for (name, origin) in idx {
                    let def = if origin == "c" {
                        sqlx::query_scalar::<_, String>(
                            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?",
                        )
                        .bind(&name)
                        .fetch_one(pool)
                        .await
                        .unwrap()
                    } else {
                        let cols: Vec<Option<String>> =
                            sqlx::query_scalar("SELECT name FROM pragma_index_info(?)")
                                .bind(&name)
                                .fetch_all(pool)
                                .await
                                .unwrap();
                        let cols: Vec<String> = cols.into_iter().flatten().collect();
                        format!("ON {table} ({})", cols.join(", "))
                    };
                    out.push((table.to_string(), def));
                }
            }
            out
        }
        #[cfg(feature = "pg-tests")]
        RawDb::Postgres(pool) => sqlx::query_as(
            "SELECT t.relname::text, pg_get_indexdef(i.indexrelid)
               FROM pg_index i
               JOIN pg_class t ON t.oid = i.indrelid
               JOIN pg_namespace n ON n.oid = t.relnamespace
              WHERE i.indisunique AND n.nspname = current_schema()",
        )
        .fetch_all(pool)
        .await
        .unwrap(),
    };
    let mut out = Vec::new();
    for (table, def) in defs {
        let Some((_, spec)) = exported_tables().find(|(t, _)| *t == table) else {
            continue;
        };
        let list = def
            .find(" ON ")
            .map(|i| &def[i..])
            .and_then(|d| d.find('(').map(|j| &d[j..]))
            .unwrap_or("");
        let words: Vec<&str> = list
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .collect();
        let cols: Vec<String> = spec
            .columns
            .iter()
            .filter(|(c, _)| words.contains(c))
            .map(|(c, _)| c.to_string())
            .collect();
        out.push((table, cols));
    }
    out
}

// Every unique key that a remap can make two rows equal on (it includes a reference to a
// remappable table) has a collision rule in `merge::COLLISIONS`, so a new unique key over a
// remapped reference cannot abort a merge unnoticed.
store_matrix_raw!(
    every_unique_key_over_a_remapped_reference_has_a_rule,
    |_dst: Arc<dyn Store>, raw: RawDb| async move {
        use axle::store::archive::{COLLISIONS, REFERENCES, REMAPPABLE, RefKind};
        let remapped = |table: &str, col: &str| {
            REFERENCES.iter().any(|(t, c, targets, kind)| {
                *t == table
                    && *c == col
                    && *kind == RefKind::Column
                    && targets.iter().any(|x| REMAPPABLE.contains(x))
            })
        };
        let keys = unique_keys(&raw).await;
        assert!(keys.len() > 20, "{keys:?}");
        assert!(
            keys.iter()
                .any(|(t, c)| t == "message_recipients" && c.len() == 3),
            "the receipts' expression index is read: {keys:?}"
        );
        for (table, cols) in &keys {
            if !cols.iter().any(|c| remapped(table, c)) {
                continue;
            }
            let mut want = cols.clone();
            want.sort();
            assert!(
                COLLISIONS.iter().any(|(t, c, _)| {
                    let mut have: Vec<String> = c.iter().map(|s| s.to_string()).collect();
                    have.sort();
                    *t == table && have == want
                }),
                "unique key {table} ({}) includes a remapped reference but has no rule in \
                 merge::COLLISIONS",
                cols.join(", ")
            );
        }
    }
);

// ---------------------------------------------------------------- forge credentials

fn forge_account(id: &str, external_id: &str, login: &str, min: u32) -> String {
    format!(
        "INSERT INTO forge_accounts (id, forge, host, external_id, account_login, account_kind, \
         app_id, repo_selection, repositories, permissions, events, status, binding, bound_at, \
         refreshed_at, created_at, updated_at) VALUES ('{id}', 'github', 'github.com', \
         '{external_id}', '{login}', 'organization', '123', 'all', '[]', '{{}}', '[]', \
         'active', 'auto', {t}, {t}, {t}, {t})",
        t = at(min)
    )
}

fn forge_credential(id: &str, purpose: &str, sealed: &str, status: &str, min: u32) -> String {
    format!(
        "INSERT INTO forge_credentials (id, forge, host, kind, purpose, sealed, key_id, last4, \
         status, created_by, created_at, updated_at) VALUES ('{id}', 'github', 'github.com', \
         'pat', '{purpose}', '{sealed}', 'k1', 'abcd', '{status}', 'owner', {t}, {t})",
        t = at(min)
    )
}

// The target keeps its own installation binding and its current credential of a slot; a
// source credential for a free slot and a revoked one (history) are imported.
store_matrix_raw!(
    forge_rows_keep_the_target_slot,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                forge_account("01900000-0000-7000-8000-000000002e01", "7", "target", 0),
                forge_credential(
                    "01900000-0000-7000-8000-000000002e02",
                    "read",
                    "dA==",
                    "active",
                    0,
                ),
            ],
        )
        .await;
        let archive = archive_of(&[
            forge_account("01900000-0000-7000-8000-000000001e01", "7", "source", 5),
            forge_account("01900000-0000-7000-8000-000000001e04", "8", "other", 5),
            forge_credential(
                "01900000-0000-7000-8000-000000001e02",
                "read",
                "cw==",
                "active",
                5,
            ),
            forge_credential(
                "01900000-0000-7000-8000-000000001e03",
                "read",
                "",
                "revoked",
                4,
            ),
            forge_credential(
                "01900000-0000-7000-8000-000000001e05",
                "merge",
                "bQ==",
                "active",
                5,
            ),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.matched["forge_accounts"], 1);
        assert_eq!(report.imported["forge_accounts"], 1);
        assert_eq!(report.matched["forge_credentials"], 1);
        assert_eq!(report.imported["forge_credentials"], 2);
        assert_eq!(
            s(
                &row(&*dst, "forge_accounts", "external_id", "7").await,
                "account_login"
            ),
            Some("target")
        );
        let read = row(
            &*dst,
            "forge_credentials",
            "id",
            "01900000-0000-7000-8000-000000002e02",
        )
        .await;
        assert_eq!(s(&read, "sealed"), Some("dA=="));
        assert_eq!(
            s(
                &row(&*dst, "forge_credentials", "purpose", "merge").await,
                "sealed"
            ),
            Some("bQ==")
        );
        assert!(
            note(&report, "forge_credentials")
                .iter()
                .any(|n| n.action == MergeAction::KeptTarget
                    && n.key == "github github.com pat read"),
            "{:?}",
            report.notes
        );
    }
);

// ---------------------------------------------------------------- host aliases

// The machine (its token) was renamed `mac` → `macbook` on the target, which keeps `mac` as
// that token's alias. The source still has agents named `mac`:
// - in a project the target has never seen, the imported agent takes the name `macbook`;
// - in a project where the target already has `macbook`, it folds into that agent, as a
//   rename folds it.
// Either way the imported session resolves to the imported (or survivor) agent, and a new
// session that sends the old name `mac` resolves to the agent that owns the imported task.
store_matrix_raw!(
    imported_agents_follow_the_targets_host_aliases,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        use axle::service::identity::{IdentityInput, IdentityService};
        let ta3 = "01900000-0000-7000-8000-000000002103";
        let (ss2, sk3) = (
            "01900000-0000-7000-8000-000000001302",
            "01900000-0000-7000-8000-000000001403",
        );
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                project(TP2, "github.com/acme/other", 0),
                token(TTK, "mac", "hash-mac"),
                agent(TA, Some(TP), "mac", "claude-code"),
                session(TS, TA, TTK),
                agent(ta3, Some(TP2), "macbook", "claude-code"),
            ],
        )
        .await;
        let token_id = axle::domain::TokenId::from(uuid::Uuid::parse_str(TTK).unwrap());
        dst.rename_host(token_id, "macbook", NOW).await.unwrap();
        assert_eq!(
            dst.host_alias(token_id, "mac").await.unwrap().as_deref(),
            Some("macbook")
        );
        let owned = |task: &str, agent: &str, session: &str| {
            format!(
                "UPDATE tasks SET owner_agent_id = '{agent}', owner_session_id = '{session}', \
                 created_by_agent_id = '{agent}', status = 'claimed' WHERE id = '{task}'"
            )
        };
        let archive = archive_of(&[
            project(SP3, "github.com/acme/fresh", 5),
            project(SP2, "github.com/acme/other", 5),
            token(STK, "mac", "hash-mac"),
            agent(SA, Some(SP3), "mac", "claude-code"),
            agent(SA2, Some(SP2), "mac", "claude-code"),
            session(SS, SA, STK),
            session(ss2, SA2, STK),
            task(SK, SP3, "[]"),
            owned(SK, SA, SS),
            task(sk3, SP2, "[]"),
            owned(sk3, SA2, ss2),
            cursor(SA2, SP2, 0),
        ])
        .await;
        let report = merge(&*dst, &archive).await;

        // A project new to the target: the imported agent is renamed.
        assert_eq!(
            s(&row(&*dst, "agents", "id", SA).await, "host"),
            Some("macbook")
        );
        // A project where the target has `macbook`: folded into it.
        assert_eq!(
            s(&row(&*dst, "agents", "id", SA2).await, "merged_into"),
            Some(ta3)
        );
        assert_eq!(
            s(&row(&*dst, "sessions", "id", ss2).await, "agent_id"),
            Some(ta3)
        );
        assert_eq!(
            s(&row(&*dst, "tasks", "id", sk3).await, "owner_agent_id"),
            Some(ta3)
        );
        assert_eq!(report.removed["agent_cursors"], 1);
        let notes = note(&report, "agents");
        assert!(
            notes.iter().any(|n| n.detail.contains("renamed macbook")),
            "{notes:?}"
        );
        assert!(notes.iter().any(|n| n.detail.contains(ta3)), "{notes:?}");

        let clock = axle::clock::TestClock::new(NOW);
        let resolve = |project: &str, session: axle::domain::SessionId| IdentityInput {
            project_key: Some(project.to_string()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session,
            token: token_id,
        };
        let sid = |s: &str| axle::domain::SessionId::from(uuid::Uuid::parse_str(s).unwrap());
        for (key, session, want, task) in [
            ("github.com/acme/fresh", SS, SA, SK),
            ("github.com/acme/other", ss2, ta3, sk3),
        ] {
            // The imported session resolves (no SessionAgentMismatch) to the agent it is now.
            let again = IdentityService::resolve(&*dst, &clock, resolve(key, sid(session)))
                .await
                .unwrap_or_else(|e| panic!("{key}: the imported session: {e}"));
            assert_eq!(again.agent.id.to_string(), want, "{key}");
            // A new session sending the old name is that agent, the imported task's owner.
            let fresh = IdentityService::resolve(
                &*dst,
                &clock,
                resolve(key, axle::domain::SessionId::new()),
            )
            .await
            .unwrap();
            assert_eq!(fresh.agent.id.to_string(), want, "{key}");
            assert_eq!(
                s(&row(&*dst, "tasks", "id", task).await, "owner_agent_id"),
                Some(want)
            );
        }
    }
);

// ---------------------------------------------------------------- aliases the merge adds

fn host_alias(token: &str, host: &str, to: &str) -> String {
    format!(
        "INSERT INTO host_aliases (token_id, host, to_host, created_at) VALUES ('{token}', \
         '{host}', '{to}', {})",
        at(3)
    )
}

/// The identity a bridge on `token` sending `host` gets in project `key`, for `session`.
async fn resolve_as(
    dst: &dyn Store,
    token: &str,
    host: &str,
    key: &str,
    session: axle::domain::SessionId,
) -> Result<axle::service::identity::Resolved, axle::service::identity::IdentityError> {
    resolve_harness(dst, token, host, "claude-code", key, session).await
}

/// As [`resolve_as`], for a bridge of `harness`.
async fn resolve_harness(
    dst: &dyn Store,
    token: &str,
    host: &str,
    harness: &str,
    key: &str,
    session: axle::domain::SessionId,
) -> Result<axle::service::identity::Resolved, axle::service::identity::IdentityError> {
    use axle::service::identity::{IdentityInput, IdentityService};
    let clock = axle::clock::TestClock::new(NOW);
    IdentityService::resolve(
        dst,
        &clock,
        IdentityInput {
            project_key: Some(key.to_string()),
            folder: None,
            host: host.into(),
            harness: harness.into(),
            session,
            token: axle::domain::TokenId::from(uuid::Uuid::parse_str(token).unwrap()),
        },
    )
    .await
}

fn session_id(s: &str) -> axle::domain::SessionId {
    axle::domain::SessionId::from(uuid::Uuid::parse_str(s).unwrap())
}

/// The machine (one token, same hash on both sides) was renamed `mac` → `macbook` on the
/// source only: the source has `macbook` with `mac` folded into it and the alias
/// `mac → macbook`. The target still runs a session under `mac`, and has an open task that
/// asks for host `mac`.
fn renamed_on_the_source_only() -> (Vec<String>, Vec<String>) {
    let target = vec![
        project(TP, "github.com/acme/web", 0),
        token(TTK, "mac", "hash-mac"),
        agent(TA, Some(TP), "mac", "claude-code"),
        session(TS, TA, TTK),
        task(SK2, TP, "[]"),
        format!("UPDATE tasks SET eligible_host = 'mac' WHERE id = '{SK2}'"),
    ];
    let source = vec![
        project(SP, "github.com/acme/web", 5),
        token(STK, "mac", "hash-mac"),
        host_alias(STK, "mac", "macbook"),
        agent(SA2, Some(SP), "macbook", "claude-code"),
        agent(SA, Some(SP), "mac", "claude-code"),
        format!("UPDATE agents SET merged_into = '{SA2}' WHERE id = '{SA}'"),
        session(SS, SA2, STK),
    ];
    (target, source)
}

// The merge adds the source's alias `mac → macbook` for a token the target also has: the
// target's live `mac` session moves as a rename moves it, and resolves without a mismatch.
store_matrix_raw!(
    target_sessions_follow_an_alias_the_merge_adds,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let (target, source) = renamed_on_the_source_only();
        seed(&raw, &target).await;
        let archive = archive_of(&source).await;
        let report = merge(&*dst, &archive).await;
        // The target's session now runs as the agent named `macbook` (the imported one).
        assert_eq!(
            s(&row(&*dst, "sessions", "id", TS).await, "agent_id"),
            Some(SA2)
        );
        assert_eq!(
            s(&row(&*dst, "agents", "id", TA).await, "merged_into"),
            Some(SA2)
        );
        let again = resolve_as(&*dst, TTK, "mac", "github.com/acme/web", session_id(TS))
            .await
            .unwrap_or_else(|e| panic!("the target's running session: {e}"));
        assert_eq!(again.agent.id.to_string(), SA2);
        assert!(
            note(&report, "agents").iter().any(|n| n
                .detail
                .contains("target agent mac → macbook (alias from source)")),
            "{:?}",
            report.notes
        );
    }
);

// The same merge: the open task that asked for `mac` asks for `macbook`, and the agent the
// machine now resolves to can claim it.
store_matrix_raw!(
    a_task_eligible_for_the_old_host_is_claimable_under_the_new_name,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let (target, source) = renamed_on_the_source_only();
        seed(&raw, &target).await;
        let archive = archive_of(&source).await;
        merge(&*dst, &archive).await;
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK2).await, "eligible_host"),
            Some("macbook")
        );
        let me = resolve_as(
            &*dst,
            TTK,
            "mac",
            "github.com/acme/web",
            axle::domain::SessionId::new(),
        )
        .await
        .unwrap();
        assert_eq!(me.agent.host, "macbook");
        let task = axle::domain::TaskId::from(uuid::Uuid::parse_str(SK2).unwrap());
        let attempt = dst
            .claim_task(
                task,
                &axle::store::ClaimRequest {
                    claimant: axle::store::Claimant {
                        agent: me.agent.id,
                        session: me.session.id,
                        token: axle::domain::TokenId::from(uuid::Uuid::parse_str(TTK).unwrap()),
                        project: me.project.as_ref().map(|p| p.id),
                        harness: me.agent.harness.clone(),
                        host: me.agent.host.clone(),
                    },
                    now: NOW,
                    live_since: NOW - time::Duration::minutes(5),
                    default_ttl: time::Duration::minutes(15),
                    event_id: uuid::Uuid::now_v7(),
                },
            )
            .await
            .unwrap();
        assert!(attempt.eligible, "{attempt:?}");
        assert!(attempt.claimed.is_some(), "{attempt:?}");
    }
);

/// An imported agent `mac` whose sessions use two tokens: the target renamed the first
/// machine to `macbook` (its alias), the second has no alias and is still `mac`.
fn two_machines_one_renamed() -> (Vec<String>, Vec<String>) {
    let ttk2 = "01900000-0000-7000-8000-000000002202";
    let target = vec![
        project(TP2, "github.com/acme/other", 0),
        token(TTK, "first", "hash-first"),
        token(ttk2, "second", "hash-second"),
        host_alias(TTK, "mac", "macbook"),
    ];
    let source = vec![
        project(SP3, "github.com/acme/fresh", 5),
        token(STK, "first", "hash-first"),
        token(STK2, "second", "hash-second"),
        agent(SA, Some(SP3), "mac", "claude-code"),
        session(SS, SA, STK),
        session("01900000-0000-7000-8000-000000001302", SA, STK2),
    ];
    (target, source)
}

// Tokens that disagree: the agent is split, each token's sessions following its own alias.
store_matrix_raw!(
    an_agent_whose_tokens_disagree_is_split,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let ss2 = "01900000-0000-7000-8000-000000001302";
        let (target, source) = two_machines_one_renamed();
        seed(&raw, &target).await;
        let archive = archive_of(&source).await;
        let report = merge(&*dst, &archive).await;
        // The second machine's session stays on `mac`, the first's moves to `macbook`.
        assert_eq!(
            s(&row(&*dst, "agents", "id", SA).await, "host"),
            Some("mac")
        );
        assert_eq!(
            s(&row(&*dst, "sessions", "id", ss2).await, "agent_id"),
            Some(SA)
        );
        let mb = row(&*dst, "agents", "host", "macbook").await;
        let mb = s(&mb, "id").unwrap().to_string();
        assert_eq!(
            s(&row(&*dst, "sessions", "id", SS).await, "agent_id"),
            Some(mb.as_str())
        );
        // Each machine's session resolves to the agent it is on.
        let first = resolve_as(&*dst, TTK, "mac", "github.com/acme/fresh", session_id(SS))
            .await
            .unwrap();
        assert_eq!(first.agent.id.to_string(), mb);
        let ttk2 = "01900000-0000-7000-8000-000000002202";
        let second = resolve_as(&*dst, ttk2, "mac", "github.com/acme/fresh", session_id(ss2))
            .await
            .unwrap();
        assert_eq!(second.agent.id.to_string(), SA);
        assert!(
            note(&report, "agents").iter().any(|n| n
                .detail
                .starts_with("split: the sessions of 1 of its 2 tokens → macbook")),
            "{:?}",
            report.notes
        );
    }
);

// A dry run shows every move (the target agent's rename, the split) and writes nothing.
store_matrix_raw!(
    a_dry_run_shows_every_host_move,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        // The source-only rename of the first scenario, plus an imported agent `mac` in a
        // project new to the target whose sessions use that renamed machine's token and a
        // second machine's (no alias): a target agent moves and an imported agent splits.
        let (target, mut source) = renamed_on_the_source_only();
        source.extend([
            project(SP3, "github.com/acme/fresh", 5),
            token(STK2, "second", "hash-second"),
            agent(SA3, Some(SP3), "mac", "claude-code"),
            session("01900000-0000-7000-8000-000000001303", SA3, STK),
            session("01900000-0000-7000-8000-000000001304", SA3, STK2),
        ]);
        seed(&raw, &target).await;
        let archive = archive_of(&source).await;
        let before = rows(&*dst, "sessions").await;
        let preview = try_merge(&*dst, &archive, true).await.unwrap();
        assert!(preview.dry_run);
        assert_eq!(
            rows(&*dst, "sessions").await,
            before,
            "a dry run moves nothing"
        );
        let agents = note(&preview, "agents");
        assert!(
            agents.iter().any(|n| n
                .detail
                .contains("target agent mac → macbook (alias from source)")),
            "{agents:?}"
        );
        assert!(
            agents.iter().any(|n| n.detail.starts_with("split:")),
            "{agents:?}"
        );
        // The real merge reports the same moves (an agent a move creates gets a new id each
        // run, so ids are masked).
        let real = merge(&*dst, &archive).await;
        let mask = |text: &str| {
            let mut out = text.to_string();
            let mut i = 0;
            while i + 36 <= out.len() {
                if out.is_char_boundary(i)
                    && out.is_char_boundary(i + 36)
                    && uuid::Uuid::parse_str(&out[i..i + 36]).is_ok()
                {
                    out.replace_range(i..i + 36, "<id>");
                }
                i += 1;
            }
            out
        };
        let moves = |r: &MergeReport| {
            note(r, "agents")
                .iter()
                .map(|n| (n.key.clone(), mask(&n.detail)))
                .collect::<Vec<_>>()
        };
        assert_eq!(moves(&real), moves(&preview));
    }
);

/// Overlapping aliases on two machines: on the target, machine A is `mac` and machine B is
/// `macbook`; the source renamed A `mac → macbook` and B `macbook → desktop`. Afterwards A
/// is `macbook` and B is `desktop`, whichever alias is settled first (`a_first` orders the
/// source's alias rows, which are imported, and so settled, by token id): each machine's
/// session is on a live agent of its own name, and the task that asked for `mac` asks for
/// `macbook` and is claimable by A.
async fn overlapping_aliases(dst: Arc<dyn Store>, raw: RawDb, a_first: bool) {
    let (ta, tb) = (TTK, "01900000-0000-7000-8000-000000002202");
    let (sa, sb) = if a_first { (STK, STK2) } else { (STK2, STK) };
    let (ts_b, mac, macbook) = (
        "01900000-0000-7000-8000-000000002302",
        TA,
        "01900000-0000-7000-8000-000000002103",
    );
    seed(
        &raw,
        &[
            project(TP, "github.com/acme/web", 0),
            token(ta, "A", "hash-a"),
            token(tb, "B", "hash-b"),
            agent(mac, Some(TP), "mac", "claude-code"),
            agent(macbook, Some(TP), "macbook", "claude-code"),
            session(TS, mac, ta),
            session(ts_b, macbook, tb),
            task(SK2, TP, "[]"),
            format!("UPDATE tasks SET eligible_host = 'mac' WHERE id = '{SK2}'"),
        ],
    )
    .await;
    let archive = archive_of(&[
        token(sa, "A", "hash-a"),
        token(sb, "B", "hash-b"),
        host_alias(sa, "mac", "macbook"),
        host_alias(sb, "macbook", "desktop"),
    ])
    .await;
    let order: Vec<String> = archive
        .rows
        .iter()
        .filter(|(t, _)| t == "host_aliases")
        .map(|(_, r)| s(r, "host").unwrap().to_string())
        .collect();
    let want: Vec<&str> = if a_first {
        vec!["mac", "macbook"]
    } else {
        vec!["macbook", "mac"]
    };
    assert_eq!(
        order, want,
        "the case settles the aliases in the order it means to"
    );
    merge(&*dst, &archive).await;

    let agent_of = |session: &'static str| {
        let dst = dst.clone();
        async move {
            let id = s(&row(&*dst, "sessions", "id", session).await, "agent_id")
                .unwrap()
                .to_string();
            row(&*dst, "agents", "id", &id).await
        }
    };
    let a = agent_of(TS).await;
    let b = agent_of(ts_b).await;
    assert_eq!(s(&a, "host"), Some("macbook"), "A: {a:?}");
    assert_eq!(a["merged_into"], Value::Null, "A is on a live agent: {a:?}");
    assert_eq!(s(&b, "host"), Some("desktop"), "B: {b:?}");
    assert_eq!(b["merged_into"], Value::Null, "B is on a live agent: {b:?}");
    // Each machine's bridge, sending its old name, resolves to that agent.
    for (token, host, session, agent) in [(ta, "mac", TS, &a), (tb, "macbook", ts_b, &b)] {
        let me = resolve_as(
            &*dst,
            token,
            host,
            "github.com/acme/web",
            session_id(session),
        )
        .await
        .unwrap_or_else(|e| panic!("{host}: {e}"));
        assert_eq!(Some(me.agent.id.to_string().as_str()), s(agent, "id"));
    }
    // The task that asked for A's old name asks for its new one, and A can claim it.
    assert_eq!(
        s(&row(&*dst, "tasks", "id", SK2).await, "eligible_host"),
        Some("macbook")
    );
    let me = resolve_as(
        &*dst,
        ta,
        "mac",
        "github.com/acme/web",
        axle::domain::SessionId::new(),
    )
    .await
    .unwrap();
    let attempt = dst
        .claim_task(
            axle::domain::TaskId::from(uuid::Uuid::parse_str(SK2).unwrap()),
            &axle::store::ClaimRequest {
                claimant: axle::store::Claimant {
                    agent: me.agent.id,
                    session: me.session.id,
                    token: axle::domain::TokenId::from(uuid::Uuid::parse_str(ta).unwrap()),
                    project: me.project.as_ref().map(|p| p.id),
                    harness: me.agent.harness.clone(),
                    host: me.agent.host.clone(),
                },
                now: NOW,
                live_since: NOW - time::Duration::minutes(5),
                default_ttl: time::Duration::minutes(15),
                event_id: uuid::Uuid::now_v7(),
            },
        )
        .await
        .unwrap();
    assert!(attempt.claimed.is_some(), "{attempt:?}");
}

store_matrix_raw!(
    overlapping_aliases_settle_the_same_with_a_first,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        overlapping_aliases(dst, raw, true).await;
    }
);

store_matrix_raw!(
    overlapping_aliases_settle_the_same_with_b_first,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        overlapping_aliases(dst, raw, false).await;
    }
);

/// Claims `task` as a new session of the machine `token` sending `host` in project `key`.
async fn claim_as(
    dst: &dyn Store,
    token: &str,
    host: &str,
    key: &str,
    task: &str,
) -> axle::store::ClaimAttempt {
    claim_harness(dst, token, host, "claude-code", key, task).await
}

/// As [`claim_as`], for a bridge of `harness`.
async fn claim_harness(
    dst: &dyn Store,
    token: &str,
    host: &str,
    harness: &str,
    key: &str,
    task: &str,
) -> axle::store::ClaimAttempt {
    let me = resolve_harness(
        dst,
        token,
        host,
        harness,
        key,
        axle::domain::SessionId::new(),
    )
    .await
    .unwrap_or_else(|e| panic!("{host}/{harness} in {key}: {e}"));
    dst.claim_task(
        axle::domain::TaskId::from(uuid::Uuid::parse_str(task).unwrap()),
        &axle::store::ClaimRequest {
            claimant: axle::store::Claimant {
                agent: me.agent.id,
                session: me.session.id,
                token: axle::domain::TokenId::from(uuid::Uuid::parse_str(token).unwrap()),
                project: me.project.as_ref().map(|p| p.id),
                harness: me.agent.harness.clone(),
                host: me.agent.host.clone(),
            },
            now: NOW,
            live_since: NOW - time::Duration::minutes(5),
            default_ttl: time::Duration::minutes(15),
            event_id: uuid::Uuid::now_v7(),
        },
    )
    .await
    .unwrap()
}

// Two machines both named `mac`, one per project: the source renamed machine A (project
// web) `mac → macbook` and machine B (project api) `mac → desktop`. Each project's task that
// asked for `mac` asks for its own machine's new name, and that project's agent claims it.
store_matrix_raw!(
    host_eligibility_follows_each_projects_own_destination,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let tb = "01900000-0000-7000-8000-000000002202";
        let (agent_b, session_b) = (
            "01900000-0000-7000-8000-000000002103",
            "01900000-0000-7000-8000-000000002302",
        );
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                project(TP2, "github.com/acme/api", 0),
                token(TTK, "A", "hash-a"),
                token(tb, "B", "hash-b"),
                agent(TA, Some(TP), "mac", "claude-code"),
                agent(agent_b, Some(TP2), "mac", "claude-code"),
                session(TS, TA, TTK),
                session(session_b, agent_b, tb),
                task(SK, TP, "[]"),
                task(SK2, TP2, "[]"),
                format!("UPDATE tasks SET eligible_host = 'mac' WHERE id IN ('{SK}', '{SK2}')"),
            ],
        )
        .await;
        let archive = archive_of(&[
            token(STK, "A", "hash-a"),
            token(STK2, "B", "hash-b"),
            host_alias(STK, "mac", "macbook"),
            host_alias(STK2, "mac", "desktop"),
        ])
        .await;
        merge(&*dst, &archive).await;
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK).await, "eligible_host"),
            Some("macbook")
        );
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK2).await, "eligible_host"),
            Some("desktop")
        );
        let a = claim_as(&*dst, TTK, "mac", "github.com/acme/web", SK).await;
        assert!(a.claimed.is_some(), "web: {a:?}");
        let b = claim_as(&*dst, tb, "mac", "github.com/acme/api", SK2).await;
        assert!(b.claimed.is_some(), "api: {b:?}");
    }
);

// On the target, machine B already renamed `macbook → desktop` (its `macbook` agent is a
// tombstone folded into `desktop`). The source renamed machine A `mac → macbook`. A must end
// on a live agent named `macbook`, not on B's `desktop`: B's tombstone moves to a retired name
// that keeps its id, history and fold (B's old id still resolves to `desktop`), and a fresh
// agent takes the name. A's task that asked for `mac` asks for `macbook` and is A's to claim.
store_matrix_raw!(
    a_destination_retired_by_another_machine_gets_a_fresh_agent,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let tb = "01900000-0000-7000-8000-000000002202";
        let (agent_b, session_b) = (
            "01900000-0000-7000-8000-000000002103",
            "01900000-0000-7000-8000-000000002302",
        );
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                token(TTK, "A", "hash-a"),
                token(tb, "B", "hash-b"),
                agent(TA, Some(TP), "mac", "claude-code"),
                agent(agent_b, Some(TP), "macbook", "claude-code"),
                session(TS, TA, TTK),
                session(session_b, agent_b, tb),
                task(SK, TP, "[]"),
                format!("UPDATE tasks SET eligible_host = 'mac' WHERE id = '{SK}'"),
            ],
        )
        .await;
        let b_token = axle::domain::TokenId::from(uuid::Uuid::parse_str(tb).unwrap());
        dst.rename_host(b_token, "desktop", NOW).await.unwrap();
        let desktop = s(&row(&*dst, "agents", "host", "desktop").await, "id")
            .unwrap()
            .to_string();
        assert_eq!(
            s(&row(&*dst, "agents", "id", agent_b).await, "merged_into"),
            Some(desktop.as_str()),
            "B's `macbook` is a tombstone before the merge"
        );
        let archive =
            archive_of(&[token(STK, "A", "hash-a"), host_alias(STK, "mac", "macbook")]).await;
        merge(&*dst, &archive).await;

        let a_agent = s(&row(&*dst, "sessions", "id", TS).await, "agent_id")
            .unwrap()
            .to_string();
        let a_row = row(&*dst, "agents", "id", &a_agent).await;
        assert_eq!(s(&a_row, "host"), Some("macbook"), "{a_row:?}");
        assert_eq!(a_row["merged_into"], Value::Null, "{a_row:?}");
        assert_ne!(a_agent, desktop);
        assert_ne!(a_agent, agent_b, "a fresh agent, not B's old one revived");
        // B's old agent keeps its id and its fold: it still resolves to desktop, under a
        // retired name nobody can send, and no list offers it as a live agent.
        let old_b = row(&*dst, "agents", "id", agent_b).await;
        assert_eq!(
            s(&old_b, "merged_into"),
            Some(desktop.as_str()),
            "{old_b:?}"
        );
        let retired = s(&old_b, "host").unwrap();
        assert!(retired.starts_with("macbook~retired-"), "{old_b:?}");
        let live: Vec<String> = dst
            .list_agents(100)
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.host)
            .collect();
        assert!(!live.iter().any(|h| h.contains("~retired-")), "{live:?}");
        assert!(
            resolve_as(
                &*dst,
                tb,
                retired,
                "github.com/acme/web",
                axle::domain::SessionId::new()
            )
            .await
            .is_err(),
            "the retired name is not a host a bridge can send"
        );
        assert_eq!(
            s(&row(&*dst, "sessions", "id", session_b).await, "agent_id"),
            Some(desktop.as_str()),
            "B stays on desktop"
        );
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK).await, "eligible_host"),
            Some("macbook")
        );
        let a = claim_as(&*dst, TTK, "mac", "github.com/acme/web", SK).await;
        assert!(a.claimed.is_some(), "{a:?}");
        let me = resolve_as(
            &*dst,
            tb,
            "macbook",
            "github.com/acme/web",
            axle::domain::SessionId::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            me.agent.id.to_string(),
            desktop,
            "B's bridge still resolves to desktop"
        );
    }
);

// Tasks that run in more than one project (`task_projects`). Machine A (`mac` in project
// api) becomes `macbook`, machine B (`mac` in project web) becomes `desktop`; project ops
// has no agents.
// - A task of ops that also runs in api: api moved `mac` to `macbook` only, so it asks for
//   `macbook`, and A (in api) claims it.
// - A task of web that also runs in api: its projects disagree (`desktop`, `macbook`), so it
//   keeps `mac`.
store_matrix_raw!(
    participating_projects_decide_host_eligibility_too,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let tb = "01900000-0000-7000-8000-000000002202";
        let tp3 = "01900000-0000-7000-8000-000000002003";
        let (agent_b, session_b) = (
            "01900000-0000-7000-8000-000000002103",
            "01900000-0000-7000-8000-000000002302",
        );
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                project(TP2, "github.com/acme/api", 0),
                project(tp3, "github.com/acme/ops", 0),
                token(TTK, "A", "hash-a"),
                token(tb, "B", "hash-b"),
                agent(TA, Some(TP2), "mac", "claude-code"),
                agent(agent_b, Some(TP), "mac", "claude-code"),
                session(TS, TA, TTK),
                session(session_b, agent_b, tb),
                task(SK, tp3, "[]"),
                task(SK2, TP, "[]"),
                format!(
                    "INSERT INTO task_projects (task_id, project_id) VALUES ('{SK}', '{TP2}'), \
                     ('{SK2}', '{TP2}')"
                ),
                format!("UPDATE tasks SET eligible_host = 'mac' WHERE id IN ('{SK}', '{SK2}')"),
            ],
        )
        .await;
        let archive = archive_of(&[
            token(STK, "A", "hash-a"),
            token(STK2, "B", "hash-b"),
            host_alias(STK, "mac", "macbook"),
            host_alias(STK2, "mac", "desktop"),
        ])
        .await;
        merge(&*dst, &archive).await;
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK).await, "eligible_host"),
            Some("macbook"),
            "owned by ops, runs in api: api's one destination"
        );
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK2).await, "eligible_host"),
            Some("mac"),
            "web and api disagree: the old name stays"
        );
        let a = claim_as(&*dst, TTK, "mac", "github.com/acme/api", SK).await;
        assert!(a.claimed.is_some(), "{a:?}");
    }
);

// Two machines named `mac` in one project, with different harnesses: A runs Codex and moves
// to `macbook`, B runs Claude Code and moves to `desktop`. A task restricted to Codex can only
// be A's, so it asks for `macbook` and A claims it there; a task any harness may take sees
// both destinations and keeps `mac`.
store_matrix_raw!(
    host_eligibility_counts_only_destinations_of_the_tasks_harness,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let tb = "01900000-0000-7000-8000-000000002202";
        let (agent_b, session_b) = (
            "01900000-0000-7000-8000-000000002103",
            "01900000-0000-7000-8000-000000002302",
        );
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                token(TTK, "A", "hash-a"),
                token(tb, "B", "hash-b"),
                agent(TA, Some(TP), "mac", "codex"),
                agent(agent_b, Some(TP), "mac", "claude-code"),
                session(TS, TA, TTK),
                session(session_b, agent_b, tb),
                task(SK, TP, "[]"),
                task(SK2, TP, "[]"),
                format!(
                    "UPDATE tasks SET eligible_host = 'mac', eligible_harness = 'codex' \
                     WHERE id = '{SK}'"
                ),
                format!("UPDATE tasks SET eligible_host = 'mac' WHERE id = '{SK2}'"),
            ],
        )
        .await;
        let archive = archive_of(&[
            token(STK, "A", "hash-a"),
            token(STK2, "B", "hash-b"),
            host_alias(STK, "mac", "macbook"),
            host_alias(STK2, "mac", "desktop"),
        ])
        .await;
        merge(&*dst, &archive).await;
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK).await, "eligible_host"),
            Some("macbook"),
            "only the Codex machine could take it"
        );
        assert_eq!(
            s(&row(&*dst, "tasks", "id", SK2).await, "eligible_host"),
            Some("mac"),
            "either machine could take it, and they moved apart"
        );
        let a = claim_harness(&*dst, TTK, "mac", "codex", "github.com/acme/web", SK).await;
        assert!(a.claimed.is_some(), "{a:?}");
    }
);

// A two-hop chain: the target renamed the machine `mac → macbook` (alias `mac → macbook`),
// the source renamed it again `macbook → desktop`. After the merge the machine is `desktop`,
// and its alias `mac` leads there too, so a bridge that still sends its oldest name resolves
// to the agent its session is on (no session/agent mismatch). The dry run lists the rewrite.
store_matrix_raw!(
    a_chain_of_aliases_leads_to_the_final_name,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                token(TTK, "mac", "hash-mac"),
                agent(TA, Some(TP), "mac", "claude-code"),
                session(TS, TA, TTK),
            ],
        )
        .await;
        let token_id = axle::domain::TokenId::from(uuid::Uuid::parse_str(TTK).unwrap());
        dst.rename_host(token_id, "macbook", NOW).await.unwrap();
        assert_eq!(
            dst.host_alias(token_id, "mac").await.unwrap().as_deref(),
            Some("macbook")
        );
        let archive = archive_of(&[
            token(STK, "mac", "hash-mac"),
            host_alias(STK, "macbook", "desktop"),
        ])
        .await;
        let rewrite = |r: &MergeReport| {
            note(r, "host_aliases")
                .iter()
                .any(|n| n.key == "mac" && n.detail.starts_with("now leads to desktop"))
        };
        let preview = try_merge(&*dst, &archive, true).await.unwrap();
        assert!(
            rewrite(&preview),
            "the dry run lists it: {:?}",
            preview.notes
        );
        assert_eq!(
            dst.host_alias(token_id, "mac").await.unwrap().as_deref(),
            Some("macbook"),
            "a dry run rewrites nothing"
        );
        let report = merge(&*dst, &archive).await;
        assert!(rewrite(&report), "{:?}", report.notes);
        assert_eq!(
            dst.host_alias(token_id, "mac").await.unwrap().as_deref(),
            Some("desktop")
        );
        assert_eq!(
            dst.host_alias(token_id, "macbook")
                .await
                .unwrap()
                .as_deref(),
            Some("desktop")
        );
        for host in ["mac", "macbook"] {
            let me = resolve_as(&*dst, TTK, host, "github.com/acme/web", session_id(TS))
                .await
                .unwrap_or_else(|e| panic!("a bridge sending {host}: {e}"));
            assert_eq!(me.agent.host, "desktop", "{host}");
        }
    }
);

// One slot, `(web, macbook, claude-code)`, retired twice: first machine B's old `macbook`
// (a tombstone of its rename to `desktop`) when machine A takes the name, then A's
// `macbook` (a tombstone of A's later rename to `studio`) when machine C takes it. Both
// retired agents are UUIDv7 ids made moments apart, so their leading digits match; their
// retired names still differ and the second merge commits.
store_matrix_raw!(
    a_slot_retired_twice_keeps_distinct_retired_names,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        let (tb, tc) = (
            "01900000-0000-7000-8000-000000002202",
            "01900000-0000-7000-8000-000000002203",
        );
        let (agent_b, agent_c) = (
            "01900000-0000-7000-8000-000000002103",
            "01900000-0000-7000-8000-000000002104",
        );
        let (session_b, session_c) = (
            "01900000-0000-7000-8000-000000002302",
            "01900000-0000-7000-8000-000000002303",
        );
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                token(TTK, "A", "hash-a"),
                token(tb, "B", "hash-b"),
                token(tc, "C", "hash-c"),
                agent(TA, Some(TP), "mac", "claude-code"),
                agent(agent_b, Some(TP), "old", "claude-code"),
                agent(agent_c, Some(TP), "mini", "claude-code"),
                session(TS, TA, TTK),
                session(session_b, agent_b, tb),
                session(session_c, agent_c, tc),
            ],
        )
        .await;
        let id = |t: &str| axle::domain::TokenId::from(uuid::Uuid::parse_str(t).unwrap());
        // B becomes `macbook` (a new agent, made now) and then `desktop`: the slot holds
        // B's tombstone.
        dst.rename_host(id(tb), "macbook", NOW).await.unwrap();
        dst.rename_host(id(tb), "desktop", NOW).await.unwrap();
        // First merge: A takes `macbook` (B's tombstone is retired, a fresh agent made).
        let first =
            archive_of(&[token(STK, "A", "hash-a"), host_alias(STK, "mac", "macbook")]).await;
        merge(&*dst, &first).await;
        // A moves on to `studio`: the slot now holds A's tombstone.
        dst.rename_host(id(TTK), "studio", NOW).await.unwrap();
        // Second merge: C takes `macbook`, retiring the same slot again.
        let second = archive_of(&[
            token(STK2, "C", "hash-c"),
            host_alias(STK2, "mini", "macbook"),
        ])
        .await;
        merge(&*dst, &second).await;

        let agents = rows(&*dst, "agents").await;
        let retired: Vec<&ArchiveRow> = agents
            .iter()
            .filter(|a| s(a, "host").is_some_and(|h| h.starts_with("macbook~retired-")))
            .collect();
        assert_eq!(retired.len(), 2, "{agents:?}");
        for r in &retired {
            let id = s(r, "id").unwrap();
            assert_eq!(s(r, "host"), Some(format!("macbook~retired-{id}").as_str()));
            assert!(!r["merged_into"].is_null(), "each keeps its fold: {r:?}");
        }
        // C's session is on the one live `macbook`.
        let c = s(&row(&*dst, "sessions", "id", session_c).await, "agent_id")
            .unwrap()
            .to_string();
        let c_row = row(&*dst, "agents", "id", &c).await;
        assert_eq!(s(&c_row, "host"), Some("macbook"));
        assert_eq!(c_row["merged_into"], Value::Null);
    }
);

/// One machine (one token) with opposite rename histories: on the target it went
/// `old → new` (alias `old → new`, a live `new` in project web), on the source `new → old`
/// (alias `new → old`, a live `old` in project api). Together the aliases form a cycle, which
/// the merge does not guess at: the target's alias is kept, the source's dropped, the
/// contradiction reported, and every running bridge still resolves to the agent its session
/// is on. `(old, new)` is `(A, B)` or `(B, A)`, so the cycle is entered from either name.
async fn opposite_histories(dst: Arc<dyn Store>, raw: RawDb, old: &str, new: &str) {
    seed(
        &raw,
        &[
            project(TP, "github.com/acme/web", 0),
            project(TP2, "github.com/acme/api", 0),
            token(TTK, "mac", "hash-mac"),
            agent(TA, Some(TP), old, "claude-code"),
            session(TS, TA, TTK),
        ],
    )
    .await;
    let token_id = axle::domain::TokenId::from(uuid::Uuid::parse_str(TTK).unwrap());
    dst.rename_host(token_id, new, NOW).await.unwrap();
    let archive = archive_of(&[
        project(SP2, "github.com/acme/api", 5),
        token(STK, "mac", "hash-mac"),
        host_alias(STK, new, old),
        agent(SA, Some(SP2), old, "claude-code"),
        session(SS, SA, STK),
    ])
    .await;
    let preview = try_merge(&*dst, &archive, true).await.unwrap();
    let contradiction = |r: &MergeReport| {
        note(r, "host_aliases")
            .iter()
            .any(|n| n.key == new && n.detail.starts_with("contradiction for token"))
    };
    assert!(
        contradiction(&preview),
        "the dry run reports it: {:?}",
        preview.notes
    );
    let report = merge(&*dst, &archive).await;
    assert!(contradiction(&report), "{:?}", report.notes);
    // The target's alias stands, alone.
    assert_eq!(
        dst.host_alias(token_id, old).await.unwrap().as_deref(),
        Some(new)
    );
    assert_eq!(dst.host_alias(token_id, new).await.unwrap(), None);
    // Every bridge resolves to the agent its session is on: web's (sending the new name, or
    // the old one it started with) and api's imported one (sending the old name).
    for (host, key, session) in [
        (new, "github.com/acme/web", TS),
        (old, "github.com/acme/web", TS),
        (old, "github.com/acme/api", SS),
    ] {
        let me = resolve_as(&*dst, TTK, host, key, session_id(session))
            .await
            .unwrap_or_else(|e| panic!("{host} in {key}: {e}"));
        assert_eq!(me.agent.host, new, "{host} in {key}");
        assert_eq!(
            s(&row(&*dst, "sessions", "id", session).await, "agent_id"),
            Some(me.agent.id.to_string().as_str())
        );
    }
}

store_matrix_raw!(
    opposite_rename_histories_keep_the_targets_alias_a_to_b,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        opposite_histories(dst, raw, "A", "B").await;
    }
);

store_matrix_raw!(
    opposite_rename_histories_keep_the_targets_alias_b_to_a,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        opposite_histories(dst, raw, "B", "A").await;
    }
);

// ---------------------------------------------------------------- findings

fn finding(id: &str, project: &str, title: &str, min: u32) -> String {
    format!(
        "INSERT INTO project_findings (id, project_id, kind, title, paths, symbol, fold_key, \
         status, created_at, updated_at, search) VALUES ('{id}', '{project}', 'fact', '{title}', \
         '[\"src/a.rs\"]', 'run', 'src/a.rs#run', 'open', {t}, {t}, '{title}')",
        t = at(min)
    )
}

// The same project on both sides with an open note on one fold key: the target's stays open,
// the imported one (and its history) arrives superseded.
store_matrix_raw!(
    an_open_finding_twin_arrives_superseded,
    |dst: Arc<dyn Store>, raw: RawDb| async move {
        const TF: &str = "01900000-0000-7000-8000-000000002f01";
        const SF: &str = "01900000-0000-7000-8000-000000001f01";
        seed(
            &raw,
            &[
                project(TP, "github.com/acme/web", 0),
                finding(TF, TP, "target note", 1),
            ],
        )
        .await;
        let archive = archive_of(&[
            project(SP, "github.com/acme/web", 5),
            finding(SF, SP, "source note", 6),
            format!(
                "INSERT INTO project_finding_events (finding_id, seq, event, at) VALUES \
                 ('{SF}', 1, 'posted', {})",
                at(6)
            ),
        ])
        .await;
        let report = merge(&*dst, &archive).await;
        assert_eq!(report.imported["project_findings"], 1);
        assert_eq!(
            s(&row(&*dst, "project_findings", "id", TF).await, "status"),
            Some("open")
        );
        let src = row(&*dst, "project_findings", "id", SF).await;
        assert_eq!(s(&src, "status"), Some("superseded"));
        assert_eq!(s(&src, "project_id"), Some(TP));
        assert_eq!(rows(&*dst, "project_finding_events").await.len(), 1);
        assert!(
            note(&report, "project_findings")
                .iter()
                .any(|n| n.action == MergeAction::KeptTarget),
            "{:?}",
            report.notes
        );
    }
);
