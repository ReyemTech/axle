//! Row-level security on PostgreSQL: the catalogue, what a statement without a scope or with
//! another scope's id gets, the runtime/migrate role split, and the refusal of several scopes
//! under a role that bypasses it. Postgres only (`--features pg-tests`).
#![cfg(feature = "pg-tests")]

use crate::common;

use axle::config::{Backend, PgUrls};
use axle::store::{
    DEFAULT_SCOPE_NAME, Isolation, ScopeKeyKind, StoreError, open_storage, open_store,
};
use common::{APP_ROLE, ensure_role, pg_bare_schema, pg_store_fresh};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use time::macros::datetime;

/// The role `migrate_role_split` migrates as. Created once per server, never dropped.
const OWNER_ROLE: &str = "axl_test_owner";

/// The tables row-level security leaves alone.
const UNSCOPED: [&str; 6] = [
    "scopes",
    "scope_keys",
    "token_grants",
    "tokens",
    "leader_heartbeat",
    "_sqlx_migrations",
];

/// The SQLSTATE of a failed statement.
fn code(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

async fn exec(tx: &mut Transaction<'_, Postgres>, sql: &str) -> Result<(), sqlx::Error> {
    sqlx::query(AssertSqlSafe(sql.to_string()))
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// Runs `sql` in a transaction of its own on `pool` (rolled back), with `scope` bound when
/// given, and returns its outcome: the rows it returned or changed.
async fn run(pool: &PgPool, scope: Option<&str>, sql: &str) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await.unwrap();
    if let Some(scope) = scope {
        exec(
            &mut tx,
            &format!("SELECT set_config('axl.scope_id', '{scope}', true)"),
        )
        .await
        .unwrap();
    }
    let out = sqlx::query(AssertSqlSafe(sql.to_string()))
        .execute(&mut *tx)
        .await
        .map(|r| r.rows_affected());
    tx.rollback().await.ok();
    out
}

/// A raw pool on `schema` connected as `role`.
async fn pool_as(schema: &common::pg::TestSchema, role: &str) -> PgPool {
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_with(schema.options_as(role))
        .await
        .expect("connect as role")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rls_unset_scope_raises() {
    let (store, schema) = pg_store_fresh().await;
    let app = pool_as(&schema, APP_ROLE).await;
    let outcome = common::catch_body(async move {
        let statements = [
            "SELECT * FROM projects",
            "INSERT INTO delivery_merge_hunks (scope_id, repo, number, path, start_line, end_line)
             VALUES ('01900000-0000-7000-8000-000000000001', 'o/r', 1, 'a.rs', 1, 1)",
            "SELECT count(*) FROM projects WHERE key = 'github.com/acme/one'",
            "INSERT INTO projects (id, key, display_name, created_at)
             VALUES ('01900000-0000-7000-8000-000000000001', 'k', 'k', now())",
            "UPDATE projects SET display_name = 'x'",
            "DELETE FROM projects",
        ];
        for seeded in [false, true] {
            if seeded {
                store
                    .upsert_project("github.com/acme/one", "one", datetime!(2026-12-04 9:00 UTC))
                    .await
                    .unwrap();
            }
            for sql in statements {
                // The policies' USING is an initplan, run when a statement reaches its first
                // row (or starts an index scan on `scope_id`): a read, update or delete that
                // reaches none may return nothing instead of raising. An insert always runs
                // WITH CHECK, and any statement that reaches a row raises.
                let may_pass = !seeded && !sql.starts_with("INSERT");
                match run(&app, None, sql).await {
                    Ok(rows) if may_pass => {
                        assert_eq!(rows, u64::from(sql.contains("count(*)")), "{sql}: rows")
                    }
                    Ok(rows) => panic!("{sql} (seeded {seeded}) ran: {rows} rows"),
                    Err(err) => assert_eq!(
                        code(&err).as_deref(),
                        Some("42501"),
                        "{sql} (seeded {seeded}): {err}"
                    ),
                }
            }
            // A session-level setting emptied by an earlier transaction counts as unset.
            let err = run(
                &app,
                Some(""),
                "INSERT INTO github_cache (key, etag, fetched_at) VALUES ('k', 'e', now())",
            )
            .await
            .expect_err("empty scope");
            assert_eq!(code(&err).as_deref(), Some("42501"), "{err}");
        }
        app.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rls_with_check_rejects_other_scope() {
    let (_store, schema) = pg_store_fresh().await;
    let admin = schema.admin_pool().await;
    let app = pool_as(&schema, APP_ROLE).await;
    let outcome = common::catch_body(async move {
        let a: String = sqlx::query_scalar("SELECT id::text FROM scopes WHERE name = 'default'")
            .fetch_one(&admin)
            .await
            .unwrap();
        let b = uuid::Uuid::now_v7().to_string();
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO scopes (id, name, state, created_at) VALUES ('{b}', 'b', 'active', now())"
        )))
        .execute(&admin)
        .await
        .unwrap();

        // Scope A bound: a row that names B is refused.
        let err = run(
            &app,
            Some(&a),
            &format!(
                "INSERT INTO github_cache (scope_id, key, etag, fetched_at)
                 VALUES ('{b}', 'k', 'e', now())"
            ),
        )
        .await
        .expect_err("insert into B");
        assert_eq!(code(&err).as_deref(), Some("42501"), "{err}");

        // A's own row cannot be moved to B.
        let mut tx = app.begin().await.unwrap();
        exec(
            &mut tx,
            &format!("SELECT set_config('axl.scope_id', '{a}', true)"),
        )
        .await
        .unwrap();
        exec(
            &mut tx,
            "INSERT INTO github_cache (key, etag, fetched_at) VALUES ('k', 'e', now())",
        )
        .await
        .unwrap();
        let err = exec(
            &mut tx,
            &format!("UPDATE github_cache SET scope_id = '{b}'"),
        )
        .await
        .expect_err("move to B");
        assert_eq!(code(&err).as_deref(), Some("42501"), "{err}");
        tx.rollback().await.unwrap();

        // B bound: A's committed row is invisible and untouchable.
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO github_cache (scope_id, key, etag, fetched_at)
             VALUES ('{a}', 'k', 'e', now())"
        )))
        .execute(&admin)
        .await
        .unwrap();
        let mut tx = app.begin().await.unwrap();
        exec(
            &mut tx,
            &format!("SELECT set_config('axl.scope_id', '{b}', true)"),
        )
        .await
        .unwrap();
        let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM github_cache")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(seen, 0);
        let changed = sqlx::query("UPDATE github_cache SET etag = 'x'")
            .execute(&mut *tx)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(changed, 0);
        let deleted = sqlx::query("DELETE FROM github_cache")
            .execute(&mut *tx)
            .await
            .unwrap()
            .rows_affected();
        assert_eq!(deleted, 0);
        tx.commit().await.unwrap();
        let etag: String = sqlx::query_scalar("SELECT etag FROM github_cache")
            .fetch_one(&admin)
            .await
            .unwrap();
        assert_eq!(etag, "e");
        admin.close().await;
        app.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

/// A table's name, `relrowsecurity`, `relforcerowsecurity`, whether it has `scope_id`, its
/// policy count, and the `axl_scope` policy's USING and WITH CHECK.
type CatalogueRow = (
    String,
    bool,
    bool,
    bool,
    i64,
    Option<String>,
    Option<String>,
);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn catalogue_rls_forced() {
    let (_store, schema) = pg_store_fresh().await;
    let admin = schema.admin_pool().await;
    let outcome = common::catch_body(async move {
        let rows: Vec<CatalogueRow> = sqlx::query_as(
            "SELECT c.relname::text, c.relrowsecurity, c.relforcerowsecurity,
                        EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.oid
                                   AND a.attname = 'scope_id' AND NOT a.attisdropped),
                        (SELECT count(*) FROM pg_policy p WHERE p.polrelid = c.oid),
                        (SELECT pg_get_expr(p.polqual, p.polrelid) FROM pg_policy p
                          WHERE p.polrelid = c.oid AND p.polname = 'axl_scope'),
                        (SELECT pg_get_expr(p.polwithcheck, p.polrelid) FROM pg_policy p
                          WHERE p.polrelid = c.oid AND p.polname = 'axl_scope')
                   FROM pg_class c
                  WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind = 'r'
                  ORDER BY 1",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        let mut scoped = 0;
        for (table, rls, force, has_scope, policies, using, check) in rows {
            if UNSCOPED.contains(&table.as_str()) {
                assert!(
                    !rls && !force && policies == 0,
                    "{table} has row-level security"
                );
                continue;
            }
            scoped += 1;
            assert!(has_scope, "{table} has no scope_id");
            assert!(rls, "{table}: row-level security not enabled");
            assert!(force, "{table}: row-level security not forced");
            assert_eq!(policies, 1, "{table}: policies");
            // USING as an initplan: the function runs once per statement, not per row.
            let want_using = "(scope_id = ( SELECT axl_current_scope() AS axl_current_scope))";
            assert_eq!(using.as_deref(), Some(want_using), "{table}: USING");
            let want_check = "(scope_id = axl_current_scope())";
            assert_eq!(check.as_deref(), Some(want_check), "{table}: WITH CHECK");
        }
        assert_eq!(scoped, 112);
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bypass_role_refused_with_two_scopes() {
    let schema = pg_bare_schema().await;
    let backend = schema.backend();
    let app_backend = schema.backend_as(APP_ROLE);
    let admin = schema.admin_pool().await;
    let outcome = common::catch_body(async move {
        ensure_role(&admin, APP_ROLE).await;
        // The tests' admin role is a superuser.
        let storage = open_storage(&backend).await.unwrap();
        assert!(matches!(
            storage.isolation().await.unwrap(),
            Isolation::Bypassed { .. }
        ));
        sqlx::query(
            "INSERT INTO scopes (id, name, state, created_at)
             VALUES (gen_random_uuid(), 'b', 'active', now())",
        )
        .execute(&admin)
        .await
        .unwrap();
        match open_storage(&backend).await {
            Err(StoreError::IsolationBypassed { role }) => assert_eq!(role, "postgres"),
            Err(e) => panic!("{e}"),
            Ok(_) => panic!("opened two scopes under a bypassing role"),
        }
        // A disabled second scope still counts: its rows remain, and the bypassing role
        // would see them from the active scope.
        sqlx::query("UPDATE scopes SET state = 'disabled' WHERE name = 'b'")
            .execute(&admin)
            .await
            .unwrap();
        assert!(matches!(
            open_storage(&backend).await,
            Err(StoreError::IsolationBypassed { .. })
        ));
        sqlx::query("UPDATE scopes SET state = 'active' WHERE name = 'b'")
            .execute(&admin)
            .await
            .unwrap();
        // The same database under a role row-level security applies to.
        let storage = open_storage(&app_backend).await.expect("enforced");
        assert_eq!(storage.isolation().await.unwrap(), Isolation::Enforced);
        assert_eq!(storage.list_scopes(None, 10).await.unwrap().len(), 2);
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bypass_role_warns_with_one() {
    let schema = pg_bare_schema().await;
    let backend = schema.backend();
    let admin = schema.admin_pool().await;
    // The owner serves; the admin role migrates and grants it.
    let owner_backend = Backend::Postgres(PgUrls {
        url: schema.url_with(&format!("%20-c%20role%3D{OWNER_ROLE}")),
        migrate_url: Some(schema.url_with("")),
    });
    let outcome = common::catch_body(async move {
        // One scope under a superuser: served, reported as bypassed (`axl serve` warns),
        // a second scope refused.
        let storage = open_storage(&backend).await.expect("one scope is served");
        assert_eq!(
            storage.isolation().await.unwrap(),
            Isolation::Bypassed {
                role: "postgres".into()
            }
        );
        open_store(&backend).await.expect("its store");
        assert!(matches!(
            storage
                .create_scope("b", datetime!(2026-12-04 9:00 UTC))
                .await,
            Err(StoreError::IsolationBypassed { .. })
        ));
        assert_eq!(storage.list_scopes(None, 10).await.unwrap().len(), 1);

        // An owner is subject to forced security, but bypasses a table that is not forced.
        ensure_role(&admin, OWNER_ROLE).await;
        sqlx::query(AssertSqlSafe(format!(
            "ALTER TABLE projects OWNER TO {OWNER_ROLE}"
        )))
        .execute(&admin)
        .await
        .unwrap();
        let owned = open_storage(&owner_backend).await.expect("owner opens");
        assert_eq!(owned.isolation().await.unwrap(), Isolation::Enforced);
        sqlx::query("ALTER TABLE projects NO FORCE ROW LEVEL SECURITY")
            .execute(&admin)
            .await
            .unwrap();
        assert_eq!(
            owned.isolation().await.unwrap(),
            Isolation::Bypassed {
                role: OWNER_ROLE.into()
            }
        );
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn migrate_role_split() {
    let schema = pg_bare_schema().await;
    let admin = schema.admin_pool().await;
    let name = schema.name().to_string();
    let split = Backend::Postgres(PgUrls {
        url: schema.url_with(&format!("%20-c%20role%3D{APP_ROLE}")),
        migrate_url: Some(schema.url_with(&format!("%20-c%20role%3D{OWNER_ROLE}"))),
    });
    let owner_only = Backend::Postgres(PgUrls::new(
        schema.url_with(&format!("%20-c%20role%3D{OWNER_ROLE}")),
    ));
    ensure_role(&admin, APP_ROLE).await;
    ensure_role(&admin, OWNER_ROLE).await;
    let app = pool_as(&schema, APP_ROLE).await;
    let outcome = common::catch_body(async move {
        sqlx::query(AssertSqlSafe(format!(
            "ALTER SCHEMA \"{name}\" OWNER TO {OWNER_ROLE}"
        )))
        .execute(&admin)
        .await
        .unwrap();

        // The owner migrates, the app role serves, under enforced isolation.
        let storage = open_storage(&split).await.expect("split roles open");
        assert_eq!(storage.isolation().await.unwrap(), Isolation::Enforced);
        let store = open_store(&split).await.unwrap();
        let now = datetime!(2026-12-04 9:00 UTC);
        let project = store
            .upsert_project("github.com/acme/one", "one", now)
            .await
            .unwrap();
        assert_eq!(store.list_projects().await.unwrap(), vec![project.clone()]);
        let owner: String = sqlx::query_scalar(
            "SELECT tableowner::text FROM pg_tables
              WHERE schemaname = current_schema() AND tablename = 'projects'",
        )
        .fetch_one(&admin)
        .await
        .unwrap();
        assert_eq!(owner, OWNER_ROLE);
        // The owner validated the composite keys (lifting FORCE only for the check) and every
        // scoped table is forced again.
        let (unvalidated, unforced): (i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM pg_constraint
                      WHERE contype = 'f' AND NOT convalidated
                        AND connamespace = current_schema()::regnamespace),
                    (SELECT count(*) FROM pg_class
                      WHERE relnamespace = current_schema()::regnamespace AND relkind = 'r'
                        AND relrowsecurity AND NOT relforcerowsecurity)",
        )
        .fetch_one(&admin)
        .await
        .unwrap();
        assert_eq!((unvalidated, unforced), (0, 0));

        // The app role cannot lift the policy or record a migration; it may read them.
        for sql in [
            "ALTER TABLE projects DISABLE ROW LEVEL SECURITY",
            "ALTER TABLE projects NO FORCE ROW LEVEL SECURITY",
            "DROP POLICY axl_scope ON projects",
            "INSERT INTO _sqlx_migrations (version, description, success, checksum,
                                           execution_time)
             VALUES (1, 'x', true, '\\x00', 0)",
            "DELETE FROM _sqlx_migrations",
            "TRUNCATE projects",
        ] {
            let err = run(&app, None, sql).await.expect_err(sql);
            assert_eq!(code(&err).as_deref(), Some("42501"), "{sql}: {err}");
        }
        run(&app, None, "SELECT count(*) FROM _sqlx_migrations")
            .await
            .expect("the app role reads which migrations ran");

        // A restart re-issues the grants; the owner alone (no split) is enforced too, as
        // security is forced.
        open_storage(&split).await.expect("reopen");
        let owned = open_storage(&owner_only).await.expect("owner alone");
        assert_eq!(owned.isolation().await.unwrap(), Isolation::Enforced);
        let mine = open_store(&owner_only).await.unwrap();
        assert_eq!(mine.list_projects().await.unwrap(), vec![project]);
        admin.close().await;
        app.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn create_scope_enabled_when_enforced() {
    let schema = pg_bare_schema().await;
    let backend = schema.backend_as(APP_ROLE);
    let admin = schema.admin_pool().await;
    let outcome = common::catch_body(async move {
        ensure_role(&admin, APP_ROLE).await;
        let now = datetime!(2026-12-04 9:00 UTC);
        let storage = open_storage(&backend).await.unwrap();
        assert_eq!(storage.isolation().await.unwrap(), Isolation::Enforced);
        let b = storage
            .create_scope("b", now)
            .await
            .expect("a second scope");
        assert_eq!(b.name, "b");
        assert!(
            storage.create_scope("b", now).await.is_err(),
            "names are unique"
        );
        assert_eq!(storage.list_scopes(None, 10).await.unwrap().len(), 2);
        assert_eq!(storage.scope_by_name("b").await.unwrap(), Some(b.clone()));
        assert!(matches!(
            open_store(&backend).await,
            Err(StoreError::SeveralScopes)
        ));

        // Each scope's handle writes its own rows; keys resolve to their scope before any
        // scope is bound (`scope_keys` has no row-level security).
        let a = storage
            .scope_by_name(DEFAULT_SCOPE_NAME)
            .await
            .unwrap()
            .unwrap();
        let in_a = storage.scope(a.id).await.unwrap().unwrap();
        let in_b = storage.scope(b.id).await.unwrap().unwrap();
        let token = axle::domain::TokenId::new();
        in_b.insert_token(token, "b", "hash-b", now).await.unwrap();
        assert_eq!(
            storage
                .scope_of_key(ScopeKeyKind::Token, "hash-b")
                .await
                .unwrap(),
            Some(b.id)
        );
        assert_eq!(
            in_b.check_token("hash-b", time::OffsetDateTime::now_utc())
                .await
                .unwrap(),
            Some(token)
        );
        assert_eq!(
            in_a.check_token("hash-b", time::OffsetDateTime::now_utc())
                .await
                .unwrap(),
            None
        );
        in_b.upsert_project("github.com/acme/b", "b", now)
            .await
            .unwrap();
        assert!(in_a.list_projects().await.unwrap().is_empty());
        assert_eq!(in_b.list_projects().await.unwrap().len(), 1);

        // A disabled scope resolves no store.
        sqlx::query("UPDATE scopes SET state = 'disabled' WHERE name = 'b'")
            .execute(&admin)
            .await
            .unwrap();
        assert!(storage.scope(b.id).await.unwrap().is_none());
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

/// Writes rows with a serial `seq` in `store`'s scope: a message, a setting event and an
/// outbox row.
async fn seed_seqs(store: std::sync::Arc<dyn axle::store::Store>) {
    use axle::service::identity::{IdentityInput, IdentityService};
    use axle::service::messages::{MessageService, NewMessage};
    let now = datetime!(2026-12-04 9:00 UTC);
    let clock = std::sync::Arc::new(axle::clock::TestClock::new(now));
    let token = axle::domain::TokenId::new();
    store
        .insert_token(token, "seed", &format!("hash-{token}"), now)
        .await
        .unwrap();
    let me = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/seqs".into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: axle::domain::SessionId::new(),
            token,
        },
    )
    .await
    .unwrap();
    MessageService::new(store.clone(), clock)
        .send(
            &axle::domain::Actor::Agent(me.agent.id, me.session.id),
            NewMessage {
                to: axle::domain::Address::Agent(me.agent.id),
                subject: None,
                body: "seq".into(),
                importance: axle::domain::Importance::Normal,
                reply_to: None,
            },
        )
        .await
        .unwrap();
    let value = serde_json::json!(2);
    store
        .put_setting(
            axle::settings::SettingScope::User,
            "work.max_parallel_builds",
            Some(&value),
            "seed",
            now,
        )
        .await
        .unwrap();
    store
        .insert_outbox("TaskChanged", None, &serde_json::json!({}), now)
        .await
        .unwrap();
}

/// The `messages`, `setting_events` and `outbox` sequences are database-wide, but an archive
/// import sees only its own scope's rows: it must never move a sequence below another
/// scope's rows, or that scope's next row collides on `seq`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_import_never_lowers_sequences() {
    use axle::store::archive::{ArchiveRow, ArchiveSink, ArchiveSnapshot, ArchiveSource};

    #[derive(Default)]
    struct VecSink(Vec<(String, ArchiveRow)>);
    #[async_trait::async_trait]
    impl ArchiveSink for VecSink {
        async fn begin(&mut self, _: &ArchiveSnapshot) -> axle::store::StoreResult<()> {
            Ok(())
        }
        async fn row(&mut self, t: &'static str, r: ArchiveRow) -> axle::store::StoreResult<()> {
            self.0.push((t.to_string(), r));
            Ok(())
        }
    }
    struct VecSource(std::vec::IntoIter<(String, ArchiveRow)>);
    #[async_trait::async_trait]
    impl ArchiveSource for VecSource {
        async fn next_row(&mut self) -> axle::store::StoreResult<Option<(String, ArchiveRow)>> {
            Ok(self.0.next())
        }
    }

    let schema = pg_bare_schema().await;
    let backend = schema.backend_as(APP_ROLE);
    let admin = schema.admin_pool().await;
    ensure_role(&admin, APP_ROLE).await;
    let outcome = common::catch_body(async move {
        let now = datetime!(2026-12-04 9:00 UTC);
        let storage = open_storage(&backend).await.unwrap();
        let a = storage
            .scope_by_name(DEFAULT_SCOPE_NAME)
            .await
            .unwrap()
            .unwrap();
        let a = storage.scope(a.id).await.unwrap().unwrap();
        let b = storage.create_scope("b", now).await.unwrap();
        let b = storage.scope(b.id).await.unwrap().unwrap();

        // B's rows sit above the range the archive brings, so the import itself is clean.
        let seqs = [
            ("messages", "seq"),
            ("setting_events", "seq"),
            ("outbox", "seq"),
        ];
        for (table, col) in seqs {
            sqlx::query(AssertSqlSafe(format!(
                "SELECT setval(pg_get_serial_sequence('{table}', '{col}'), 50)"
            )))
            .execute(&admin)
            .await
            .unwrap();
        }
        seed_seqs(b.clone()).await;

        // An archive of low seqs from a database of its own, imported into the empty A.
        let (source, _file) = common::sqlite_store_fresh().await;
        seed_seqs(source.clone()).await;
        let mut sink = VecSink::default();
        source.archive_export(&mut sink).await.unwrap();
        let plan = axle::store::archive::ImportPlan {
            outbox_seq: 1,
            require_empty: true,
            merge: None,
        };
        a.archive_import(&plan, &mut VecSource(sink.0.into_iter()))
            .await
            .expect("import into A");

        // Every sequence is still at or above the highest seq of any scope.
        for (table, col) in seqs {
            let (last, max): (i64, i64) = sqlx::query_as(AssertSqlSafe(format!(
                "SELECT pg_sequence_last_value(pg_get_serial_sequence('{table}', '{col}')::regclass),
                        (SELECT MAX({col}) FROM {table})::int8"
            )))
            .fetch_one(&admin)
            .await
            .unwrap();
            assert!(last >= max, "{table}: sequence at {last}, rows up to {max}");
        }
        // And B keeps writing.
        seed_seqs(b).await;
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

/// The foreign keys to a scoped table: every one is composite (see
/// `catalogue_fks_are_composite`). A literal, so a new one is a conscious change.
const COMPOSITE_FKS: usize = 122;

/// The foreign keys that stay single-column: their parent is server-level.
const SINGLE_COLUMN_FKS: [&str; 18] = [
    "enrollments_token_id_fkey",
    "fleet_nodes_token_id_fkey",
    "fleet_runs_run_token_id_fkey",
    "host_aliases_token_id_fkey",
    "host_releases_token_id_fkey",
    "limit_continuations_scope_id_fkey",
    "limit_stops_scope_id_fkey",
    "messages_token_id_fkey",
    "operator_task_dispatches_scope_id_fkey",
    "sessions_token_id_fkey",
    "task_events_token_id_fkey",
    "tasks_token_id_fkey",
    "token_grants_token_id_fkey",
    "usage_records_token_id_fkey",
    "tokens_replaced_by_fkey",
    "scope_keys_scope_id_fkey",
    "token_grants_scope_id_fkey",
    "turn_reminders_scope_id_fkey",
];

/// A foreign key's name, child, parent, child and parent columns, `convalidated`, and its
/// definition.
type FkRow = (
    String,
    String,
    String,
    Vec<String>,
    Vec<String>,
    bool,
    String,
);

/// Foreign-key checks ignore row-level security, so a reference to a scoped table must name
/// `scope_id` on both sides: then a row can only point at a parent of its own scope.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn catalogue_fks_are_composite() {
    let (_store, schema) = pg_store_fresh().await;
    let admin = schema.admin_pool().await;
    let outcome = common::catch_body(async move {
        let rows: Vec<FkRow> = sqlx::query_as(
            "SELECT c.conname::text, c.conrelid::regclass::text, c.confrelid::regclass::text,
                    ARRAY(SELECT a.attname::text FROM unnest(c.conkey) WITH ORDINALITY k(n, i)
                            JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n
                           ORDER BY k.i),
                    ARRAY(SELECT a.attname::text FROM unnest(c.confkey) WITH ORDINALITY k(n, i)
                            JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.n
                           ORDER BY k.i),
                    c.convalidated, pg_get_constraintdef(c.oid)
               FROM pg_constraint c
              WHERE c.contype = 'f' AND c.connamespace = current_schema()::regnamespace
              ORDER BY 1",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        let mut composite = 0;
        let mut single = Vec::new();
        for (name, child, parent, cols, parent_cols, valid, def) in rows {
            assert!(valid, "{name} is not validated");
            if UNSCOPED.contains(&parent.as_str()) {
                assert_eq!(cols.len(), 1, "{name}: {def}");
                single.push(name);
                continue;
            }
            composite += 1;
            assert_eq!(
                cols.first().map(String::as_str),
                Some("scope_id"),
                "{name}: {def}"
            );
            assert_eq!(
                parent_cols.first().map(String::as_str),
                Some("scope_id"),
                "{name}: {def}"
            );
            assert!(cols.len() >= 2, "{child} → {parent}: {def}");
            assert_eq!(cols.len(), parent_cols.len(), "{name}: {def}");
            if name == "account_limits_session_id_fkey" {
                assert!(def.ends_with("ON DELETE SET NULL (session_id)"), "{def}");
            }
            if name == "pending_pr_merges_task_id_pr_url_fkey" {
                assert_eq!(cols, ["scope_id", "task_id", "pr_url"], "{def}");
                assert!(def.ends_with("ON DELETE CASCADE"), "{def}");
            }
        }
        assert_eq!(composite, COMPOSITE_FKS);
        single.sort();
        let mut want = SINGLE_COLUMN_FKS.map(String::from).to_vec();
        want.sort();
        assert_eq!(single, want);
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

/// The swap migration's first drop needs ACCESS EXCLUSIVE on `tasks`. Behind an open write
/// it fails with 55P03 once `lock_timeout` passes, instead of queueing every other statement
/// on `tasks` behind it; once the write ends, the same SQL succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fk_add_times_out_not_blocks() {
    let (_store, schema) = pg_store_fresh().await;
    let admin = schema.admin_pool().await;
    let outcome = common::catch_body(async move {
        let swap = include_str!("../migrations/postgres/202612050230_scope_fk_swap.sql");
        assert!(swap.contains("SET LOCAL lock_timeout = '5s';"));
        let swap = swap.replace(
            "SET LOCAL lock_timeout = '5s';",
            "SET LOCAL lock_timeout = '1s';",
        );

        let mut writer = admin.begin().await.unwrap();
        exec(&mut writer, "LOCK TABLE tasks IN ROW EXCLUSIVE MODE")
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let mut tx = admin.begin().await.unwrap();
        let err = sqlx::raw_sql(AssertSqlSafe(swap.clone()))
            .execute(&mut *tx)
            .await
            .expect_err("the swap waits on the writer");
        let waited = started.elapsed();
        tx.rollback().await.unwrap();
        assert_eq!(code(&err).as_deref(), Some("55P03"), "{err}");
        assert!(
            waited < std::time::Duration::from_secs(4),
            "waited {waited:?}"
        );

        writer.rollback().await.unwrap();
        let mut tx = admin.begin().await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(swap))
            .execute(&mut *tx)
            .await
            .expect("the swap after the writer ends");
        tx.rollback().await.unwrap();
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

/// `PURGE_ORDER` is exactly the scoped tables, and every foreign key between two of them
/// has its child first, but for the self-references, which `PURGE_SELF_REFS` names in full.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn purge_order_matches_catalogue() {
    use axle::store::{PURGE_ORDER, PURGE_SELF_REFS};
    let (_store, schema) = pg_store_fresh().await;
    let admin = schema.admin_pool().await;
    let outcome = common::catch_body(async move {
        let mut scoped: Vec<String> = sqlx::query_scalar(
            "SELECT c.relname::text FROM pg_class c
              WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind = 'r'
              ORDER BY 1",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        scoped.retain(|t| !UNSCOPED.contains(&t.as_str()));
        let mut order: Vec<String> = PURGE_ORDER.iter().map(|t| t.to_string()).collect();
        order.sort();
        assert_eq!(order, scoped, "PURGE_ORDER is the scoped tables");

        let fks: Vec<(String, String, Vec<String>)> = sqlx::query_as(
            "SELECT c.conrelid::regclass::text, c.confrelid::regclass::text,
                    ARRAY(SELECT a.attname::text FROM unnest(c.conkey) k(n)
                            JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n
                           WHERE a.attname <> 'scope_id')
               FROM pg_constraint c
              WHERE c.contype = 'f' AND c.connamespace = current_schema()::regnamespace",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        let pos = |t: &str| PURGE_ORDER.iter().position(|x| *x == t);
        let mut self_refs: Vec<(String, String)> = Vec::new();
        for (child, parent, cols) in fks {
            let (Some(c), Some(p)) = (pos(&child), pos(&parent)) else {
                continue;
            };
            if c == p {
                for col in cols {
                    self_refs.push((child.clone(), col));
                }
                continue;
            }
            assert!(c < p, "{child} must be purged before {parent}");
        }
        self_refs.sort();
        let mut want: Vec<(String, String)> = PURGE_SELF_REFS
            .iter()
            .flat_map(|(t, cols)| cols.iter().map(|c| (t.to_string(), c.to_string())))
            .collect();
        want.sort();
        assert_eq!(
            self_refs, want,
            "PURGE_SELF_REFS names every self-reference"
        );
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}

/// A purge (and any per-scope scan) finds a scope's rows through an index: every scoped
/// table has one whose first column is `scope_id`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_scoped_table_has_scope_index() {
    let (_store, schema) = pg_store_fresh().await;
    let admin = schema.admin_pool().await;
    let outcome = common::catch_body(async move {
        let missing: Vec<String> = sqlx::query_scalar(
            "SELECT c.relname::text FROM pg_class c
              WHERE c.relnamespace = current_schema()::regnamespace AND c.relkind = 'r'
                AND EXISTS (SELECT 1 FROM pg_attribute a WHERE a.attrelid = c.oid
                               AND a.attname = 'scope_id' AND NOT a.attisdropped)
                AND c.relname NOT IN ('scope_keys', 'token_grants')
                AND NOT EXISTS (
                    SELECT 1 FROM pg_index i
                      JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = i.indkey[0]
                     WHERE i.indrelid = c.oid AND a.attname = 'scope_id')
              ORDER BY 1",
        )
        .fetch_all(&admin)
        .await
        .unwrap();
        assert!(missing.is_empty(), "no scope_id index: {missing:?}");
        admin.close().await;
    })
    .await;
    schema.drop().await;
    common::resume(outcome);
}
