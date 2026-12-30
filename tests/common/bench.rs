//! Batch seeding for the stats benches (`tests/bench_stats.rs`): a server's worth of usage,
//! sessions, tasks and engine log rows, written with `INSERT … SELECT` over a generated
//! number series (one statement per table, so a million rows take seconds, not minutes).
//!
//! The sizes are the full-scale dataset times `AXL_BENCH_SCALE` (default `0.1`):
//! 1,000,000 usage records over 400 days (five sessions at a time; about 17% split across
//! two tasks), 30 agents in 5 projects, 5 models, 6,000 sessions (30 live, a tenth hidden), 50,000 tasks with their
//! events and delivery stages, 200,000 engine observations over 30 days and 6,000 PR
//! snapshots, 200,000 merges and 100,000 owner-wait episodes. `AXL_BENCH_SCALE=1` is the
//! full dataset.
//!
//! Every row is in the database's default scope. Values are arithmetic on the row number, so
//! two runs seed the same data.
#![allow(dead_code)]

use axle::domain::TokenId;
use time::OffsetDateTime;

use super::RawDb;

pub const PROJECTS: i64 = 5;
pub const AGENTS: i64 = 30;
pub const REPOS: i64 = 20;
const DAY: i64 = 86_400;

/// The dataset's row counts at a scale.
#[derive(Debug, Clone, Copy)]
pub struct Sizes {
    pub usage: i64,
    pub sessions: i64,
    pub tasks: i64,
    pub observations: i64,
    pub snapshots: i64,
    pub merges: i64,
    pub waits: i64,
}

impl Sizes {
    /// The full dataset times `scale`, with floors that keep every shape present.
    pub fn at(scale: f64) -> Self {
        let n = |full: f64, floor: i64| ((full * scale) as i64).max(floor);
        Sizes {
            usage: n(1_000_000.0, 1_000),
            sessions: n(6_000.0, AGENTS * 4),
            tasks: n(50_000.0, 200),
            observations: n(200_000.0, 1_000),
            snapshots: n(6_000.0, REPOS * 5),
            merges: n(200_000.0, 1_000),
            waits: n(100_000.0, 500),
        }
    }

    /// `Sizes::at` the scale in `AXL_BENCH_SCALE` (default `0.1`).
    pub fn from_env() -> Self {
        Self::at(scale())
    }
}

/// `AXL_BENCH_SCALE`, default `0.1`.
pub fn scale() -> f64 {
    std::env::var("AXL_BENCH_SCALE")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|s: &f64| *s > 0.0)
        .unwrap_or(0.1)
}

/// The seeder of one test database: its raw pool, the scope to write and the dataset's `now`
/// (whole seconds; every timestamp is an offset back from it).
pub struct Seeder {
    pub raw: RawDb,
    pub now: OffsetDateTime,
    pub sizes: Sizes,
    pub token: TokenId,
    scope: String,
}

impl Seeder {
    pub async fn new(raw: RawDb, token: TokenId, sizes: Sizes) -> Self {
        let scope = if raw.is_sqlite() {
            let id = raw
                .text("SELECT id FROM scopes WHERE name = 'default'")
                .await;
            format!("'{id}'")
        } else {
            "axl_current_scope()".to_string()
        };
        let now = OffsetDateTime::now_utc().replace_nanosecond(0).unwrap();
        Seeder {
            raw,
            now,
            sizes,
            token,
            scope,
        }
    }

    pub fn backend(&self) -> &'static str {
        if self.raw.is_sqlite() {
            "sqlite"
        } else {
            "postgres"
        }
    }

    /// `WITH n(i)`: the numbers `0..count` (a recursive CTE on SQLite, `generate_series` on
    /// Postgres, as `bigint` so the arithmetic below does not overflow).
    fn numbers(&self, count: i64) -> String {
        if self.raw.is_sqlite() {
            format!(
                "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i + 1 < {count})"
            )
        } else {
            format!("WITH n(i) AS (SELECT generate_series(0::bigint, {count} - 1))")
        }
    }

    /// A uuid for row `expr` of kind `tag`: `<tag>-0000-4000-8000-<expr>` in hex.
    fn uid(&self, tag: u32, expr: &str) -> String {
        if self.raw.is_sqlite() {
            format!("printf('{tag:08x}-0000-4000-8000-%012x', {expr})")
        } else {
            format!(
                "('{tag:08x}-0000-4000-8000-' || lpad(to_hex(({expr})::bigint), 12, '0'))::uuid"
            )
        }
    }

    /// The timestamp `secs` seconds (an SQL expression) before `now`, in the backend's form.
    fn ago(&self, secs: &str) -> String {
        if self.raw.is_sqlite() {
            let base = self
                .now
                .format(time::macros::format_description!(
                    "[year]-[month]-[day] [hour]:[minute]:[second]"
                ))
                .unwrap();
            format!(
                "(strftime('%Y-%m-%dT%H:%M:%f', '{base}', '-' || ({secs}) || ' seconds') || '000Z')"
            )
        } else {
            let base = self
                .now
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap();
            format!("(timestamptz '{base}' - ({secs}) * interval '1 second')")
        }
    }

    fn json(&self, literal: &str) -> String {
        if self.raw.is_sqlite() {
            format!("'{literal}'")
        } else {
            format!("'{literal}'::jsonb")
        }
    }

    /// Runs one seed statement. A failure names the step (`label`), never the SQL: the
    /// statement carries generated ids.
    async fn run(&self, label: &'static str, sql: String) {
        if let Err(e) = self.raw.execute_raw(&sql).await {
            panic!("bench seed step `{label}` failed: {e}");
        }
    }

    pub fn project_id(&self, p: i64) -> uuid::Uuid {
        id_of(1, p)
    }

    /// Projects, agents and sessions. Agent `a` is in project `a % 5` with harness `a % 3`;
    /// session `j` belongs to agent `j % 30`. Sessions `0..30` are live (heard from ten
    /// seconds ago), the rest last heard from spread over 400 days, every tenth hidden.
    pub async fn base(&self) {
        let scope = &self.scope;
        let at = self.ago("0");
        let (n, uid) = (self.numbers(PROJECTS), self.uid(1, "i"));
        self.run(
            "projects",
            format!(
                "{n} INSERT INTO projects (scope_id, id, key, display_name, created_at)
             SELECT {scope}, {uid}, 'bench/p' || i, 'bench p' || i, {at} FROM n"
            ),
        )
        .await;
        let n = self.numbers(AGENTS);
        let (agent, project) = (self.uid(2, "i"), self.uid(1, "i % 5"));
        self.run(
            "agents",
            format!(
                "{n} INSERT INTO agents (scope_id, id, project_id, host, harness, created_at)
             SELECT {scope}, {agent}, {project}, 'host' || (i % 6),
                    CASE i % 3 WHEN 0 THEN 'claude-code' WHEN 1 THEN 'codex' ELSE 'opencode' END,
                    {at} FROM n"
            ),
        )
        .await;
        let s = self.sizes.sessions;
        let n = self.numbers(s);
        let (session, agent) = (self.uid(3, "i"), self.uid(2, "i % 30"));
        let heard = self.ago(&format!(
            "CASE WHEN i < {AGENTS} THEN 10 ELSE 600 + i * {} / {s} END",
            400 * DAY
        ));
        let started = self.ago(&format!("1800 + i * {} / {s}", 400 * DAY));
        let hidden = self.ago("0");
        let token = self.token;
        let token = self.text_uuid(&token.to_string());
        self.run(
            "sessions",
            format!(
                "{n} INSERT INTO sessions (scope_id, id, agent_id, token_id, started_at,
                                       last_heartbeat_at, last_tool_call_at, hidden_at)
             SELECT {scope}, {session}, {agent}, {token}, {started}, {heard}, {heard},
                    CASE WHEN i >= {AGENTS} AND i % 10 = 9 THEN {hidden} END FROM n"
            ),
        )
        .await;
    }

    fn text_uuid(&self, id: &str) -> String {
        if self.raw.is_sqlite() {
            format!("'{id}'")
        } else {
            format!("'{id}'::uuid")
        }
    }

    /// Tasks over 400 days: 70% done (with `in_pr` and `merged` stages), 5% cancelled, 5%
    /// open, 10% claimed by session `i % 30` (live), 5% review, 5% blocked; a `created`
    /// event each, a `claimed` event for each that left `open`, a `done` event for each done.
    pub async fn tasks(&self) {
        let scope = &self.scope;
        let t = self.sizes.tasks;
        let n = self.numbers(t);
        let back = format!("7200 + i * {} / {t}", 400 * DAY);
        let created = self.ago(&back);
        let done = self.ago(&format!("{back} - 3600"));
        let (task, project) = (self.uid(20, "i"), self.uid(1, "(i % 30) % 5"));
        let (owner_s, owner_a) = (self.uid(3, "i % 30"), self.uid(2, "i % 30"));
        let status = "CASE WHEN i % 20 < 14 THEN 'done' WHEN i % 20 = 14 THEN 'cancelled'
                           WHEN i % 20 = 15 THEN 'open' WHEN i % 20 IN (16, 19) THEN 'claimed'
                           WHEN i % 20 = 17 THEN 'review' ELSE 'blocked' END";
        self.run(
            "tasks",
            format!(
                "{n} INSERT INTO tasks (scope_id, id, project_id, title, status, owner_session_id,
                                    owner_agent_id, created_at, updated_at, done_at,
                                    delivery_stage)
             SELECT {scope}, {task}, {project}, 'bench task ' || i, {status},
                    CASE WHEN i % 20 IN (16, 19) THEN {owner_s} END,
                    CASE WHEN i % 20 IN (16, 19) THEN {owner_a} END,
                    {created}, {done},
                    CASE WHEN i % 20 < 14 THEN {done} END,
                    CASE WHEN i % 20 < 14 THEN 'merged' END
               FROM n"
            ),
        )
        .await;
        let claimed = self.ago(&format!("{back} - 600"));
        for (tag, kind, at, filter, actor) in [
            (21, "created", created.clone(), "1 = 1", "NULL".to_string()),
            (22, "claimed", claimed, "i % 20 <> 15", owner_s.clone()),
            (23, "done", done.clone(), "i % 20 < 14", owner_s.clone()),
        ] {
            let id = self.uid(tag, "i");
            self.run(
                "task_events",
                format!(
                    "{n} INSERT INTO task_events (scope_id, id, task_id, kind, actor_session_id,
                                              created_at)
                 SELECT {scope}, {id}, {task}, '{kind}', {actor}, {at} FROM n WHERE {filter}"
                ),
            )
            .await;
        }
        for (stage, secs) in [("in_pr", 1800), ("merged", 3600)] {
            let at = self.ago(&format!("{back} - {secs}"));
            self.run(
                "task_stages",
                format!(
                    "{n} INSERT INTO task_stages (scope_id, task_id, stage, reached_at, implied)
                 SELECT {scope}, {task}, '{stage}', {at}, FALSE FROM n WHERE i % 20 < 14"
                ),
            )
            .await;
        }
    }

    /// Usage records spread evenly over 400 days (newest first), about 104 an hour. Five
    /// sessions work at a time, each for 8 hours (session `(h / 8) * 5 + i % 5` of hour `h`,
    /// modulo the sessions seeded), each in one model, billed by its agent (every fourth
    /// agent `api`), on a task that changes every two hours; a seventh of the records are on
    /// "no task" and a fifth of the rest split across two tasks. Seed `base` and `tasks`
    /// first.
    pub async fn usage(&self) {
        let scope = &self.scope;
        let (u, s, t) = (self.sizes.usage, self.sizes.sessions, self.sizes.tasks);
        let hours = 400 * 24;
        let n = self.numbers(u);
        let hour = format!("(i * {hours} / {u})");
        let sess = format!("((({hour} / 8) * 5 + i % 5) % {s})");
        let (id, session) = (self.uid(10, "i"), self.uid(3, &sess));
        let (agent, project) = (
            self.uid(2, &format!("({sess} % 30)")),
            self.uid(1, &format!("(({sess} % 30) % 5)")),
        );
        let at = self.ago(&format!("i * {} / {u}", 400 * DAY));
        let token = self.text_uuid(&self.token.to_string());
        self.run(
            "usage_records",
            format!(
                "{n} INSERT INTO usage_records (scope_id, id, harness, dedupe_key, session_id,
                     agent_id, project_id, token_id, model, input_tokens, output_tokens,
                     cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
                     reasoning_tokens, billing, cost_micros, parser, occurred_at, received_at)
             SELECT {scope}, {id},
                    CASE ({sess} % 30) % 3 WHEN 0 THEN 'claude-code' WHEN 1 THEN 'codex'
                         ELSE 'opencode' END,
                    'k' || i, {session}, {agent}, {project}, {token},
                    CASE {sess} % 5 WHEN 0 THEN 'claude-opus-5-5' WHEN 1 THEN 'claude-sonnet-5'
                         WHEN 2 THEN 'gpt-6-codex' WHEN 3 THEN 'gpt-6-mini'
                         ELSE 'claude-haiku-5' END,
                    100 + i % 900, 50 + i % 400, (i % 3) * 100, 0, 1000 + i % 5000, 0,
                    CASE WHEN ({sess} % 30) % 4 = 0 THEN 'api' ELSE 'subscription' END,
                    CASE WHEN i % 50 = 0 THEN NULL ELSE 10 + i % 1000 END,
                    'bench/1', {at}, {at}
               FROM n"
            ),
        )
        .await;
        let split = "i % 7 <> 0 AND (i / 5) % 5 = 0";
        let task = format!("((({hour} / 2) * 5 + i % 5) % {t})");
        let (first, second) = (
            self.uid(20, &task),
            self.uid(20, &format!("(({task} + 1) % {t})")),
        );
        self.run(
            "usage_allocations",
            format!(
                "{n} INSERT INTO usage_allocations (scope_id, usage_id, task_id, parts)
             SELECT {scope}, {id}, CASE WHEN i % 7 = 0 THEN NULL ELSE {first} END,
                    CASE WHEN {split} THEN 2 ELSE 1 END FROM n"
            ),
        )
        .await;
        self.run(
            "usage_allocations (second task)",
            format!(
                "{n} INSERT INTO usage_allocations (scope_id, usage_id, task_id, parts)
             SELECT {scope}, {id}, {second}, 2 FROM n WHERE {split}"
            ),
        )
        .await;
    }

    /// The usage rollup computed from the seeded raw rows (a seed writes no deltas).
    pub async fn usage_rollup(&self, store: &dyn axle::store::Store) {
        store
            .rebuild_rollup(axle::store::rollup::RollupDomain::Usage, None, self.now)
            .await
            .expect("rebuild the usage rollup");
    }

    /// The task-flow facts and rollup computed from the seeded task rows (a seed writes no
    /// deltas).
    pub async fn task_flow(&self, store: &dyn axle::store::Store) {
        store
            .rebuild_rollup(axle::store::rollup::RollupDomain::TaskFlow, None, self.now)
            .await
            .expect("rebuild the task-flow rollup");
    }

    /// The CI episodes computed from the seeded observations (a seed writes no episodes).
    pub async fn ci_episodes(&self, store: &dyn axle::store::Store) {
        store
            .rebuild_rollup(
                axle::store::rollup::RollupDomain::CiEpisodes,
                None,
                self.now,
            )
            .await
            .expect("rebuild the CI episodes");
    }

    /// The delivery-health facts (`/ui/metrics`' Delivery health, Home's line), over 400
    /// days: `merges` merged PRs across 20 repos and 5 projects (every 50th a release PR,
    /// every 30th a revert of the repo's previous merge, every 20th a fix-forward of it),
    /// `waits` answered owner-wait episodes of the three kinds (30 minutes to about 10
    /// hours each) on the seeded tasks, and first push to deployed on every done task's
    /// flow row. Seed `base` and `tasks`, then `task_flow`, first.
    pub async fn delivery(&self) {
        let scope = &self.scope;
        let (m, w, t) = (self.sizes.merges, self.sizes.waits, self.sizes.tasks);
        let n = self.numbers(m);
        let project = self.uid(1, "i % 5");
        let at = self.ago(&format!("i * {} / {m}", 400 * DAY));
        let (yes, no) = if self.raw.is_sqlite() {
            ("1", "0")
        } else {
            ("TRUE", "FALSE")
        };
        self.run(
            "delivery_merges",
            format!(
                "{n} INSERT INTO delivery_merges (scope_id, project_id, repo, number, title,
                     merge_sha, merged_at, merged_by_kind, is_release, is_revert,
                     followup_of_number, followup_kind)
             SELECT {scope}, {project}, 'bench/r' || (i % {REPOS}), 1 + i / {REPOS},
                    'bench merge ' || i, 'm' || i, {at},
                    CASE i % 3 WHEN 0 THEN 'ui' WHEN 1 THEN 'auto' ELSE 'forge' END,
                    CASE WHEN i % 50 = 0 THEN {yes} ELSE {no} END,
                    CASE WHEN i % 30 = 1 THEN {yes} ELSE {no} END,
                    CASE WHEN i % 30 = 1 OR i % 20 = 7 THEN 2 + i / {REPOS} END,
                    CASE WHEN i % 30 = 1 THEN 'revert' WHEN i % 20 = 7 THEN 'fix_forward' END
               FROM n"
            ),
        )
        .await;
        let n = self.numbers(w);
        let (id, task) = (self.uid(60, "i"), self.uid(20, &format!("(i % {t})")));
        let back = format!("i * {} / {w}", 400 * DAY);
        let (ended, started) = (
            self.ago(&back),
            self.ago(&format!("{back} + 1800 + (i % 20) * 1800")),
        );
        self.run(
            "delivery_waits",
            format!(
                "{n} INSERT INTO delivery_waits (scope_id, id, task_id, kind, started_at,
                     ended_at, seen_at, outcome)
             SELECT {scope}, {id}, {task},
                    CASE i % 3 WHEN 0 THEN 'ready_to_merge' WHEN 1 THEN 'plan_approval'
                         ELSE 'blocked_on_you' END,
                    {started}, {ended}, {ended}, 'answered'
               FROM n"
            ),
        )
        .await;
        self.run(
            "task_flow first push to deployed",
            "UPDATE task_flow SET first_push_at = in_pr_at, deployed_at = done_at
              WHERE in_pr_at IS NOT NULL AND done_at IS NOT NULL"
                .to_string(),
        )
        .await;
    }

    /// Engine observations over 30 days across 20 repos (a quarter repo reads, `number = 0`;
    /// a tenth failed, in three error classes) and PR snapshots of those repos (a quarter
    /// open, each with a 1 KB snapshot).
    pub async fn engine(&self) {
        let scope = &self.scope;
        let o = self.sizes.observations;
        let n = self.numbers(o);
        let id = self.uid(30, "i");
        let back = format!("i * {} / {o}", 30 * DAY);
        let (finished, started) = (self.ago(&back), self.ago(&format!("{back} + 1")));
        self.run(
            "engine_observations",
            format!(
                "{n} INSERT INTO engine_observations (scope_id, id, forge, host, repo_path, number,
                     reason, attempt, started_at, finished_at, duration_ms, outcome,
                     error_class, prs_read, written, truncated)
             SELECT {scope}, {id}, 'github', 'github.com', 'bench/r' || (i % {REPOS}),
                    CASE WHEN i % 4 = 0 THEN 0 ELSE 1 + i % 300 END, 'reconcile', 1,
                    {started}, {finished}, 1000,
                    CASE WHEN i % 10 = 0 THEN 'failed' ELSE 'ok' END,
                    CASE WHEN i % 10 = 0 THEN CASE i % 3 WHEN 0 THEN 'rate_limited'
                         WHEN 1 THEN 'timeout' ELSE 'http_5xx' END END,
                    i % 30, 0, FALSE
               FROM n"
            ),
        )
        .await;
        let p = self.sizes.snapshots;
        let n = self.numbers(p);
        let snapshot = self.json(&format!("{{\"pad\":\"{}\"}}", "x".repeat(1000)));
        let taken = self.ago(&format!("i * {DAY} / {p}"));
        self.run(
            "pr_snapshots",
            format!(
                "{n} INSERT INTO pr_snapshots (scope_id, forge, host, repo_path, number, head_sha,
                     base_sha, state, draft, ci, merge_state, snapshot, credential, taken_at)
             SELECT {scope}, 'github', 'github.com', 'bench/r' || (i % {REPOS}),
                    1 + i / {REPOS}, 'h' || i, 'b' || i,
                    CASE WHEN i % 4 = 0 THEN 'open' ELSE 'merged' END, FALSE, 'passing',
                    'clean', {snapshot}, 'app', {taken}
               FROM n"
            ),
        )
        .await;
    }

    /// What `/ui/metrics` reads besides the stage spans, over 120 days: the poller's PR
    /// observations (`sizes.observations`) and the wake log (half as many). Observation `i`
    /// is of repo `i % 20`; ten consecutive rows of a repo share a PR and five a head, so a
    /// head has a CI history to read flakes from. A fifth are review rounds (one to three);
    /// the CI rows alternate failing (two checks) and passing. A quarter of the wake
    /// attempts were refused, and a third are about no task. Seed `base` and `tasks` first.
    pub async fn process(&self) {
        let scope = &self.scope;
        let (o, t, s) = (
            self.sizes.observations,
            self.sizes.tasks,
            self.sizes.sessions,
        );
        let n = self.numbers(o);
        let (id, task) = (self.uid(40, "i"), self.uid(20, &format!("(i % {t})")));
        let at = self.ago(&format!("i * {} / {o}", 120 * DAY));
        let (failing, passing) = (self.json(r#"["build","test"]"#), self.json("[]"));
        self.run(
            "process_observations",
            format!(
                "{n} INSERT INTO process_observations (scope_id, id, task_id, repo, pr_number,
                     head_sha, observed_at, kind, ci_state, item_count, check_names)
             SELECT {scope}, {id}, {task}, 'bench/r' || (i % {REPOS}),
                    1 + ((i / {REPOS}) / 10) % 2000, 'h' || ((i / {REPOS}) / 5), {at},
                    CASE WHEN (i / {REPOS}) % 5 = 4 THEN 'review' ELSE 'ci' END,
                    CASE WHEN (i / {REPOS}) % 5 = 4 THEN NULL
                         WHEN (i / {REPOS}) % 2 = 0 THEN 'failing' ELSE 'passing' END,
                    CASE WHEN (i / {REPOS}) % 5 = 4 THEN 1 + i % 3
                         WHEN (i / {REPOS}) % 2 = 0 THEN 2 ELSE 0 END,
                    CASE WHEN (i / {REPOS}) % 5 = 4 THEN NULL
                         WHEN (i / {REPOS}) % 2 = 0 THEN {failing} ELSE {passing} END
               FROM n"
            ),
        )
        .await;
        let w = o / 2;
        let n = self.numbers(w);
        let (id, task, session) = (
            self.uid(41, "i"),
            self.uid(20, &format!("(i % {t})")),
            self.uid(3, &format!("(i % {s})")),
        );
        let at = self.ago(&format!("i * {} / {w}", 120 * DAY));
        self.run(
            "wake_attempts",
            format!(
                "{n} INSERT INTO wake_attempts (scope_id, id, kind, trigger, task_id, session_id,
                     outcome, created_at)
             SELECT {scope}, {id}, CASE WHEN i % 10 = 9 THEN 'headless' ELSE 'wake' END,
                    'new_task', CASE WHEN i % 3 = 0 THEN NULL ELSE {task} END, {session},
                    CASE i % 4 WHEN 0 THEN 'refused' WHEN 1 THEN 'sent'
                         WHEN 2 THEN 'delivered' ELSE 'failed' END,
                    {at}
               FROM n"
            ),
        )
        .await;
    }

    /// What the attention pages (`/ui/`, `/ui/board`, `/ui/needs`) read besides tasks, over
    /// 30 days: `events` more task events (a tenth `pr_conflict` with a payload, a tenth
    /// `review`, the rest renewals), a PR for every task that has one (claimed and review
    /// tasks an open PR, done tasks a merged one; every 40th done task is turned into a
    /// `delivering` one with an open PR failing CI), `messages` messages (every fifth to the
    /// human, the newest 40 of those still open, the others to an agent) and `marks` engine
    /// marks. Seed `base` and `tasks` first.
    pub async fn ui(&self, events: i64, messages: i64, marks: i64) {
        let scope = &self.scope;
        let t = self.sizes.tasks;
        // Every 40th done task delivers now.
        let n = self.numbers(t);
        let task = self.uid(20, "i");
        let ids = format!("{n} SELECT {task} FROM n WHERE i % 40 = 1");
        self.run(
            "delivering",
            format!(
                "UPDATE tasks SET status = 'delivering', done_at = NULL, delivery_stage = 'in_pr'
                  WHERE id IN ({ids})"
            ),
        )
        .await;
        let n = self.numbers(events);
        let (id, task) = (self.uid(50, "i"), self.uid(20, &format!("(i % {t})")));
        let at = self.ago(&format!("i * {} / {events}", 30 * DAY));
        let payload = if self.raw.is_sqlite() {
            "'{\"number\":' || (1 + i % {t}) || ',\"conflicting\":' || CASE WHEN i % 20 = 0 THEN 'true' ELSE 'false' END || ',\"base\":\"main\"}'".replace("{t}", &t.to_string())
        } else {
            format!(
                "jsonb_build_object('number', 1 + (i % {t}), 'conflicting', i % 20 = 0, 'base', 'main')"
            )
        };
        self.run(
            "ui task_events",
            format!(
                "{n} INSERT INTO task_events (scope_id, id, task_id, kind, payload, created_at)
             SELECT {scope}, {id}, {task},
                    CASE WHEN i % 10 = 0 THEN 'pr_conflict' WHEN i % 10 = 1 THEN 'review'
                         ELSE 'renewed' END,
                    CASE WHEN i % 10 = 0 THEN {payload} END, {at}
               FROM n"
            ),
        )
        .await;
        let n = self.numbers(t);
        let (task, project) = (self.uid(20, "i"), self.uid(1, "(i % 30) % 5"));
        let at = self.ago(&format!("7200 + i * {} / {t} - 1800", 400 * DAY));
        let failing = self.json(r#"["test"]"#);
        let none = self.json("[]");
        self.run(
            "ui task_prs",
            format!(
                "{n} INSERT INTO task_prs (scope_id, task_id, project_id, repo, number, url,
                     linked_by, head_ref, base_ref, head_sha, state, merged_at, ci_state,
                     ci_failing, linked_at, default_branch, mergeable)
             SELECT {scope}, {task}, {project}, 'bench/r' || (i % {REPOS}), 1 + i,
                    'https://github.com/bench/r' || (i % {REPOS}) || '/pull/' || (1 + i),
                    'agent', 'b' || i, 'main', 'h' || i,
                    CASE WHEN i % 20 < 14 AND i % 40 <> 1 THEN 'merged' ELSE 'open' END,
                    CASE WHEN i % 20 < 14 AND i % 40 <> 1 THEN {at} END,
                    CASE WHEN i % 40 = 1 THEN 'failing' ELSE 'passing' END,
                    CASE WHEN i % 40 = 1 THEN {failing} ELSE {none} END,
                    {at}, 'main', CASE WHEN i % 7 = 0 THEN 'dirty' ELSE 'clean' END
               FROM n WHERE i % 20 < 14 OR i % 20 IN (16, 17)"
            ),
        )
        .await;
        let n = self.numbers(messages);
        let (id, agent, session, project, task) = (
            self.uid(51, "i"),
            self.uid(2, "i % 30"),
            self.uid(3, "i % 30"),
            self.uid(1, "(i % 30) % 5"),
            self.uid(20, &format!("(i % {t})")),
        );
        let to = self.uid(2, "(i + 1) % 30");
        let at = self.ago(&format!("({messages} - i) * {} / {messages}", 30 * DAY));
        // Postgres numbers `seq` itself (an identity column), in insert order.
        let (seq_col, seq) = if self.raw.is_sqlite() {
            ("seq, ", "1000000 + i, ")
        } else {
            ("", "")
        };
        self.run(
            "ui messages",
            format!(
                "{n} INSERT INTO messages (scope_id, id, {seq_col}project_id, from_agent_id,
                     from_session_id, to_kind, to_id, task_id, subject, body, importance,
                     created_at, kind)
             SELECT {scope}, {id}, {seq}{project}, {agent}, {session},
                    CASE WHEN i % 5 = 0 THEN 'human' ELSE 'agent' END,
                    CASE WHEN i % 5 = 0 THEN NULL ELSE {to} END,
                    CASE WHEN i % 3 = 0 THEN {task} END,
                    'bench message ' || i, 'body of bench message ' || i,
                    CASE i % 4 WHEN 0 THEN 'urgent' WHEN 1 THEN 'high' ELSE 'normal' END,
                    {at}, 'message'
               FROM n ORDER BY i"
            ),
        )
        .await;
        let acked = self.ago("0");
        self.run(
            "ui message_recipients",
            format!(
                "{n} INSERT INTO message_recipients (scope_id, message_id, recipient_agent_id,
                     delivered_at, acked_at)
             SELECT {scope}, {id}, CASE WHEN i % 5 = 0 THEN NULL ELSE {to} END, {at},
                    CASE WHEN i % 5 = 0 AND i >= {messages} - 200 THEN NULL ELSE {acked} END
               FROM n"
            ),
        )
        .await;
        let n = self.numbers(marks);
        let id = self.uid(52, "i");
        let at = self.ago(&format!("i * {} / {marks}", 30 * DAY));
        let detail = self.json("{}");
        self.run(
            "ui engine_marks",
            format!(
                "{n} INSERT INTO engine_marks (scope_id, id, forge, host, repo_path, number,
                     head_sha, rule, detail, created_at)
             SELECT {scope}, {id}, 'github', 'github.com', 'bench/r' || (i % {REPOS}), 1 + i,
                    'h' || i, CASE WHEN i % 2 = 0 THEN 'main_red' ELSE 'review_request' END,
                    {detail}, {at}
               FROM n"
            ),
        )
        .await;
    }

    /// The open PRs' changed files and the live tasks' history, as a busy repository has
    /// them: each open PR (`ui`'s) reserves `files` of 120 files (so most open PRs overlap
    /// most others), each claimed task declares two globs, and every task with an open PR
    /// has `renewals` lease renewals over the last three days. Seed `ui` first.
    pub async fn ui_overlap(&self, files: i64, renewals: i64) {
        let scope = &self.scope;
        let t = self.sizes.tasks;
        let open = "(i % 20 IN (16, 17) OR i % 40 = 1)";
        let n = self.numbers(t * files);
        let task = self.uid(20, &format!("(i / {files})"));
        let row = format!("(i / {files})");
        let at = self.ago("86400");
        self.run(
            "ui pr reservations",
            format!(
                "{n} INSERT INTO file_reservations (scope_id, task_id, source, glob, agent_id,
                     declared_at, pr_repo, pr_number)
             SELECT {scope}, {task}, 'pr',
                    'src/area' || ((i % {files}) * 7 % 12) || '/file' || (({row} * 3 + i % {files}) % 120) || '.rs',
                    NULL, {at}, 'bench/r' || ({row} % {REPOS}), 1 + {row}
               FROM n WHERE {}
             ON CONFLICT DO NOTHING",
                open.replace('i', &row)
            ),
        )
        .await;
        let n = self.numbers(t * 2);
        let (task, agent) = (self.uid(20, "(i / 2)"), self.uid(2, "((i / 2) % 30)"));
        self.run(
            "ui declared reservations",
            format!(
                "{n} INSERT INTO file_reservations (scope_id, task_id, source, glob, agent_id,
                     declared_at, pr_repo, pr_number)
             SELECT {scope}, {task}, 'declared',
                    CASE WHEN i % 2 = 0 THEN 'src/area' || ((i / 2) % 12) || '/**'
                         ELSE 'tests/*_' || ((i / 2) % 9) || '.rs' END,
                    {agent}, {at}, '', 0
               FROM n WHERE (i / 2) % 20 = 16"
            ),
        )
        .await;
        let n = self.numbers(t * renewals);
        let (id, task) = (
            self.uid(53, "i"),
            self.uid(20, &format!("(i / {renewals})")),
        );
        let at = self.ago(&format!("(i % {renewals}) * {} / {renewals}", 3 * DAY));
        let row = format!("(i / {renewals})");
        self.run(
            "ui renewals",
            format!(
                "{n} INSERT INTO task_events (scope_id, id, task_id, kind, created_at)
             SELECT {scope}, {id}, {task}, 'renewed', {at} FROM n WHERE {}",
                open.replace('i', &row)
            ),
        )
        .await;
    }

    /// What `/ui/metrics`' velocity, follow-up and guardrail reads walk besides `delivery`'s
    /// merges: every fifth done task (`i % 20` in 0, 5, 10) is a feature root with a merged
    /// PR and three children (two done, one cancelled, each claimed); six spans per task
    /// (agent work, review and delivering, owner wait, CI, push; a live task's work span still
    /// open); two `checked` events per task with a rule result payload (a block, an override
    /// and a pass); eight changed files per merge; a merge-queue event per four merges over
    /// 120 days; and 2,000 released versions over 400 days. Seed `base`, `tasks` and
    /// `delivery`'s merges first (`task_flow` after this, so the children's claims count).
    pub async fn metrics(&self) {
        let scope = &self.scope;
        let (t, m) = (self.sizes.tasks, self.sizes.merges);
        let back = |row: &str| format!("7200 + ({row}) * {} / {t}", 400 * DAY);
        let root = "(i / 3)";
        let roots = format!("{root} % 20 IN (0, 5, 10)");
        let n = self.numbers(t * 3);
        let (child, parent) = (self.uid(70, "i"), self.uid(20, root));
        let project = self.uid(1, &format!("({root} % 30) % 5"));
        let (created, done) = (
            self.ago(&format!("{} - 300", back(root))),
            self.ago(&format!("{} - 1800", back(root))),
        );
        self.run(
            "metrics children",
            format!(
                "{n} INSERT INTO tasks (scope_id, id, project_id, parent_id, title, status,
                                    created_at, updated_at, done_at)
             SELECT {scope}, {child}, {project}, {parent}, 'bench step ' || i,
                    CASE WHEN i % 3 = 2 THEN 'cancelled' ELSE 'done' END,
                    {created}, {done}, {done}
               FROM n WHERE {roots}"
            ),
        )
        .await;
        let (id, session) = (self.uid(71, "i"), self.uid(3, "i % 30"));
        let claimed = self.ago(&format!("{} - 600", back(root)));
        self.run(
            "metrics children claimed",
            format!(
                "{n} INSERT INTO task_events (scope_id, id, task_id, kind, actor_session_id,
                                          created_at)
             SELECT {scope}, {id}, {child}, 'claimed', {session}, {claimed}
               FROM n WHERE {roots}"
            ),
        )
        .await;
        let n = self.numbers(t);
        let (task, project) = (self.uid(20, "i"), self.uid(1, "(i % 30) % 5"));
        let merged = self.ago(&format!("{} - 1800", back("i")));
        self.run(
            "metrics root prs",
            format!(
                "{n} INSERT INTO task_prs (scope_id, task_id, project_id, repo, number, url,
                     linked_by, head_ref, base_ref, head_sha, state, merged_at, ci_state,
                     ci_failing, linked_at, default_branch, mergeable)
             SELECT {scope}, {task}, {project}, 'bench/f' || (i % {REPOS}), 100000 + i,
                    'https://github.com/bench/f' || (i % {REPOS}) || '/pull/' || (100000 + i),
                    'agent', 'f' || i, 'main', 'fh' || i, 'merged', {merged}, 'passing',
                    {}, {merged}, 'main', 'clean'
               FROM n WHERE i % 20 IN (0, 5, 10)
             ON CONFLICT DO NOTHING",
                self.json("[]")
            ),
        )
        .await;
        let n = self.numbers(t * 6);
        let (id, task) = (self.uid(73, "i"), self.uid(20, "(i / 6)"));
        let start = format!("{} - 600 - (i % 6) * 300", back("(i / 6)"));
        let (started, ended) = (self.ago(&start), self.ago(&format!("{start} - 250")));
        self.run(
            "metrics task_spans",
            format!(
                "{n} INSERT INTO task_spans (scope_id, id, task_id, lane, kind, started_at,
                                         ended_at, label)
             SELECT {scope}, {id}, {task},
                    CASE i % 6 WHEN 3 THEN 'owner' WHEN 4 THEN 'ci' WHEN 5 THEN 'push'
                         ELSE 'agent' END,
                    CASE i % 6 WHEN 0 THEN 'work' WHEN 1 THEN 'review' WHEN 2 THEN 'delivering'
                         WHEN 3 THEN 'blocked_on_you' WHEN 4 THEN 'run' ELSE 'push' END,
                    {started},
                    CASE WHEN i % 6 = 0 AND (i / 6) % 20 IN (16, 19) THEN NULL ELSE {ended} END,
                    ''
               FROM n"
            ),
        )
        .await;
        let n = self.numbers(t * 2);
        let (id, task, session) = (
            self.uid(74, "i"),
            self.uid(20, "(i / 2)"),
            self.uid(3, "(i / 2) % 30"),
        );
        let at = self.ago(&format!("{} - 1200 - (i % 2) * 60", back("(i / 2)")));
        let rules = r#"[{"id":"scope","status":"block"},{"id":"specs","status":"override"},{"id":"lint","status":"pass"}]"#;
        let payload = if self.raw.is_sqlite() {
            format!(r#"'{{"run_id":"run' || i || '","head":"h' || i || '","rules":{rules}}}'"#)
        } else {
            format!(
                r#"('{{"run_id":"run' || i || '","head":"h' || i || '","rules":{rules}}}')::jsonb"#
            )
        };
        self.run(
            "metrics checked events",
            format!(
                "{n} INSERT INTO task_events (scope_id, id, task_id, kind, actor_session_id,
                                          payload, created_at)
             SELECT {scope}, {id}, {task}, 'checked', {session}, {payload}, {at} FROM n"
            ),
        )
        .await;
        let n = self.numbers(m * 8);
        let at = self.ago(&format!("(i / 8) * {} / {m}", 400 * DAY));
        self.run(
            "metrics delivery_merge_files",
            format!(
                "{n} INSERT INTO delivery_merge_files (scope_id, repo, number, path, merged_at)
             SELECT {scope}, 'bench/r' || ((i / 8) % {REPOS}), 1 + (i / 8) / {REPOS},
                    'src/area' || (i % 8) || '/file' || ((i / 8) % 50) || '.rs', {at}
               FROM n"
            ),
        )
        .await;
        let q = m / 4;
        let n = self.numbers(q);
        let (id, project) = (self.uid(75, "i"), self.uid(1, "i % 5"));
        let at = self.ago(&format!("i * {} / {q}", 120 * DAY));
        self.run(
            "metrics merge_queue_events",
            format!(
                "{n} INSERT INTO merge_queue_events (scope_id, id, project_id, repo, number, kind,
                                                 head, at, dedupe_key)
             SELECT {scope}, {id}, {project}, 'bench/r' || (i % {REPOS}), 1 + i / {REPOS},
                    CASE i % 4 WHEN 0 THEN 'formed' WHEN 1 THEN 'merged' WHEN 2 THEN 'dequeued'
                         ELSE 'invalidated' END,
                    'h' || i, {at}, 'bench' || i
               FROM n"
            ),
        )
        .await;
        let n = self.numbers(2_000);
        let (project, at) = (
            self.uid(1, "i % 5"),
            self.ago(&format!("i * {} / 2000", 400 * DAY)),
        );
        self.run(
            "metrics delivery_versions",
            format!(
                "{n} INSERT INTO delivery_versions (scope_id, project_id, version, released_at)
             SELECT {scope}, {project}, 'v0.' || i, {at} FROM n"
            ),
        )
        .await;
    }

    /// Leaves every one of the human's receipt rows (`ui`'s, one message in five) unacked,
    /// with the inbox sequence a live server gives them (the message's `seq`). Seed `ui` first.
    pub async fn human_unread(&self) {
        self.run(
            "human unread",
            "UPDATE message_recipients SET acked_at = NULL,
                    inbox_seq = (SELECT m.seq FROM messages m
                                  WHERE m.id = message_recipients.message_id)
              WHERE recipient_agent_id IS NULL AND recipient_session_id IS NULL"
                .to_string(),
        )
        .await;
        self.run(
            "human unread seq",
            "UPDATE scopes SET inbox_seq = (SELECT MAX(seq) FROM messages)".to_string(),
        )
        .await;
    }

    /// Fresh planner statistics on Postgres (autovacuum would have them on a live server);
    /// SQLite is left as the server leaves it (no `ANALYZE`).
    pub async fn analyze(&self) {
        if !self.raw.is_sqlite() {
            self.run("analyze", "ANALYZE".to_string()).await;
        }
    }
}

/// The uuid `Seeder::uid(tag, n)` writes.
pub fn id_of(tag: u32, n: i64) -> uuid::Uuid {
    uuid::Uuid::parse_str(&format!("{tag:08x}-0000-4000-8000-{n:012x}")).unwrap()
}

/// Times `f` `runs` times and prints the best, the first and the worst run, in milliseconds.
pub async fn timed<T, F, Fut>(backend: &str, label: &str, runs: usize, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let mut best = f64::MAX;
    let mut first = 0.0;
    let mut worst = 0.0f64;
    let mut out = None;
    for run in 0..runs.max(1) {
        let start = std::time::Instant::now();
        let value = f().await;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        if run == 0 {
            first = ms;
        }
        best = best.min(ms);
        worst = worst.max(ms);
        out = Some(value);
    }
    println!(
        "BENCH {backend:<8} {label:<44} best {best:>9.2} ms  first {first:>9.2} ms  worst {worst:>9.2} ms"
    );
    out.expect("at least one run")
}
