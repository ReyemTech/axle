//! Row-level security on PostgreSQL: the catalogue, what a statement without a scope or with
//! another scope's id gets, the runtime/migrate role split, and the refusal of several scopes
//! under a role that bypasses it. Postgres only (`--features pg-tests`).
#![cfg(feature = "pg-tests")]

#[macro_use]
mod common;

use axle::config::{Backend, PgUrls};
use axle::store::{
    DEFAULT_SCOPE_NAME, Isolation, ScopeKeyKind, StoreError, open_storage, open_store,
};
use common::{APP_ROLE, ensure_role, pg_bare_schema, pg_store};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use time::macros::datetime;

/// The role `migrate_role_split` migrates as. Created once per server, never dropped.
const OWNER_ROLE: &str = "axl_test_owner";

/// The tables row-level security leaves alone.
const UNSCOPED: [&str; 5] = [
    "scopes",
    "scope_keys",
    "token_grants",
    "tokens",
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
/// given, and returns its outcome.
async fn run(pool: &PgPool, scope: Option<&str>, sql: &str) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await.unwrap();
    if let Some(scope) = scope {
        exec(
            &mut tx,
            &format!("SELECT set_config('axl.scope_id', '{scope}', true)"),
        )
        .await
        .unwrap();
    }
    let out = exec(&mut tx, sql).await;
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
    let (store, schema) = pg_store().await;
    let app = pool_as(&schema, APP_ROLE).await;
    let outcome = common::catch_body(async move {
        let statements = [
            "SELECT * FROM projects",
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
                let err = run(&app, None, sql).await.expect_err(sql);
                assert_eq!(
                    code(&err).as_deref(),
                    Some("42501"),
                    "{sql} (seeded {seeded}): {err}"
                );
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
    let (_store, schema) = pg_store().await;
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
    let (_store, schema) = pg_store().await;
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
            let want = "(scope_id = axl_current_scope())";
            assert_eq!(using.as_deref(), Some(want), "{table}: USING");
            assert_eq!(check.as_deref(), Some(want), "{table}: WITH CHECK");
        }
        assert_eq!(scoped, 44);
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
        // A disabled second scope is not served, so it does not count.
        sqlx::query("UPDATE scopes SET state = 'disabled' WHERE name = 'b'")
            .execute(&admin)
            .await
            .unwrap();
        open_storage(&backend).await.expect("one active scope");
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
        assert_eq!(in_b.use_token("hash-b", now).await.unwrap(), Some(token));
        assert_eq!(in_a.use_token("hash-b", now).await.unwrap(), None);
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
