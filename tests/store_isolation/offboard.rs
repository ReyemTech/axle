//! Offboarding a scope on PostgreSQL: disable (reversible, resolves nothing), the race of two
//! disables, and a batched purge that empties every scoped table of that scope only.

use super::*;
use axle::domain::{EnrollmentKind, ScopeId, ScopeInfo};
use axle::store::{DeliveryHook, PURGE_ORDER, PurgeProgress, ScopeKeyKind, Storage, StoreError};

/// B's keys: a token granted B only, a token granted A and B, a pending enrollment and a
/// hook, all written through B's handle (the shared token is also granted A).
struct Keys {
    only_b: TokenId,
    shared: TokenId,
}

const ONLY_B: &str = "hash-only-b";
const SHARED: &str = "hash-shared";
const ENROLL: &str = "hash-enroll-b";
const HOOK: &str = "hook-b";

async fn keys_in_b(a: &ScopeInfo, b_store: &Arc<dyn Store>) -> Keys {
    let only_b = TokenId::new();
    b_store
        .insert_token(only_b, "only b", ONLY_B, T0)
        .await
        .unwrap();
    let shared = TokenId::new();
    b_store
        .insert_token(shared, "shared", SHARED, T0)
        .await
        .unwrap();
    assert!(
        b_store
            .grant_token_scope(shared, a.id, T0 + Duration::minutes(1))
            .await
            .unwrap()
    );
    b_store
        .insert_enrollment(&NewEnrollment {
            id: EnrollmentId::new(),
            kind: EnrollmentKind::Code,
            secret_hash: ENROLL,
            user_code_hash: None,
            label: "laptop",
            host: HOST,
            requester_ip: None,
            now: T0,
            expires_at: T0 + Duration::hours(1),
        })
        .await
        .unwrap();
    let project = b_store
        .upsert_project("github.com/acme/hooked", "hooked", T0)
        .await
        .unwrap();
    b_store
        .put_hook(&DeliveryHook {
            project_id: project.id,
            hook_id: HOOK.into(),
            secret_sealed: vec![1, 2, 3],
            secret_fingerprint: "abcd1234".into(),
            created_at: T0,
            rotated_at: None,
        })
        .await
        .unwrap();
    Keys { only_b, shared }
}

async fn of(storage: &Arc<dyn Storage>, kind: ScopeKeyKind, hash: &str) -> Option<ScopeId> {
    storage.scope_of_key(kind, hash).await.unwrap()
}

fn names(scopes: Vec<ScopeInfo>) -> Vec<String> {
    scopes.into_iter().map(|s| s.name).collect()
}

/// Everything B answers while active.
async fn check_active(
    storage: &Arc<dyn Storage>,
    b_store: &Arc<dyn Store>,
    a: &ScopeInfo,
    b: &ScopeInfo,
    keys: &Keys,
) {
    assert!(storage.scope(b.id).await.unwrap().is_some());
    assert_eq!(of(storage, ScopeKeyKind::Token, ONLY_B).await, Some(b.id));
    assert_eq!(of(storage, ScopeKeyKind::Token, SHARED).await, Some(b.id));
    assert_eq!(
        of(storage, ScopeKeyKind::EnrollSecret, ENROLL).await,
        Some(b.id)
    );
    assert_eq!(of(storage, ScopeKeyKind::Hook, HOOK).await, Some(b.id));
    let mut both = vec![a.name.clone(), b.name.clone()];
    both.sort();
    assert_eq!(
        names(b_store.token_scopes(keys.shared).await.unwrap()),
        both
    );
    assert_eq!(
        b_store.use_token(ONLY_B, T0).await.unwrap(),
        Some(keys.only_b)
    );
}

pg_storage_matrix!(
    disabled_scope_resolves_nothing,
    |storage: Arc<dyn Storage>, a: ScopeInfo, b: ScopeInfo| async move {
        let a_store = storage.scope(a.id).await.unwrap().unwrap();
        let b_store = storage.scope(b.id).await.unwrap().unwrap();
        let keys = keys_in_b(&a, &b_store).await;
        let a_token = TokenId::new();
        a_store
            .insert_token(a_token, "a", "hash-a", T0)
            .await
            .unwrap();
        check_active(&storage, &b_store, &a, &b, &keys).await;

        storage.disable_scope(b.id, T0).await.unwrap();
        // Disabling twice is a no-op.
        storage.disable_scope(b.id, T0).await.unwrap();
        assert!(storage.scope(b.id).await.unwrap().is_none());
        assert!(storage.disabled_scope(b.id).await.unwrap().is_some());
        assert!(storage.disabled_scope(a.id).await.unwrap().is_none());
        for (kind, hash) in [
            (ScopeKeyKind::Token, ONLY_B),
            (ScopeKeyKind::Token, SHARED),
            (ScopeKeyKind::EnrollSecret, ENROLL),
            (ScopeKeyKind::Hook, HOOK),
        ] {
            assert_eq!(of(&storage, kind, hash).await, None, "{hash}");
        }
        assert_eq!(
            names(a_store.token_scopes(keys.shared).await.unwrap()),
            vec![a.name.clone()]
        );
        // The handle taken before the disable no longer authenticates.
        assert_eq!(b_store.use_token(ONLY_B, T0).await.unwrap(), None);
        assert_eq!(b_store.use_token(SHARED, T0).await.unwrap(), None);
        // A resolves and authenticates as before.
        assert!(storage.scope(a.id).await.unwrap().is_some());
        assert_eq!(
            of(&storage, ScopeKeyKind::Token, "hash-a").await,
            Some(a.id)
        );
        assert_eq!(
            a_store.use_token("hash-a", T0).await.unwrap(),
            Some(a_token)
        );
        assert_eq!(
            a_store.use_token(SHARED, T0).await.unwrap(),
            Some(keys.shared)
        );

        storage.enable_scope(b.id).await.unwrap();
        storage.enable_scope(b.id).await.unwrap();
        assert!(storage.disabled_scope(b.id).await.unwrap().is_none());
        check_active(&storage, &b_store, &a, &b, &keys).await;
    }
);

pg_storage_matrix!(
    concurrent_disables_leave_one_active,
    |storage: Arc<dyn Storage>, a: ScopeInfo, b: ScopeInfo| async move {
        for _ in 0..5 {
            let (one, two) = tokio::join!(
                storage.disable_scope(a.id, T0),
                storage.disable_scope(b.id, T0)
            );
            let refused = [&one, &two]
                .iter()
                .filter(|r| matches!(r, Err(StoreError::LastActiveScope)))
                .count();
            assert_eq!(refused, 1, "{one:?} {two:?}");
            assert!(one.is_ok() || two.is_ok(), "{one:?} {two:?}");
            let active = storage
                .list_scopes(None, 10)
                .await
                .unwrap()
                .into_iter()
                .filter(|s| s.state == axle::domain::ScopeState::Active)
                .count();
            assert_eq!(active, 1);
            storage.enable_scope(a.id).await.unwrap();
            storage.enable_scope(b.id).await.unwrap();
        }
    }
);

/// Rows with `scope_id = scope` in each of `PURGE_ORDER`'s tables, read as the admin role
/// (no row-level security).
async fn rows_in(admin: &sqlx::PgPool, scope: ScopeId) -> Vec<(&'static str, i64)> {
    let mut out = Vec::new();
    for table in PURGE_ORDER {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT count(*) FROM \"{table}\" WHERE scope_id = $1"
        )))
        .bind(scope.as_uuid())
        .fetch_one(admin)
        .await
        .unwrap();
        out.push((table, n));
    }
    out
}

async fn export_rows(store: &dyn Store) -> Vec<String> {
    #[derive(Default)]
    struct Sink(Vec<String>);
    #[async_trait::async_trait]
    impl axle::store::archive::ArchiveSink for Sink {
        async fn begin(
            &mut self,
            _: &axle::store::archive::ArchiveSnapshot,
        ) -> axle::store::StoreResult<()> {
            Ok(())
        }
        async fn row(
            &mut self,
            table: &'static str,
            row: axle::store::archive::ArchiveRow,
        ) -> axle::store::StoreResult<()> {
            self.0
                .push(format!("{table} {}", serde_json::to_string(&row).unwrap()));
            Ok(())
        }
    }
    let mut sink = Sink::default();
    store.archive_export(&mut sink).await.unwrap();
    sink.0.sort();
    sink.0
}

/// Not `pg_storage_matrix!`: the body also needs raw pools, for seeding and the admin view.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn purge_scope_empties_every_table() {
    let (storage, a, b, schema) = crate::common::pg_two_scopes_storage().await;
    let admin = schema.admin_pool().await;
    let raw_b = schema.pool_in(b.id).await;
    let outcome = crate::common::catch_body(purge_body(storage, a, b, admin, raw_b)).await;
    schema.drop().await;
    crate::common::resume(outcome);
}

async fn purge_body(
    storage: Arc<dyn Storage>,
    a: ScopeInfo,
    b: ScopeInfo,
    admin: sqlx::PgPool,
    raw_b: sqlx::PgPool,
) {
    let a_store = storage.scope(a.id).await.unwrap().unwrap();
    let b_store = storage.scope(b.id).await.unwrap().unwrap();
    // B: a row in every scoped table (the archive tests' dataset: folded projects and
    // agents, subtasks waiting on tasks, replies, PRs with a pending merge, usage,
    // limits, handoffs, settings), plus its keys. A: the isolation world.
    let raw = crate::common::RawDb::Postgres(raw_b);
    crate::common::archive_seed::seed_all(&raw).await;
    raw.close().await;
    let keys = keys_in_b(&a, &b_store).await;
    World::new(a_store.clone(), b_store.clone()).await;
    let seeded = rows_in(&admin, b.id).await;
    let empty: Vec<_> = seeded.iter().filter(|(_, n)| *n == 0).collect();
    assert!(empty.is_empty(), "B has no rows in {empty:?}");
    let a_before = export_rows(&*a_store).await;
    let a_rows = rows_in(&admin, a.id).await;

    assert!(matches!(
        storage.purge_scope(b.id, 7, T0).await,
        Err(StoreError::ScopeActive)
    ));
    storage.disable_scope(b.id, T0).await.unwrap();
    let mut total = 0;
    let mut calls = 0;
    loop {
        let PurgeProgress { deleted, done } = storage.purge_scope(b.id, 7, T0).await.unwrap();
        assert!(deleted <= 7, "{deleted}");
        calls += 1;
        total += deleted;
        if done {
            break;
        }
        assert!(deleted > 0, "call {calls} made no progress");
        assert!(calls < 10_000);
    }
    assert!(total > 0);
    // Idempotent once gone.
    assert_eq!(
        storage.purge_scope(b.id, 7, T0).await.unwrap(),
        PurgeProgress {
            deleted: 0,
            done: true
        }
    );

    let left: Vec<_> = rows_in(&admin, b.id)
        .await
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .collect();
    assert!(left.is_empty(), "B rows left: {left:?}");
    let count = |sql: &'static str| {
        let admin = admin.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .bind(b.id.as_uuid())
                .fetch_one(&admin)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        count("SELECT count(*) FROM scope_keys WHERE scope_id = $1").await,
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM token_grants WHERE scope_id = $1").await,
        0
    );
    assert_eq!(count("SELECT count(*) FROM scopes WHERE id = $1").await, 0);
    let revoked: Option<time::OffsetDateTime> =
        sqlx::query_scalar("SELECT revoked_at FROM tokens WHERE id = $1")
            .bind(keys.only_b.as_uuid())
            .fetch_one(&admin)
            .await
            .unwrap();
    assert_eq!(revoked, Some(T0), "the B-only token is revoked");
    // (Before using the shared token, which stamps its last use.)
    assert_eq!(rows_in(&admin, a.id).await, a_rows);
    assert_eq!(export_rows(&*a_store).await, a_before, "A unchanged");
    assert_eq!(
        a_store.use_token(SHARED, T0).await.unwrap(),
        Some(keys.shared),
        "the shared token still works in A"
    );
    assert_eq!(of(&storage, ScopeKeyKind::Token, SHARED).await, Some(a.id));
    assert_eq!(of(&storage, ScopeKeyKind::Token, ONLY_B).await, None);
    admin.close().await;
}
