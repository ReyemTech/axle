//! UI page benchmarks: what `/ui/`, `/ui/board`, `/ui/needs` and `/ui/metrics` (`metrics_page`,
//! with `Seeder::metrics`' velocity history and, on Postgres, its statements' plans) cost on a
//! server with history. Ignored by default; they seed a production-shaped dataset
//! (`tests/common/bench.rs`: 500 tasks across every status with their PRs, 20,000 more task
//! events, 5,000 messages, engine marks, process observations and the wake log, all times
//! `AXL_BENCH_SCALE` / 0.1) and print each page's wall time and its store calls by method:
//!
//! ```sh
//! cargo test --release --test misc bench_ui:: -- --ignored --nocapture
//! AXL_TEST_PG_URL=… cargo test --release --features pg-tests --test misc bench_ui:: -- --ignored --nocapture
//! ```
//!
//! Each page line is `BENCH <backend> <page> best <ms> first <ms> worst <ms>`, followed by the
//! first run's store calls (`calls`, summed `ms`) per method, most expensive first.

use crate::common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use axle::config::ServerConfig;
use axle::http::{AppState, router};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use common::bench::{Seeder, Sizes};
use http_body_util::BodyExt;
use tower::ServiceExt;

const RUNS: usize = 5;

/// `store_matrix_raw!`, ignored: the benches run only when asked for.
macro_rules! bench_matrix {
    ($name:ident, $body:expr) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            #[ignore = "benchmark: run with --ignored --nocapture"]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite() {
                let (store, file) = crate::common::sqlite_store().await;
                let raw = crate::common::RawDb::sqlite(&file).await;
                let outcome = crate::common::catch_body(($body)(store, raw.clone())).await;
                raw.close().await;
                crate::common::resume(outcome);
            }

            #[cfg(feature = "pg-tests")]
            #[ignore = "benchmark: run with --ignored --nocapture"]
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn postgres() {
                let (store, schema) = crate::common::pg_store().await;
                let raw = crate::common::RawDb::Postgres(schema.pool().await);
                let outcome = crate::common::catch_body(($body)(store, raw.clone())).await;
                raw.close().await;
                schema.drop().await;
                crate::common::resume(outcome);
            }
        }
    };
}

/// Store calls and their summed seconds by method, from `axl_store_query_seconds`.
fn store_totals(state: &AppState) -> BTreeMap<String, (u64, f64)> {
    let mut out: BTreeMap<String, (u64, f64)> = BTreeMap::new();
    for line in state.metrics.encode().lines() {
        for (prefix, count) in [
            ("axl_store_query_seconds_count{method=\"", true),
            ("axl_store_query_seconds_sum{method=\"", false),
        ] {
            let Some(rest) = line.strip_prefix(prefix) else {
                continue;
            };
            let Some((method, value)) = rest.split_once("\"} ") else {
                continue;
            };
            let slot = out.entry(method.to_string()).or_default();
            let v: f64 = value.trim().parse().unwrap_or(0.0);
            if count {
                slot.0 = v as u64;
            } else {
                slot.1 = v;
            }
        }
    }
    out
}

/// One GET of `path`: its wall time and the store calls it made, by method.
async fn get(state: &AppState, path: &str) -> (f64, Vec<(String, u64, f64)>) {
    let before = store_totals(state);
    let req = Request::get(path)
        .header(header::HOST, "localhost")
        .body(Body::empty())
        .unwrap();
    let started = Instant::now();
    let res = router(state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        status,
        StatusCode::OK,
        "{path}: {}",
        String::from_utf8_lossy(&body)
    );
    let mut calls = Vec::new();
    for (m, (n, s)) in store_totals(state) {
        let (n0, s0) = before.get(&m).copied().unwrap_or_default();
        if n > n0 && !["relay_outbox_since", "outbox_start_cursor"].contains(&m.as_str()) {
            calls.push((m, n - n0, (s - s0) * 1000.0));
        }
    }
    calls.sort_by(|a, b| b.2.total_cmp(&a.2));
    (ms, calls)
}

bench_matrix!(
    attention_pages,
    |store: Arc<dyn axle::store::Store>, raw: common::RawDb| async move {
        let token = common::token(&*store).await;
        let scale = common::bench::scale() / 0.1;
        let n = |x: f64| (x * scale) as i64;
        let mut sizes = Sizes::at(0.0);
        sizes.tasks = n(500.0);
        sizes.sessions = n(600.0);
        sizes.observations = n(20_000.0);
        sizes.snapshots = n(500.0);
        // The engine page's merge guard reads the last 30 days' merges.
        sizes.merges = n(20_000.0);
        let seeder = Seeder::new(raw, token, sizes).await;
        let backend = seeder.backend();
        let started = Instant::now();
        seeder.base().await;
        seeder.tasks().await;
        seeder.task_flow(&*store).await;
        seeder.delivery().await;
        seeder.engine().await;
        seeder.process().await;
        seeder.ui(n(20_000.0), n(5_000.0), n(3_000.0)).await;
        seeder.ui_overlap(40, 1_000).await;
        seeder.analyze().await;
        println!(
            "SEED {backend} {sizes:?} in {:.1}s",
            started.elapsed().as_secs_f64()
        );
        let clock = Arc::new(axle::clock::TestClock::new(seeder.now));
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_UI_AUTH" => Some("none".into()),
            // The classic pages' costs (the React board is a static shell).
            "AXL_UI_REACT" => Some("off".into()),
            _ => None,
        })
        .unwrap();
        // Auto-merge on in the owner's defaults: every project's merge guard is watched.
        store
            .put_setting(
                axle::settings::SettingScope::User,
                "delivery.auto_merge",
                Some(&serde_json::json!("on")),
                "bench",
                seeder.now,
            )
            .await
            .unwrap();
        let state = AppState::new(store, clock, config);
        for page in [
            "/ui/",
            "/ui/board",
            "/ui/needs",
            "/ui/projects",
            "/ui/engine",
        ] {
            let mut best = f64::MAX;
            let mut worst = 0.0f64;
            let mut first = None;
            for _ in 0..RUNS {
                let (ms, calls) = get(&state, page).await;
                best = best.min(ms);
                worst = worst.max(ms);
                first.get_or_insert((ms, calls));
            }
            let (first_ms, calls) = first.unwrap();
            let total: u64 = calls.iter().map(|c| c.1).sum();
            println!(
                "BENCH {backend:<8} {page:<14} best {best:>9.1} ms  first {first_ms:>9.1} ms  worst {worst:>9.1} ms  {total} calls"
            );
            for (m, n, ms) in calls.iter().take(12) {
                println!("      {m:<40} {n:>5} calls {ms:>9.1} ms");
            }
        }
    }
);

bench_matrix!(for_you, |store: Arc<dyn axle::store::Store>,
                        raw: common::RawDb| async move {
    let token = common::token(&*store).await;
    let scale = common::bench::scale() / 0.1;
    let n = |x: f64| (x * scale) as i64;
    let mut sizes = Sizes::at(0.0);
    sizes.tasks = n(500.0);
    sizes.sessions = n(600.0);
    let seeder = Seeder::new(raw, token, sizes).await;
    let backend = seeder.backend();
    seeder.base().await;
    seeder.tasks().await;
    // One message in five is the human's: 30,000 unread at the default scale.
    seeder.ui(1, n(150_000.0), 1).await;
    seeder.human_unread().await;
    seeder.analyze().await;
    let clock = Arc::new(axle::clock::TestClock::new(seeder.now));
    let config = ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_UI_AUTH" => Some("none".into()),
        // The classic pages' costs (the React board is a static shell).
        "AXL_UI_REACT" => Some("off".into()),
        _ => None,
    })
    .unwrap();
    let state = AppState::new(store.clone(), clock, config);
    let filter = axle::store::InboxFilter {
        limit: Some(axle::ui::activity::INBOX_LIMIT),
        ..Default::default()
    };
    common::bench::timed(backend, "inbox(Human)", RUNS, || {
        let (store, filter) = (store.clone(), filter.clone());
        async move {
            store
                .inbox(
                    axle::store::Recipient::Human,
                    &filter,
                    time::OffsetDateTime::now_utc(),
                )
                .await
                .unwrap()
        }
    })
    .await;
    let mut best = f64::MAX;
    let mut calls = Vec::new();
    for _ in 0..RUNS {
        let (ms, c) = get(&state, "/ui/activity").await;
        best = best.min(ms);
        calls = c;
    }
    println!("BENCH {backend:<8} /ui/activity  best {best:>9.1} ms");
    for (m, n, ms) in calls.iter().take(6) {
        println!("      {m:<40} {n:>5} calls {ms:>9.1} ms");
    }
});

/// The per-row cost of the row-level security check (`axl_scope`, `scope_id =
/// axl_current_scope()`), Postgres only. On `for_you`'s seed plus a delivery config and one
/// agent's unread mail, it times the mail and delivery reads under four variants of the
/// policy, each applied by the admin role and followed by `ANALYZE`:
/// `as-migrated`; `initplan` (USING `scope_id = (SELECT axl_current_scope())`, evaluated once
/// per statement); `sql-fn` (an inlinable `LANGUAGE sql` `axl_current_scope()` that calls a
/// plpgsql raise helper only when no scope is bound); and `no-rls` (row-level security
/// disabled: the floor). Each variant also prints `EXPLAIN (ANALYZE, BUFFERS)` of the human's
/// `unread_count`.
///
/// ```sh
/// AXL_TEST_PG_URL=… cargo test --release --features pg-tests --test misc bench_ui::scope_filter -- --ignored --nocapture
/// ```
#[cfg(feature = "pg-tests")]
mod scope_filter {
    use super::*;

    /// Every `axl_scope` policy of this schema, as `DO` runs it with `{stmt}` per table.
    fn each_policy(stmt: &str) -> String {
        format!(
            "DO $$ DECLARE t text; BEGIN
               FOR t IN SELECT c.relname FROM pg_policy p
                          JOIN pg_class c ON c.oid = p.polrelid
                          JOIN pg_namespace n ON n.oid = c.relnamespace
                         WHERE p.polname = 'axl_scope' AND n.nspname = current_schema()
               LOOP EXECUTE format('{stmt}', t); END LOOP;
             END $$"
        )
    }

    const PLAIN: &str = "ALTER POLICY axl_scope ON %I USING (scope_id = axl_current_scope())";
    const INITPLAN: &str =
        "ALTER POLICY axl_scope ON %I USING (scope_id = (SELECT axl_current_scope()))";
    const PLPGSQL_FN: &str = "CREATE OR REPLACE FUNCTION axl_current_scope() RETURNS uuid
        LANGUAGE plpgsql STABLE AS $$
        DECLARE v text := current_setting('axl.scope_id', true);
        BEGIN
            IF v IS NULL OR v = '' THEN
                RAISE EXCEPTION 'axl.scope_id is not set' USING ERRCODE = '42501';
            END IF;
            RETURN v::uuid;
        END $$";
    const RAISE_HELPER: &str = "CREATE OR REPLACE FUNCTION axl_scope_unset() RETURNS text
        LANGUAGE plpgsql STABLE AS $$
        BEGIN RAISE EXCEPTION 'axl.scope_id is not set' USING ERRCODE = '42501'; END $$";
    const SQL_FN: &str = "CREATE OR REPLACE FUNCTION axl_current_scope() RETURNS uuid
        LANGUAGE sql STABLE AS $$
        SELECT COALESCE(NULLIF(current_setting('axl.scope_id', true), ''), axl_scope_unset())::uuid
        $$";
    /// A copy of the Postgres `human_unread_sql` with no importance filter.
    const HUMAN_UNREAD: &str = "SELECT COUNT(*) FROM message_recipients r
          JOIN messages m ON m.scope_id = r.scope_id AND m.id = r.message_id
         WHERE r.scope_id = axl_current_scope() AND r.recipient_agent_id IS NULL
           AND r.recipient_session_id IS NULL AND r.acked_at IS NULL
           AND m.from_agent_id IS NOT NULL";
    /// A copy of the Postgres agent `unread_count` (`$1` agent, `$2` session, `$3` its
    /// task-mail watermark, no importance filter), its macros expanded. No explicit scope
    /// filter: only the policies scope it.
    const AGENT_UNREAD: &str = "SELECT (SELECT COUNT(*) FROM message_recipients r
                 JOIN messages m ON m.id = r.message_id
                 WHERE r.acked_at IS NULL AND ((recipient_session_id IS NULL
           AND (recipient_agent_id IS NOT DISTINCT FROM $1::uuid
                OR recipient_agent_id IN
                   (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid)))
          OR (recipient_agent_id IS NULL AND recipient_session_id = $2::uuid))
              AND (r.recipient_session_id IS NOT NULL
                   OR m.from_agent_id IS DISTINCT FROM r.recipient_agent_id)
              AND NOT (r.recipient_session_id IS NULL AND EXISTS (
                  SELECT 1 FROM message_recipients r2
                   WHERE r2.message_id = r.message_id AND r2.acked_at IS NULL
                     AND r2.recipient_session_id IS NULL
                     AND r2.recipient_agent_id IS DISTINCT FROM r.recipient_agent_id
                     AND (r2.recipient_agent_id = $1::uuid
                          OR (r.recipient_agent_id IS DISTINCT FROM $1::uuid
                              AND r2.recipient_agent_id < r.recipient_agent_id
                              AND r2.recipient_agent_id IN
                                  (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid)))))
              ) + (SELECT COUNT(*) FROM (SELECT m.* FROM agent_cursors c
                JOIN messages m ON m.to_kind = 'project' AND m.to_id = c.project_id
                               AND m.seq > c.acked_seq
               WHERE c.agent_id = $1::uuid
              UNION ALL
              SELECT m.* FROM tasks t
                CROSS JOIN LATERAL (SELECT * FROM messages m
                                     WHERE m.task_id = t.id AND m.to_kind = 'task' OFFSET 0) m
               WHERE t.status NOT IN ('done', 'cancelled')
                 AND (t.owner_agent_id = $1::uuid OR t.created_by_agent_id = $1::uuid)
              UNION ALL
              SELECT m.* FROM messages m
                JOIN tasks t ON t.id = m.task_id
               WHERE m.to_kind = 'task' AND m.seq > $3::bigint
                 AND t.status IN ('done', 'cancelled')
                 AND (t.owner_agent_id = $1::uuid OR t.created_by_agent_id = $1::uuid)) m
             WHERE m.from_agent_id IS DISTINCT FROM $1::uuid
             AND NOT EXISTS (SELECT 1 FROM message_recipients r
                             WHERE r.message_id = m.id AND r.recipient_session_id IS NULL
                               AND (r.recipient_agent_id IS NOT DISTINCT FROM $1::uuid
                                    OR r.recipient_agent_id IN
                                       (SELECT f.id FROM agents f WHERE f.merged_into = $1::uuid))
                             OFFSET 0))";

    async fn admin_run(admin: &sqlx::PgPool, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(admin)
            .await
            .unwrap_or_else(|e| panic!("bench variant step failed: {e}"));
    }

    /// The app role with the default scope bound, as the store's reads run.
    async fn app_pool(schema: &crate::common::pg::TestSchema) -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query(
                        "SELECT set_config('axl.scope_id',
                            (SELECT id::text FROM scopes WHERE name = 'default'), false)",
                    )
                    .execute(&mut *conn)
                    .await?;
                    Ok(())
                })
            })
            .connect_with(schema.options_as(crate::common::APP_ROLE))
            .await
            .expect("connect as the app role")
    }

    #[ignore = "benchmark: run with --ignored --nocapture"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn postgres() {
        let (store, schema) = crate::common::pg_store().await;
        let raw = crate::common::RawDb::Postgres(schema.pool().await);
        let admin = schema.admin_pool().await;
        let app = app_pool(&schema).await;
        let outcome =
            crate::common::catch_body(body(store, raw.clone(), admin.clone(), app.clone())).await;
        app.close().await;
        admin.close().await;
        raw.close().await;
        schema.drop().await;
        crate::common::resume(outcome);
    }

    async fn body(
        store: Arc<dyn axle::store::Store>,
        raw: common::RawDb,
        admin: sqlx::PgPool,
        app: sqlx::PgPool,
    ) {
        let token = common::token(&*store).await;
        let scale = common::bench::scale() / 0.1;
        let n = |x: f64| (x * scale) as i64;
        let mut sizes = Sizes::at(0.0);
        sizes.tasks = n(500.0);
        sizes.sessions = n(600.0);
        let seeder = Seeder::new(raw.clone(), token, sizes).await;
        seeder.base().await;
        seeder.tasks().await;
        seeder.ui(1, n(150_000.0), 1).await;
        seeder.human_unread().await;
        // Agent 2 receives one message in thirty (`ui`'s `to`), none of them the human's.
        let (agent, session) = (common::bench::id_of(2, 2), common::bench::id_of(3, 2));
        raw.execute(&format!(
            "UPDATE message_recipients SET acked_at = NULL WHERE recipient_agent_id = '{agent}'"
        ))
        .await;
        raw.execute(
            "INSERT INTO project_delivery (project_id, stages, repo, updated_at)
             SELECT id, '[\"in_pr\",\"merged\",\"released\",\"deployed\"]', 'bench/r0', now()
               FROM projects",
        )
        .await;
        let human = axle::store::Recipient::Human;
        let to_agent = axle::store::Recipient::Agent {
            agent: axle::domain::AgentId::from(agent),
            session: axle::domain::SessionId::from(session),
        };
        let filter = axle::store::InboxFilter {
            limit: Some(axle::ui::activity::INBOX_LIMIT),
            ..Default::default()
        };
        let variants: [(&str, Vec<String>); 4] = [
            ("as-migrated", vec![]),
            ("initplan", vec![each_policy(INITPLAN)]),
            (
                "sql-fn",
                vec![
                    each_policy(PLAIN),
                    RAISE_HELPER.into(),
                    SQL_FN.into(),
                    // Redefining the policies invalidates cached plans that call the old function.
                    each_policy(PLAIN),
                ],
            ),
            (
                "no-rls",
                vec![
                    PLPGSQL_FN.into(),
                    each_policy("ALTER TABLE %I DISABLE ROW LEVEL SECURITY"),
                ],
            ),
        ];
        for (name, steps) in variants {
            for step in &steps {
                admin_run(&admin, step).await;
            }
            admin_run(&admin, "ANALYZE").await;
            let label = |what: &str| format!("scope {name:<11} {what}");
            common::bench::timed("postgres", &label("inbox(Human)"), RUNS, || {
                let (store, filter) = (store.clone(), filter.clone());
                async move {
                    store
                        .inbox(human, &filter, time::OffsetDateTime::now_utc())
                        .await
                        .unwrap()
                }
            })
            .await;
            let n = common::bench::timed("postgres", &label("unread_count(Human)"), RUNS, || {
                let store = store.clone();
                async move { store.unread_count(human, None).await.unwrap() }
            })
            .await;
            let a = common::bench::timed("postgres", &label("unread_count(agent)"), RUNS, || {
                let store = store.clone();
                async move { store.unread_count(to_agent, None).await.unwrap() }
            })
            .await;
            let f = common::bench::timed("postgres", &label("delivery_in_flight"), RUNS, || {
                let store = store.clone();
                async move { store.delivery_in_flight().await.unwrap().len() }
            })
            .await;
            println!("      rows: human unread {n}, agent unread {a}, in flight {f}");
            let watermark = raw
                .count(&format!(
                    "SELECT task_mail_seq FROM agents WHERE id = '{agent}'"
                ))
                .await;
            for (shape, sql, binds) in [
                ("unread_count(Human)", HUMAN_UNREAD, false),
                ("unread_count(agent)", AGENT_UNREAD, true),
            ] {
                let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
                    "EXPLAIN (ANALYZE, BUFFERS, COSTS OFF) {sql}"
                )));
                if binds {
                    q = q.bind(agent).bind(session).bind(watermark);
                }
                let plan = q.fetch_all(&app).await.expect("explain");
                println!("      EXPLAIN {shape} [{name}]");
                for line in plan {
                    println!("        {line}");
                }
            }
        }
    }

    /// Task-thread history: an orchestrator (agent 2) that created every closed task and one
    /// live task in a hundred, ten posts by agent 7 in every task thread, all acked by the
    /// orchestrator but its twenty newest. Times `inbox(agent)` and `unread_count(agent)` at
    /// that history (`1x`), then again after thirty more acked posts in every closed task
    /// (`4x`), with the same unread mail; each phase reads the inbox once untimed first, as
    /// the orchestrator's previous read would have. Prints `EXPLAIN (ANALYZE, BUFFERS)` of
    /// the agent `unread_count` in each phase, with costs and the JIT footer: three runs each
    /// under `force_custom_plan`, `force_generic_plan` and `force_generic_plan` with
    /// `SET jit = off`, one custom run at watermark 0 with JIT on and off, and one under `plan_cache_mode = auto`
    /// after six executions.
    ///
    /// ```sh
    /// AXL_BENCH_SCALE=1 AXL_TEST_PG_URL=… cargo test --release --features pg-tests --test misc bench_ui::scope_filter::task_history -- --ignored --nocapture
    /// ```
    #[ignore = "benchmark: run with --ignored --nocapture"]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn task_history() {
        let (store, schema) = crate::common::pg_store().await;
        let raw = crate::common::RawDb::Postgres(schema.pool().await);
        let app = app_pool(&schema).await;
        let outcome =
            crate::common::catch_body(task_history_body(store, raw.clone(), app.clone())).await;
        app.close().await;
        raw.close().await;
        schema.drop().await;
        crate::common::resume(outcome);
    }

    async fn task_history_body(
        store: Arc<dyn axle::store::Store>,
        raw: common::RawDb,
        app: sqlx::PgPool,
    ) {
        let token = common::token(&*store).await;
        let scale = common::bench::scale() / 0.1;
        let n = |x: f64| (x * scale) as i64;
        let mut sizes = Sizes::at(0.0);
        sizes.tasks = n(500.0);
        sizes.sessions = n(600.0);
        let seeder = Seeder::new(raw.clone(), token, sizes).await;
        seeder.base().await;
        seeder.tasks().await;
        let (agent, session) = (common::bench::id_of(2, 2), common::bench::id_of(3, 2));
        let (poster, poster_session) = (common::bench::id_of(2, 7), common::bench::id_of(3, 7));
        let tasks = seeder.sizes.tasks;
        raw.execute(&format!(
            "UPDATE tasks SET created_by_agent_id = '{agent}'
               FROM generate_series(0::bigint, {tasks} - 1) n(i)
              WHERE tasks.id = ('00000014-0000-4000-8000-' || lpad(to_hex(i), 12, '0'))::uuid
                AND (i % 20 < 15 OR i % 100 = 15)"
        ))
        .await;
        // `posts` posts in each thread `which` selects, oldest task first; the orchestrator
        // acks each but `unread` of the newest.
        let post = |posts: i64, which: &str, unread: i64| {
            format!(
                "WITH new AS (
                   INSERT INTO messages (scope_id, id, project_id, from_agent_id, from_session_id,
                                         to_kind, to_id, task_id, subject, body, importance,
                                         created_at, kind)
                   SELECT t.scope_id, gen_random_uuid(), t.project_id, '{poster}',
                          '{poster_session}', 'task', t.id, t.id, 'post', 'bench task post',
                          'normal', t.created_at + k * interval '1 minute', 'message'
                     FROM tasks t CROSS JOIN generate_series(1, {posts}) k
                    WHERE {which}
                    ORDER BY t.created_at, k
                   RETURNING id, seq, task_id, scope_id)
                 INSERT INTO message_recipients (scope_id, message_id, recipient_agent_id,
                                                 delivered_at, read_at, acked_at)
                 SELECT new.scope_id, new.id, '{agent}', now(), now(), now()
                   FROM new JOIN tasks t ON t.id = new.task_id
                  WHERE (t.owner_agent_id = '{agent}' OR t.created_by_agent_id = '{agent}')
                    AND new.seq NOT IN (
                        SELECT n2.seq FROM new n2 JOIN tasks t2 ON t2.id = n2.task_id
                         WHERE t2.owner_agent_id = '{agent}' OR t2.created_by_agent_id = '{agent}'
                         ORDER BY n2.seq DESC LIMIT {unread})"
            )
        };
        let to_agent = axle::store::Recipient::Agent {
            agent: axle::domain::AgentId::from(agent),
            session: axle::domain::SessionId::from(session),
        };
        let filter = axle::store::InboxFilter {
            limit: Some(axle::ui::activity::INBOX_LIMIT),
            ..Default::default()
        };
        for (phase, posts, which, unread) in [
            ("1x", 10, "TRUE", 20),
            ("4x", 30, "t.status IN ('done', 'cancelled')", 0),
        ] {
            raw.execute(&post(posts, which, unread)).await;
            raw.execute("ANALYZE").await;
            let total = raw
                .count("SELECT COUNT(*) FROM messages WHERE to_kind = 'task'")
                .await;
            // The orchestrator's previous read.
            store
                .inbox(to_agent, &filter, time::OffsetDateTime::now_utc())
                .await
                .unwrap();
            let label = |what: &str| format!("task-mail {what} history {phase}");
            let items = common::bench::timed("postgres", &label("inbox(agent)"), RUNS, || {
                let (store, filter) = (store.clone(), filter.clone());
                async move {
                    store
                        .inbox(to_agent, &filter, time::OffsetDateTime::now_utc())
                        .await
                        .unwrap()
                        .len()
                }
            })
            .await;
            let unread =
                common::bench::timed("postgres", &label("unread_count(agent)"), RUNS, || {
                    let store = store.clone();
                    async move { store.unread_count(to_agent, None).await.unwrap() }
                })
                .await;
            println!("      rows: task messages {total}, inbox {items}, agent unread {unread}");
            let watermark = raw
                .count(&format!(
                    "SELECT task_mail_seq FROM agents WHERE id = '{agent}'"
                ))
                .await;
            let mut conn = app.acquire().await.expect("app connection");
            for setting in ["jit", "jit_above_cost"] {
                let v =
                    sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!("SHOW {setting}")))
                        .persistent(false)
                        .fetch_one(&mut *conn)
                        .await
                        .expect("show");
                println!("      SHOW {setting} = {v}");
            }
            let execute = |wm: i64| format!("EXECUTE agent_unread('{agent}', '{session}', {wm})");
            // Costs and the JIT footer print; three samples per mode to tell noise from cause.
            for (mode, jit, wm, runs) in [
                ("force_custom_plan", "on", watermark, 3),
                ("force_generic_plan", "on", watermark, 3),
                ("force_generic_plan", "off", watermark, 3),
                // Watermark 0: an agent's first `materialize_for`, and `ack_own_mail`.
                ("force_custom_plan", "on", 0, 1),
                ("force_custom_plan", "off", 0, 1),
            ] {
                prepare_agent_unread(&mut conn).await;
                let set = format!("SET plan_cache_mode = {mode}; SET jit = {jit}");
                sqlx::raw_sql(sqlx::AssertSqlSafe(set))
                    .execute(&mut *conn)
                    .await
                    .expect("plan mode");
                for run in 1..=runs {
                    let what = format!("{mode}, jit {jit}, watermark {wm}, run {run}");
                    explain(&mut conn, &execute(wm), &what, phase).await;
                }
            }
            // What the server picks itself: five custom plans, then generic if it is cheaper.
            prepare_agent_unread(&mut conn).await;
            sqlx::raw_sql("SET plan_cache_mode = auto; SET jit = on")
                .execute(&mut *conn)
                .await
                .expect("plan mode");
            for _ in 0..6 {
                sqlx::raw_sql(sqlx::AssertSqlSafe(execute(watermark)))
                    .execute(&mut *conn)
                    .await
                    .expect("execute");
            }
            let what = "plan_cache_mode = auto after 6 executions ($3 in the plan = generic)";
            explain(&mut conn, &execute(watermark), what, phase).await;
            sqlx::raw_sql("RESET plan_cache_mode; RESET jit; DEALLOCATE ALL")
                .execute(&mut *conn)
                .await
                .expect("reset");
        }
    }

    async fn prepare_agent_unread(conn: &mut sqlx::PgConnection) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DEALLOCATE ALL; PREPARE agent_unread(uuid, uuid, bigint) AS {AGENT_UNREAD}"
        )))
        .execute(conn)
        .await
        .expect("prepare");
    }

    async fn explain(conn: &mut sqlx::PgConnection, execute: &str, what: &str, phase: &str) {
        let plan = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "EXPLAIN (ANALYZE, BUFFERS) {execute}"
        )))
        // Not cached by sqlx: `prepare_agent_unread` runs `DEALLOCATE ALL` between passes.
        .persistent(false)
        .fetch_all(conn)
        .await
        .expect("explain");
        println!("      EXPLAIN unread_count(agent) [{what}, history {phase}]");
        for line in plan {
            println!("        {line}");
        }
    }
}

// `/ui/metrics` on a server with delivery history: `attention_pages`' tasks with the
// delivery facts (`Seeder::delivery`), the process observations and wake log
// (`Seeder::process`), and the velocity history (`Seeder::metrics`: feature trees, spans,
// `checked` events, merge files, merge-queue events, releases). GETs the page over 30 and
// 90 days, for every project and for one, printing each like `attention_pages`. On
// Postgres it then prints `EXPLAIN (ANALYZE, BUFFERS)` of the page's heaviest statements,
// run on the raw pool (scope bound) with the store's own SQL over 30 days (the follow-up
// days over the 90-day page's 180).
//
// ```sh
// AXL_BENCH_SCALE=1 AXL_TEST_PG_URL=… cargo test --release --features pg-tests --test misc bench_ui::metrics_page -- --ignored --nocapture
// ```
bench_matrix!(
    metrics_page,
    |store: Arc<dyn axle::store::Store>, raw: common::RawDb| async move {
        let token = common::token(&*store).await;
        let scale = common::bench::scale() / 0.1;
        let n = |x: f64| (x * scale) as i64;
        let mut sizes = Sizes::at(0.0);
        sizes.tasks = n(500.0);
        sizes.sessions = n(600.0);
        sizes.observations = n(20_000.0);
        sizes.merges = n(20_000.0);
        sizes.waits = n(10_000.0);
        let seeder = Seeder::new(raw.clone(), token, sizes).await;
        let backend = seeder.backend();
        let started = Instant::now();
        seeder.base().await;
        seeder.tasks().await;
        seeder.metrics().await;
        seeder.task_flow(&*store).await;
        seeder.delivery().await;
        seeder.process().await;
        seeder.analyze().await;
        println!(
            "SEED {backend} {sizes:?} in {:.1}s",
            started.elapsed().as_secs_f64()
        );
        let clock = Arc::new(axle::clock::TestClock::new(seeder.now));
        let config = ServerConfig::from_lookup(|k| match k {
            "DATABASE_URL" => Some("sqlite::memory:".into()),
            "AXL_UI_AUTH" => Some("none".into()),
            // The classic pages' costs (the React board is a static shell).
            "AXL_UI_REACT" => Some("off".into()),
            _ => None,
        })
        .unwrap();
        let state = AppState::new(store, clock, config);
        let one = seeder.project_id(0);
        for page in [
            "/ui/metrics?days=30".to_string(),
            "/ui/metrics?days=90".to_string(),
            format!("/ui/metrics?days=30&project={one}"),
            format!("/ui/metrics?days=90&project={one}"),
        ] {
            let mut best = f64::MAX;
            let mut worst = 0.0f64;
            let mut first = None;
            for _ in 0..RUNS {
                let (ms, calls) = get(&state, &page).await;
                best = best.min(ms);
                worst = worst.max(ms);
                first.get_or_insert((ms, calls));
            }
            let (first_ms, calls) = first.unwrap();
            let total: u64 = calls.iter().map(|c| c.1).sum();
            let label = page.replace(&one.to_string(), "<one>");
            println!(
                "BENCH {backend:<8} {label:<40} best {best:>9.1} ms  first {first_ms:>9.1} ms  worst {worst:>9.1} ms  {total} calls"
            );
            for (m, n, ms) in calls.iter().take(12) {
                println!("      {m:<40} {n:>5} calls {ms:>9.1} ms");
            }
        }
        #[cfg(feature = "pg-tests")]
        if let common::RawDb::Postgres(pool) = &raw {
            metrics_plans(pool, seeder.now, one).await;
        }
    }
);

/// `EXPLAIN (ANALYZE, BUFFERS)` of `/ui/metrics`' heaviest Postgres statements, every
/// project, over 30 days (the follow-up days over 180, as the 90-day page reads them).
#[cfg(feature = "pg-tests")]
async fn metrics_plans(pool: &sqlx::PgPool, now: time::OffsetDateTime, project: uuid::Uuid) {
    use axle::store::postgres::{PROCESS_METRICS_QUERIES as Q, metrics_sql as sql};
    use time::Duration;
    let scope: uuid::Uuid = sqlx::query_scalar("SELECT axl_current_scope()")
        .fetch_one(pool)
        .await
        .unwrap();
    let since = now - Duration::days(30);
    let window: [(&str, &str); 3] = [
        ("feature_flow FEATURES", sql::FEATURES.as_str()),
        ("feature_flow SPANS", sql::SPANS.as_str()),
        ("wip_spans", sql::WIP_SPANS),
    ];
    let process: [(&str, &str); 3] = [
        ("GUARDRAIL_RULES", sql::GUARDRAIL_RULES),
        ("claim_activity", Q.claim_activity),
        ("refused_wakes", Q.refused_wakes),
    ];
    let explain = |s: &str| sqlx::AssertSqlSafe(format!("EXPLAIN (ANALYZE, BUFFERS) {s}"));
    let print = |label: &str, plan: Vec<String>| {
        println!("      EXPLAIN {label}");
        for line in plan {
            println!("        {line}");
        }
    };
    let plan: Vec<String> = sqlx::query_scalar(explain(sql::FOLLOWUP_DAYS))
        .bind(now - Duration::days(180))
        .bind(now)
        .bind(None::<uuid::Uuid>)
        .bind(axle::store::DAY_US)
        .fetch_all(pool)
        .await
        .expect("explain");
    print("delivery_followup_days (180 days)", plan);
    let plan: Vec<String> = sqlx::query_scalar(explain(sql::FOLLOWUP_DAYS_FOR_PROJECT))
        .bind(now - Duration::days(180))
        .bind(now)
        .bind(project)
        .bind(axle::store::DAY_US)
        .fetch_all(pool)
        .await
        .expect("explain filtered follow-up days");
    print("delivery_followup_days (180 days, one project)", plan);
    let plan: Vec<String> = sqlx::query_scalar(explain(sql::VELOCITY_MERGES_FOR_PROJECT))
        .bind(now - Duration::days(90))
        .bind(now)
        .bind(project)
        .fetch_all(pool)
        .await
        .expect("explain filtered velocity merges");
    print("velocity_merges (90 days, one project)", plan);
    for (label, s) in window {
        let plan: Vec<String> = sqlx::query_scalar(explain(s))
            .bind(since)
            .bind(now)
            .bind(None::<uuid::Uuid>)
            .fetch_all(pool)
            .await
            .expect("explain");
        print(label, plan);
    }
    for (label, s) in process {
        let plan: Vec<String> = sqlx::query_scalar(explain(s))
            .bind(scope)
            .bind(None::<uuid::Uuid>)
            .bind(since)
            .bind(now)
            .fetch_all(pool)
            .await
            .expect("explain");
        print(label, plan);
    }
}
