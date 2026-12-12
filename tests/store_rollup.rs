//! The usage rollup (`store::rollup`): every summary read through it equals the raw read,
//! after the writers' deltas (inserts, merges, reprices), after a rebuild, after the
//! migration's backfill, under concurrent writers and rebuilds, and per scope.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::Clock;
use axle::domain::Billing;
#[allow(unused_imports)]
use axle::domain::ScopeInfo;
use axle::store::rollup::{RollupDomain, bucket_of};
use axle::store::{NewUsage, Priced, Store, UsageBatch, UsageFilter, UsageGroup};
use common::RawDb;
use common::rollup::{Lcg, Scenario, T0, TestPricer, random_record};
use time::{Duration, OffsetDateTime};

/// The rollup's rows as `(cell_key, measures)`, sorted, for comparing two computations.
async fn cells(raw: &RawDb) -> Vec<String> {
    raw.texts(
        "SELECT cell_key || ' ' || CAST(alloc_requests AS TEXT) || ' '
                || CAST(lead_requests AS TEXT) || ' ' || CAST(alloc_unpriced AS TEXT) || ' '
                || CAST(lead_unpriced AS TEXT) || ' ' || CAST(ROUND(input * 1000) AS TEXT) || ' '
                || CAST(ROUND(cost_micros * 1000) AS TEXT)
           FROM usage_rollup
          WHERE alloc_requests <> 0 OR lead_requests <> 0 OR alloc_unpriced <> 0
             OR lead_unpriced <> 0 OR input <> 0 OR cost_micros <> 0
          ORDER BY cell_key",
    )
    .await
}

store_matrix_raw!(
    writes_keep_the_rollup_equal_to_raw,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let mut s = Scenario::new(store.clone()).await;
        let mut rng = Lcg(7);
        s.random(&mut rng, 300, "r").await;
        let filters = s.filters();
        rollup_matches_raw!(store, filters, "after inserts");

        // Merges: the same keys again, bigger counts, from the sessions that sent them.
        let again: Vec<(usize, NewUsage)> = s.reported.iter().step_by(7).cloned().collect();
        for (who, mut rec) in again {
            rec.counts.input += 1_000;
            rec.counts.cache_read += 77;
            let w = s.report(who, &[rec]).await;
            assert_eq!(w.duplicate, 1);
        }
        rollup_matches_raw!(store, filters, "after merges");

        // A reprice to no price, then back.
        let rows = store
            .usage_to_reprice(None, false, None, 10_000)
            .await
            .unwrap();
        let some: Vec<_> = rows.iter().step_by(3).collect();
        let none: Vec<_> = some.iter().map(|r| (r.id, None)).collect();
        store.set_usage_costs(&none).await.unwrap();
        rollup_matches_raw!(store, filters, "after unpricing");
        let back: Vec<_> = some
            .iter()
            .map(|r| {
                (
                    r.id,
                    Some(Priced {
                        cost_micros: r.counts.input * 2 + 1,
                        price_ref: "test#again".into(),
                    }),
                )
            })
            .collect();
        store.set_usage_costs(&back).await.unwrap();
        rollup_matches_raw!(store, filters, "after repricing");

        // A rebuild computes the same cells, keys included, as the writers' deltas
        // (`UsageCell::key` in Rust, the SQL concatenation in the rebuild).
        let before = cells(&raw).await;
        assert!(!before.is_empty());
        let now = s.clock.now();
        let done = store
            .rebuild_rollup(RollupDomain::Usage, None, now)
            .await
            .unwrap();
        assert_eq!(done.buckets, None);
        assert_eq!(cells(&raw).await, before, "a full rebuild changes nothing");
        // A partial rebuild too.
        let done = store
            .rebuild_rollup(RollupDomain::Usage, Some(T0), now)
            .await
            .unwrap();
        assert!(done.buckets.unwrap() > 0);
        assert_eq!(
            cells(&raw).await,
            before,
            "a partial rebuild changes nothing"
        );
        let state = store
            .rollup_state(RollupDomain::Usage)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.version, RollupDomain::Usage.version());
        assert_eq!(state.cursor, Some(now));
        assert_eq!(state.rebuilt_at, now);
        rollup_matches_raw!(store, filters, "after rebuilds");
    }
);

store_matrix_raw!(
    a_damaged_rollup_is_repaired_by_a_rebuild,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let mut s = Scenario::new(store.clone()).await;
        s.random(&mut Lcg(11), 80, "d").await;
        let before = cells(&raw).await;
        raw.execute_raw("UPDATE usage_rollup SET input = input + 5, lead_requests = 0")
            .await
            .unwrap();
        raw.execute_raw("DELETE FROM usage_rollup WHERE alloc_unpriced > 0")
            .await
            .unwrap();
        assert_ne!(cells(&raw).await, before);
        // The reconcile from the cursor misses nothing received since: here, everything.
        let since = axle::service::stats::reconcile_since(&*store, RollupDomain::Usage)
            .await
            .unwrap();
        assert!(since.is_some(), "the migration stored a state");
        store
            .rebuild_rollup(
                RollupDomain::Usage,
                Some(T0 - Duration::days(1)),
                s.clock.now(),
            )
            .await
            .unwrap();
        assert_eq!(cells(&raw).await, before);
        rollup_matches_raw!(store, s.filters());
    }
);

store_matrix_raw!(
    merged_agents_projects_and_renamed_hosts_resolve_when_read,
    |store: Arc<dyn Store>, raw: RawDb| async move {
        let mut s = Scenario::new(store.clone()).await;
        s.random(&mut Lcg(3), 150, "m").await;
        let (a, b, c) = (&s.a, &s.b, &s.c);
        let (pa, pb) = (
            a.project.as_ref().unwrap().id,
            b.project.as_ref().unwrap().id,
        );
        raw.execute_raw(&format!(
            "UPDATE projects SET merged_into = '{pa}' WHERE id = '{pb}'"
        ))
        .await
        .unwrap();
        raw.execute_raw(&format!(
            "UPDATE agents SET merged_into = '{}' WHERE id = '{}'",
            a.agent.id, c.agent.id
        ))
        .await
        .unwrap();
        raw.execute_raw(&format!(
            "UPDATE agents SET host = 'renamed' WHERE id = '{}'",
            b.agent.id
        ))
        .await
        .unwrap();
        let mut filters = s.filters();
        filters.push(UsageFilter {
            hosts: vec!["renamed".into()],
            ..UsageFilter::default()
        });
        filters.push(UsageFilter {
            project: Some(pa),
            agents: vec![a.agent.id],
            ..UsageFilter::default()
        });
        rollup_matches_raw!(store, filters);
        let by_project = store
            .usage_summary(&UsageFilter::default(), UsageGroup::Project)
            .await
            .unwrap();
        assert!(
            !by_project
                .iter()
                .any(|r| r.key.as_deref() == Some(&pb.to_string())),
            "the merged project folds into its target"
        );
    }
);

store_matrix!(
    concurrent_writers_and_rebuilds_agree_with_raw,
    |store: Arc<dyn Store>| async move {
        let s = Scenario::new(store.clone()).await;
        let now = s.clock.now();
        let mut jobs = tokio::task::JoinSet::new();
        for w in 0..8u64 {
            let store = store.clone();
            let r = s.sessions()[(w % 4) as usize].clone();
            jobs.spawn(async move {
                let mut rng = Lcg(100 + w);
                for i in 0..15 {
                    // Writers 0 and 4 (one session) race on the same keys: merges.
                    let key = if w % 4 == 0 {
                        format!("shared-{i}")
                    } else {
                        format!("w{w}-{i}")
                    };
                    let recs = [random_record(&mut rng, &key)];
                    let batch = UsageBatch {
                        session: r.session.id,
                        agent: &r.agent,
                        token: r.session.token_id,
                        parser: "test/1",
                        harness_session_id: None,
                        records: &recs,
                        now,
                    };
                    store.insert_usage(&batch, &TestPricer).await.unwrap();
                }
            });
        }
        for _ in 0..3 {
            let store = store.clone();
            jobs.spawn(async move {
                for since in [None, Some(T0 - Duration::hours(1))] {
                    store
                        .rebuild_rollup(RollupDomain::Usage, since, now)
                        .await
                        .unwrap();
                }
            });
        }
        while let Some(done) = jobs.join_next().await {
            done.unwrap();
        }
        rollup_matches_raw!(store, s.filters());
    }
);

// Postgres only: a SQLite database holds one scope.
pg_storage_matrix!(
    scopes_keep_their_own_rollup_and_a_purge_removes_it,
    |storage: Arc<dyn axle::store::Storage>, a: ScopeInfo, b: ScopeInfo| async move {
        let home = storage.scope(a.id).await.unwrap().unwrap();
        let other = storage.scope(b.id).await.unwrap().unwrap();
        let mut s = Scenario::new(other.clone()).await;
        s.random(&mut Lcg(5), 60, "o").await;
        rollup_matches_raw!(other, s.filters());
        let total = |st: Arc<dyn Store>| async move {
            st.usage_summary(&UsageFilter::default(), UsageGroup::Total)
                .await
                .unwrap()
                .remove(0)
        };
        assert_eq!(total(other.clone()).await.requests, 60);
        assert_eq!(total(home.clone()).await.requests, 0, "isolated");
        // A rebuild in one scope leaves the other's cells alone.
        let done = home
            .rebuild_rollup(RollupDomain::Usage, None, T0)
            .await
            .unwrap();
        assert_eq!(done.rows, 0);
        assert_eq!(total(other.clone()).await.requests, 60);
        rollup_matches_raw!(other, s.filters());

        storage.disable_scope(b.id, T0).await.unwrap();
        while !storage.purge_scope(b.id, 1000, T0).await.unwrap().done {}
        assert!(storage.scope_by_name(&b.name).await.unwrap().is_none());
        assert_eq!(total(home).await.requests, 0);
    }
);

// An empty range, and a range wholly inside one hour, still answer one Total row.
store_matrix!(
    edge_ranges_read_like_raw,
    |store: Arc<dyn Store>| async move {
        let mut s = Scenario::new(store.clone()).await;
        s.random(&mut Lcg(9), 40, "e").await;
        let at = |m: i64| Some(T0 + Duration::minutes(m));
        let filters = vec![
            UsageFilter {
                from: at(600),
                to: at(400),
                ..UsageFilter::default()
            },
            UsageFilter {
                from: at(601),
                to: at(659),
                ..UsageFilter::default()
            },
            UsageFilter {
                from: at(-5000),
                to: at(-4000),
                billing: Some(Billing::Unknown),
                ..UsageFilter::default()
            },
        ];
        rollup_matches_raw!(store, filters);
        let total = store
            .usage_summary(&filters[0], UsageGroup::Total)
            .await
            .unwrap();
        assert_eq!(total.len(), 1);
        assert_eq!(total[0].requests, 0);
    }
);

/// The migration's backfill computes the cells the store's rebuild computes, and the reads
/// through them equal the raw reads. The database is migrated to just before the rollup,
/// seeded with raw rows, then migrated the rest of the way.
mod backfill {
    use super::*;
    use common::bench::{Seeder, Sizes};

    const BEFORE_ROLLUP: i64 = 202612121544;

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

    async fn check(store: Arc<dyn Store>, raw: RawDb, now: OffsetDateTime) {
        let state = store
            .rollup_state(RollupDomain::Usage)
            .await
            .unwrap()
            .expect("the backfill stores a state");
        assert_eq!(state.version, 1);
        assert!(state.cursor.is_some());
        let backfilled = cells(&raw).await;
        assert!(!backfilled.is_empty());
        let filters = vec![
            UsageFilter::default(),
            UsageFilter {
                from: Some(now - Duration::days(7)),
                ..UsageFilter::default()
            },
            UsageFilter {
                from: Some(now - Duration::days(371) + Duration::minutes(17)),
                to: Some(now - Duration::days(3) + Duration::minutes(41)),
                billing: Some(Billing::Api),
                ..UsageFilter::default()
            },
        ];
        rollup_matches_raw!(store, filters, "backfilled");
        store
            .rebuild_rollup(RollupDomain::Usage, None, now)
            .await
            .unwrap();
        assert_eq!(cells(&raw).await, backfilled, "rebuild equals backfill");
        // The oldest cell is in the oldest record's hour.
        let first = raw
            .text("SELECT bucket FROM usage_rollup ORDER BY bucket LIMIT 1")
            .await;
        let oldest = raw
            .text("SELECT CAST(MIN(occurred_at) AS TEXT) FROM usage_records")
            .await;
        assert!(
            first.starts_with(&bucket_of(now - Duration::days(400))[..7]),
            "{first} vs {oldest}"
        );
    }

    async fn seed(raw: RawDb) -> OffsetDateTime {
        let token = axle::domain::TokenId::new();
        raw.execute_raw(&format!(
            "INSERT INTO tokens (id, label, hash, created_at)
             VALUES ('{token}', 'bench', 'hash-{token}', '2026-01-01T00:00:00.000000Z')"
        ))
        .await
        .unwrap();
        let s = Seeder::new(raw, token, Sizes::at(0.002)).await;
        s.base().await;
        s.tasks().await;
        s.usage().await;
        s.now
    }

    #[tokio::test]
    async fn sqlite() {
        let dir = MigrationsUpTo::new("sqlite", BEFORE_ROLLUP);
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
        let now = seed(raw.clone()).await;
        let store: Arc<dyn Store> = Arc::new(
            axle::store::sqlite::SqliteStore::from_pool(pool.clone())
                .await
                .unwrap(),
        );
        check(store, raw.clone(), now).await;
        raw.close().await;
    }

    #[cfg(feature = "pg-tests")]
    #[tokio::test]
    async fn postgres() {
        let schema = common::pg_bare_schema().await;
        let dir = MigrationsUpTo::new("postgres", BEFORE_ROLLUP);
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
                // The seeder's rows default to the bound scope.
                sqlx::query(
                    "SELECT set_config('axl.scope_id',
                        (SELECT id::text FROM scopes WHERE name = 'default'), false)",
                )
                .execute(&pool)
                .await
                .unwrap();
                let raw = RawDb::Postgres(pool.clone());
                let now = seed(raw.clone()).await;
                let store: Arc<dyn Store> = Arc::new(
                    axle::store::postgres::PostgresStore::from_pool(pool.clone())
                        .await
                        .unwrap(),
                );
                check(store, raw.clone(), now).await;
                pool.close().await;
            }
        })
        .await;
        drop(dir);
        schema.drop().await;
        common::resume(outcome);
    }
}
