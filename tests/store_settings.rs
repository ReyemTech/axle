//! Settings in both stores: set, reset, the append-only change log, and a project fold
//! carrying the folded project's overrides to the survivor.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{Adoption, ProjectId, SessionId};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::settings;
use axle::settings::{SettingError, SettingScope, Source};
use axle::store::{Store, StoreError};
use serde_json::json;
use time::Duration;
use time::macros::datetime;

const FOLDER: &str = "0123456789abcdef";
const LOCAL: &str = "local/mac/axl-saas";
const GIT: &str = "github.com/acme/axle-saas";

async fn project(
    store: &dyn Store,
    clock: &TestClock,
    key: &str,
    folder: Option<&str>,
) -> ProjectId {
    let token = common::token(store).await;
    IdentityService::resolve(
        store,
        clock,
        IdentityInput {
            project_key: Some(key.into()),
            folder: folder.map(str::to_string),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token,
        },
    )
    .await
    .unwrap()
    .project
    .unwrap()
    .id
}

store_matrix!(set_reset_and_history, |store: Arc<dyn Store>| async move {
    let t0 = datetime!(2026-11-28 9:00 UTC);
    let user = SettingScope::User;
    let cap = json!(20);
    assert!(
        store
            .put_setting(user, "ui.board_column_cap", Some(&cap), "human", t0)
            .await
            .unwrap()
    );
    // The same value again writes nothing.
    assert!(
        !store
            .put_setting(user, "ui.board_column_cap", Some(&cap), "human", t0)
            .await
            .unwrap()
    );
    let t1 = t0 + Duration::minutes(5);
    assert!(
        store
            .put_setting(user, "ui.board_column_cap", Some(&json!(8)), "human", t1)
            .await
            .unwrap()
    );
    let rows = store.list_settings(user).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, "ui.board_column_cap");
    assert_eq!(rows[0].value, json!(8));
    assert_eq!(rows[0].updated_at, t1);
    assert_eq!(rows[0].updated_by, "human");
    // Structured values come back equal, whatever the backend's JSON layout.
    let view = json!({"page": "inbox", "layout": "compact", "project": "all"});
    store
        .put_setting(user, "ui.default_view", Some(&view), "human", t1)
        .await
        .unwrap();
    let rows = store.list_settings(user).await.unwrap();
    assert_eq!(rows[1].key, "ui.default_view");
    assert_eq!(rows[1].value, view);
    // Reset: the row goes, the log keeps it; resetting again is a no-op.
    let t2 = t1 + Duration::minutes(5);
    assert!(
        store
            .put_setting(user, "ui.board_column_cap", None, "human", t2)
            .await
            .unwrap()
    );
    assert!(
        !store
            .put_setting(user, "ui.board_column_cap", None, "human", t2)
            .await
            .unwrap()
    );
    let rows = store.list_settings(user).await.unwrap();
    assert_eq!(rows.len(), 1);
    let events = store.setting_events(user, 10).await.unwrap();
    let summary: Vec<_> = events
        .iter()
        .map(|e| (e.key.as_str(), e.value.clone(), e.previous.clone()))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("ui.board_column_cap", None, Some(json!(8))),
            ("ui.default_view", Some(view.clone()), None),
            ("ui.board_column_cap", Some(json!(8)), Some(json!(20))),
            ("ui.board_column_cap", Some(json!(20)), None),
        ]
    );
    assert!(events.windows(2).all(|w| w[0].seq > w[1].seq));
    assert_eq!(events[0].at, t2);
    assert_eq!(events[0].scope, user);
    assert_eq!(store.setting_events(user, 1).await.unwrap().len(), 1);
});

store_matrix!(
    project_overrides_resolve_over_user_defaults,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-28 9:00 UTC));
        let p = project(&*store, &clock, GIT, None).await;
        let other = project(&*store, &clock, "github.com/acme/other", None).await;
        let now = clock.now();
        settings::set(
            &*store,
            now,
            SettingScope::User,
            "ui.board_column_cap",
            &json!(20),
        )
        .await
        .unwrap();
        settings::set(
            &*store,
            now,
            SettingScope::User,
            "review.max_rounds",
            &json!(7),
        )
        .await
        .unwrap();
        settings::set(
            &*store,
            now,
            SettingScope::Project(p),
            "ui.board_column_cap",
            &json!(6),
        )
        .await
        .unwrap();
        let e = settings::effective(&*store, Some(p)).await.unwrap();
        assert_eq!(e.board_column_cap(), 6);
        assert_eq!(
            e.get("ui.board_column_cap").unwrap().source,
            Source::Project
        );
        assert_eq!(e.get("review.max_rounds").unwrap().source, Source::User);
        assert_eq!(e.get("ui.theme").unwrap().source, Source::Default);
        let e = settings::effective(&*store, Some(other)).await.unwrap();
        assert_eq!(e.board_column_cap(), 20);
        assert_eq!(
            settings::effective(&*store, None)
                .await
                .unwrap()
                .board_column_cap(),
            20
        );
        // The registry refuses unknown keys, bad values and per-project theme.
        assert!(matches!(
            settings::set(&*store, now, SettingScope::User, "ui.nope", &json!(1)).await,
            Err(settings::SettingsError::Invalid(SettingError::UnknownKey(
                _
            )))
        ));
        assert!(matches!(
            settings::set(
                &*store,
                now,
                SettingScope::User,
                "ui.board_column_cap",
                &json!(99)
            )
            .await,
            Err(settings::SettingsError::Invalid(
                SettingError::Invalid { .. }
            ))
        ));
        assert!(matches!(
            settings::set(
                &*store,
                now,
                SettingScope::Project(p),
                "ui.theme",
                &json!("dark")
            )
            .await,
            Err(settings::SettingsError::Invalid(SettingError::UserOnly(_)))
        ));
        assert!(matches!(
            store
                .put_setting(
                    SettingScope::Project(ProjectId::new()),
                    "ui.board_column_cap",
                    Some(&json!(5)),
                    "human",
                    now
                )
                .await,
            Err(StoreError::NotFound(_))
        ));
        // Reset: the project inherits again.
        assert!(
            settings::reset(
                &*store,
                now,
                SettingScope::Project(p),
                "ui.board_column_cap"
            )
            .await
            .unwrap()
        );
        let e = settings::effective(&*store, Some(p)).await.unwrap();
        assert_eq!(e.board_column_cap(), 20);
        assert_eq!(e.get("ui.board_column_cap").unwrap().source, Source::User);
    }
);

store_matrix!(
    a_fold_carries_overrides_and_the_survivor_wins,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-28 9:00 UTC));
        let local = project(&*store, &clock, LOCAL, Some(FOLDER)).await;
        let target = project(&*store, &clock, GIT, None).await;
        let now = clock.now();
        let set = |scope, key: &'static str, v| {
            let store = store.clone();
            async move {
                settings::set(&*store, now, scope, key, &v).await.unwrap();
            }
        };
        set(
            SettingScope::Project(local),
            "ui.board_column_cap",
            json!(6),
        )
        .await;
        set(SettingScope::Project(local), "review.max_rounds", json!(2)).await;
        set(
            SettingScope::Project(target),
            "ui.board_column_cap",
            json!(30),
        )
        .await;
        // The folder gains the remote; adopting it folds the local project into the target.
        project(&*store, &clock, GIT, Some(FOLDER)).await;
        let out = IdentityService::adopt(&*store, &clock, local)
            .await
            .unwrap();
        assert!(matches!(out, Adoption::Merged(_)), "{out:?}");

        let rows = store
            .list_settings(SettingScope::Project(target))
            .await
            .unwrap();
        let got: Vec<_> = rows
            .iter()
            .map(|r| (r.key.as_str(), r.value.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("review.max_rounds", json!(2)),
                ("ui.board_column_cap", json!(30)),
            ]
        );
        // The folded id reads and writes the survivor's settings.
        assert_eq!(
            store
                .list_settings(SettingScope::Project(local))
                .await
                .unwrap(),
            rows
        );
        set(SettingScope::Project(local), "done.auto_ack_days", json!(3)).await;
        let e = settings::effective(&*store, Some(target)).await.unwrap();
        assert_eq!(e.get("done.auto_ack_days").unwrap().value, json!(3));
        // The fold is in the change log: carried onto the survivor (by `merge`).
        let events = store
            .setting_events(SettingScope::Project(target), 10)
            .await
            .unwrap();
        assert!(
            events.iter().any(|e| e.by == "merge"
                && e.key == "review.max_rounds"
                && e.value == Some(json!(2)))
        );
        assert!(
            !events
                .iter()
                .any(|e| e.by == "merge" && e.key == "ui.board_column_cap")
        );
    }
);

store_matrix!(
    all_settings_lists_every_scope,
    |store: Arc<dyn Store>| async move {
        let clock = TestClock::new(datetime!(2026-11-28 9:00 UTC));
        assert!(store.all_settings().await.unwrap().is_empty());
        let a = project(&*store, &clock, "github.com/acme/a", None).await;
        let b = project(&*store, &clock, "github.com/acme/b", None).await;
        let now = clock.now();
        for (scope, key, value) in [
            (SettingScope::User, "done.auto_ack_days", json!(3)),
            (SettingScope::Project(a), "done.auto_ack_days", json!(0)),
            (
                SettingScope::Project(a),
                "needs_you.min_importance",
                json!("urgent"),
            ),
            (
                SettingScope::Project(b),
                "work.quiet_hours",
                json!({"ranges": [], "human_mail_only": true}),
            ),
        ] {
            store
                .put_setting(scope, key, Some(&value), "human", now)
                .await
                .unwrap();
        }
        let all = store.all_settings().await.unwrap();
        let mut got: Vec<(String, String, serde_json::Value)> = all
            .iter()
            .map(|(s, r)| (s.db_key(), r.key.clone(), r.value.clone()))
            .collect();
        got.sort_by(|x, y| (&x.0, &x.1).cmp(&(&y.0, &y.1)));
        let mut want = vec![
            (
                "user".to_string(),
                "done.auto_ack_days".to_string(),
                json!(3),
            ),
            (a.to_string(), "done.auto_ack_days".to_string(), json!(0)),
            (
                a.to_string(),
                "needs_you.min_importance".to_string(),
                json!("urgent"),
            ),
            (
                b.to_string(),
                "work.quiet_hours".to_string(),
                json!({"ranges": [], "human_mail_only": true}),
            ),
        ];
        want.sort_by(|x, y| (&x.0, &x.1).cmp(&(&y.0, &y.1)));
        assert_eq!(got, want);
        assert!(
            all.iter()
                .all(|(_, r)| r.updated_by == "human" && r.updated_at == now)
        );

        // Resolved for every project at once: a project goes by its own rows over the owner's.
        let every = settings::all_effective(&*store).await.unwrap();
        assert_eq!(every.get(None).auto_ack_days(), Some(3));
        assert_eq!(every.get(Some(a)).auto_ack_days(), None);
        assert_eq!(every.get(Some(b)).auto_ack_days(), Some(3));
        assert_eq!(
            every.get(Some(a)).needs_you_min_importance(),
            axle::domain::Importance::Urgent
        );
        assert_eq!(every.done_cutoff(Some(b), now), now - Duration::days(3));
        assert_eq!(
            every.done_cutoff(Some(a), now),
            time::OffsetDateTime::UNIX_EPOCH
        );
    }
);

/// The migrations before step 2's, copied into a fresh directory.
fn migrations_before_step2(backend: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("axle-mig-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations")
        .join(backend);
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let version: i64 = name.split_once('_').unwrap().0.parse().unwrap();
        if version < 202611281200 {
            std::fs::copy(entry.path(), dir.join(&name)).unwrap();
        }
    }
    dir
}

/// Four projects before the migration: `on` (auto-start on), `off` (a row with it off),
/// `folded` (on, but merged into `on`), `kept` (off in its row, but already set on in
/// `settings`), and `none` (no row).
struct Before {
    on: uuid::Uuid,
    off: uuid::Uuid,
    folded: uuid::Uuid,
    kept: uuid::Uuid,
    none: uuid::Uuid,
}

impl Before {
    fn new() -> Self {
        Self {
            on: uuid::Uuid::now_v7(),
            off: uuid::Uuid::now_v7(),
            folded: uuid::Uuid::now_v7(),
            kept: uuid::Uuid::now_v7(),
            none: uuid::Uuid::now_v7(),
        }
    }

    /// What every store must read once the migration ran.
    async fn check(&self, store: &dyn Store) {
        const KEY: &str = "work.auto_start_peer_requests";
        let rows = |p: uuid::Uuid| async move {
            store
                .list_settings(SettingScope::Project(p.into()))
                .await
                .unwrap()
                .into_iter()
                .filter(|r| r.key == KEY)
                .map(|r| (r.value, r.updated_by))
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(self.on).await, [(json!(true), "migration".into())]);
        assert_eq!(rows(self.off).await, [(json!(false), "migration".into())]);
        assert_eq!(rows(self.kept).await, [(json!(true), "human".into())]);
        assert!(rows(self.none).await.is_empty());
        // The folded project's row was never in effect: nothing is stored under its id, and
        // it reads its survivor's value.
        assert!(
            store
                .all_settings()
                .await
                .unwrap()
                .iter()
                .all(|(s, _)| s.db_key() != self.folded.to_string())
        );
        assert_eq!(rows(self.folded).await, [(json!(true), "migration".into())]);
        let e = settings::effective(store, Some(self.on.into()))
            .await
            .unwrap();
        assert!(e.auto_start_peer_requests());
        assert_eq!(e.get(KEY).unwrap().source, Source::Project);
        // Each copy is in the change log.
        let events = store
            .setting_events(SettingScope::Project(self.on.into()), 10)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            (
                events[0].key.as_str(),
                events[0].value.clone(),
                events[0].previous.clone(),
                events[0].by.as_str(),
                events[0].at
            ),
            (
                KEY,
                Some(json!(true)),
                None,
                "migration",
                datetime!(2026-11-20 8:00 UTC)
            )
        );
        assert!(
            store
                .setting_events(SettingScope::Project(self.kept.into()), 10)
                .await
                .unwrap()
                .iter()
                .all(|e| e.by != "migration")
        );
        // The wake settings still read, without the column.
        let wake = store.wake_settings(self.on.into()).await.unwrap();
        assert!(wake.headless_enabled);
    }
}

#[tokio::test]
async fn auto_start_moves_into_settings_sqlite() {
    use axle::store::sqlite::SqliteStore;
    use sqlx::sqlite::SqlitePoolOptions;

    let path = std::env::temp_dir().join(format!("axle-test-{}.db", uuid::Uuid::now_v7()));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}?mode=rwc", path.display()))
        .await
        .unwrap();
    let dir = migrations_before_step2("sqlite");
    sqlx::migrate::Migrator::new(dir.as_path())
        .await
        .unwrap()
        .run(&pool)
        .await
        .unwrap();

    let b = Before::new();
    for (id, key) in [
        (b.on, "on"),
        (b.off, "off"),
        (b.folded, "folded"),
        (b.kept, "kept"),
        (b.none, "none"),
    ] {
        sqlx::query(
            "INSERT INTO projects (id, key, display_name, created_at)
             VALUES (?, ?, ?, '2026-11-01T00:00:00.000000Z')",
        )
        .bind(id.to_string())
        .bind(key)
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE projects SET merged_into = ? WHERE id = ?")
        .bind(b.on.to_string())
        .bind(b.folded.to_string())
        .execute(&pool)
        .await
        .unwrap();
    for (id, on, headless) in [
        (b.on, 1, 1),
        (b.off, 0, 0),
        (b.folded, 1, 0),
        (b.kept, 0, 0),
    ] {
        sqlx::query(
            "INSERT INTO project_wake_settings (project_id, auto_start, headless_enabled,
                                                updated_at)
             VALUES (?, ?, ?, '2026-11-20T08:00:00.000000Z')",
        )
        .bind(id.to_string())
        .bind(on)
        .bind(headless)
        .execute(&pool)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO settings (scope, key, value, updated_at, updated_by)
         VALUES (?, 'work.auto_start_peer_requests', 'true', '2026-11-28T09:00:00.000000Z',
                 'human')",
    )
    .bind(b.kept.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let store = SqliteStore::from_pool(pool).await.unwrap();
    b.check(&store).await;

    drop(store);
    let _ = std::fs::remove_dir_all(dir);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

#[cfg(feature = "pg-tests")]
#[tokio::test]
async fn auto_start_moves_into_settings_postgres() {
    use axle::store::postgres::PostgresStore;

    let schema = common::pg_bare_schema().await;
    let pool = schema.pool().await;
    let dir = migrations_before_step2("postgres");
    let outcome = common::catch_body({
        let pool = pool.clone();
        let dir = dir.clone();
        async move {
            sqlx::migrate::Migrator::new(dir.as_path())
                .await
                .unwrap()
                .run(&pool)
                .await
                .unwrap();
            let b = Before::new();
            for (id, key) in [
                (b.on, "on"),
                (b.off, "off"),
                (b.folded, "folded"),
                (b.kept, "kept"),
                (b.none, "none"),
            ] {
                sqlx::query(
                    "INSERT INTO projects (id, key, display_name, created_at)
                     VALUES ($1, $2, $2, '2026-11-01T00:00:00Z')",
                )
                .bind(id)
                .bind(key)
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::query("UPDATE projects SET merged_into = $1 WHERE id = $2")
                .bind(b.on)
                .bind(b.folded)
                .execute(&pool)
                .await
                .unwrap();
            for (id, on, headless) in [
                (b.on, true, true),
                (b.off, false, false),
                (b.folded, true, false),
                (b.kept, false, false),
            ] {
                sqlx::query(
                    "INSERT INTO project_wake_settings (project_id, auto_start,
                                                        headless_enabled, updated_at)
                     VALUES ($1, $2, $3, '2026-11-20T08:00:00Z')",
                )
                .bind(id)
                .bind(on)
                .bind(headless)
                .execute(&pool)
                .await
                .unwrap();
            }
            sqlx::query(
                "INSERT INTO settings (scope, key, value, updated_at, updated_by)
                 VALUES ($1, 'work.auto_start_peer_requests', 'true'::jsonb,
                         '2026-11-28T09:00:00Z', 'human')",
            )
            .bind(b.kept.to_string())
            .execute(&pool)
            .await
            .unwrap();

            let store = PostgresStore::from_pool(pool).await.unwrap();
            b.check(&store).await;
        }
    })
    .await;
    pool.close().await;
    let _ = std::fs::remove_dir_all(dir);
    schema.drop().await;
    common::resume(outcome);
}

// `delivery.github_budget_percent` read from the store per credential: the workspace value,
// a project's override, and the lowest among projects one credential serves.
store_matrix!(
    github_budget_percent_resolves_per_credential,
    |store: Arc<dyn Store>| async move {
        use axle::delivery::engine::budget::{BudgetPercents, PercentSource};
        let t0 = datetime!(2026-11-28 9:00 UTC);
        let clock = TestClock::new(t0);
        let key = "delivery.github_budget_percent";
        let mut ids = Vec::new();
        for repo in ["acme/web", "acme/api"] {
            let id = project(&*store, &clock, &format!("github.com/{repo}"), None).await;
            let p = store
                .list_projects()
                .await
                .unwrap()
                .into_iter()
                .find(|p| p.id == id)
                .unwrap();
            let mut d = axle::domain::ProjectDelivery::defaults(&p, t0);
            d.stages = vec![axle::domain::DeliveryStage::InPr];
            d.github_enabled = true;
            store.set_project_delivery(&d, None, None).await.unwrap();
            ids.push(id);
        }
        let shared = ["acme/web", "acme/api"];
        let p = BudgetPercents::load(&*store, t0).await.unwrap();
        assert_eq!(p.for_repos(shared).percent, 60);
        assert_eq!(p.for_repos(shared).source, PercentSource::Default);
        settings::set(&*store, t0, SettingScope::User, key, &json!(45))
            .await
            .unwrap();
        let p = BudgetPercents::load(&*store, t0).await.unwrap();
        assert_eq!(p.for_repos(shared).percent, 45);
        assert_eq!(p.for_repos(shared).source, PercentSource::Workspace);
        settings::set(&*store, t0, SettingScope::Project(ids[0]), key, &json!(80))
            .await
            .unwrap();
        settings::set(&*store, t0, SettingScope::Project(ids[1]), key, &json!(15))
            .await
            .unwrap();
        let p = BudgetPercents::load(&*store, t0).await.unwrap();
        let low = p.for_repos(shared);
        assert_eq!(low.percent, 15, "the lowest of 80 and 15");
        assert_eq!(
            low.source,
            PercentSource::Project {
                id: ids[1],
                repo: "acme/api".into()
            }
        );
        assert_eq!(p.for_repos(["acme/web"]).percent, 80);
        for bad in [json!(0), json!(101)] {
            assert!(matches!(
                settings::set(&*store, t0, SettingScope::User, key, &bad).await,
                Err(settings::SettingsError::Invalid(
                    SettingError::Invalid { .. }
                ))
            ));
        }
    }
);

// A project no App installation sees any more is not read, so its low override does not
// hold back the credential's other repositories.
store_matrix!(
    github_budget_percent_skips_projects_no_longer_visible,
    |store: Arc<dyn Store>| async move {
        use axle::delivery::engine::budget::BudgetPercents;
        use axle::store::{ForgeRepoSeen, ForgeRepoSync};
        let t0 = datetime!(2026-11-28 9:00 UTC);
        let seen = |name: &str, id: i64| ForgeRepoSeen {
            key: format!("github.com/acme/{name}"),
            display_name: name.into(),
            repo_id: id,
            full_name: format!("acme/{name}"),
            archived: false,
        };
        let sync = |repos: Vec<ForgeRepoSeen>, at| {
            let store = store.clone();
            async move {
                store
                    .sync_forge_repos(ForgeRepoSync {
                        forge: "github",
                        host: "github.com",
                        account_external_id: "7",
                        repos: &repos,
                        complete: true,
                        run_started: at,
                        now: at,
                    })
                    .await
                    .unwrap();
            }
        };
        sync(vec![seen("web", 1), seen("api", 2)], t0).await;
        let key = "delivery.github_budget_percent";
        for (name, percent) in [("web", 50), ("api", 10)] {
            let p = store
                .get_project_by_key(&format!("github.com/acme/{name}"))
                .await
                .unwrap()
                .unwrap();
            let mut d = axle::domain::ProjectDelivery::defaults(&p, t0);
            d.stages = vec![axle::domain::DeliveryStage::InPr];
            d.github_enabled = true;
            store.set_project_delivery(&d, None, None).await.unwrap();
            settings::set(
                &*store,
                t0,
                SettingScope::Project(p.id),
                key,
                &json!(percent),
            )
            .await
            .unwrap();
        }
        let shared = ["acme/web", "acme/api"];
        let p = BudgetPercents::load(&*store, t0).await.unwrap();
        assert_eq!(p.for_repos(shared).percent, 10, "both visible: api's 10");
        // The installation stops listing api.
        sync(vec![seen("web", 1)], t0 + Duration::hours(1)).await;
        let p = BudgetPercents::load(&*store, t0).await.unwrap();
        assert_eq!(p.for_repos(shared).percent, 50, "api no longer counts");
        // Nor at the workspace value, when that is lower than web's own.
        settings::set(&*store, t0, SettingScope::User, key, &json!(5))
            .await
            .unwrap();
        let p = BudgetPercents::load(&*store, t0).await.unwrap();
        assert_eq!(p.for_repos(shared).percent, 50, "api is skipped, not 5");
    }
);

store_matrix!(put_setting_if_is_a_compare_and_swap, |store: Arc<
    dyn Store,
>| async move {
    let now = datetime!(2026-12-15 9:00 UTC);
    let key = "delivery.engine_rules";
    let a = json!({"acme.a": "engine"});
    let b = json!({"acme.b": "engine"});
    // Expecting it unset: written.
    let put = |expected: Option<serde_json::Value>, value: serde_json::Value| {
        let store = store.clone();
        async move {
            store
                .put_setting_if(
                    SettingScope::User,
                    key,
                    expected.as_ref(),
                    Some(&value),
                    "human",
                    now,
                )
                .await
                .unwrap()
        }
    };
    assert_eq!(put(None, a.clone()).await, Some(true));
    // A writer that read before that write loses, and writes nothing.
    assert_eq!(put(None, b.clone()).await, None);
    assert_eq!(
        put(Some(a.clone()), a.clone()).await,
        Some(false),
        "same value"
    );
    assert_eq!(put(Some(a.clone()), b.clone()).await, Some(true));
    let own = store.list_settings(SettingScope::User).await.unwrap();
    assert_eq!(own.iter().find(|r| r.key == key).unwrap().value, b);
    let history = store.setting_events(SettingScope::User, 10).await.unwrap();
    assert_eq!(
        history.len(),
        2,
        "each write is in the history, the refusals are not"
    );
});

store_matrix!(
    settings_pack_guard_miss_rolls_back_earlier_key,
    |store: Arc<dyn Store>| async move {
        use axle::service::config_files::{FetchedFile, apply};
        use axle::store::PackSetting;
        let clock = TestClock::new(datetime!(2026-12-21 9:00 UTC));
        let p = project(&*store, &clock, GIT, None).await;
        let scope = SettingScope::Project(p);
        let now = clock.now();
        let previous = json!(30);
        let mut changes = [
            PackSetting {
                key: "review.max_rounds",
                expected: None,
                from: &json!(5),
                source: Source::Default,
                commit: None,
                value: &json!(3),
            },
            PackSetting {
                key: "work.stall_minutes",
                expected: None,
                from: &previous,
                source: Source::Default,
                commit: None,
                value: &json!(15),
            },
        ];
        // A concurrent edit to the second key wins. Keep that edit and only its history.
        settings::set(&*store, now, scope, changes[1].key, &previous)
            .await
            .unwrap();
        let rows = store.list_settings(scope).await.unwrap();
        let events = store.setting_events(scope, 10).await.unwrap();
        assert!(
            !store
                .apply_settings_pack(p, &changes, "human", now)
                .await
                .unwrap()
        );
        assert_eq!(store.list_settings(scope).await.unwrap(), rows);
        assert_eq!(store.setting_events(scope, 10).await.unwrap(), events);

        // Even if both values still match, a newly locked second key rejects the bundle.
        changes[1].expected = Some(&previous);
        changes[1].source = Source::Project;
        apply(
            &*store,
            now,
            &FetchedFile {
                project: None,
                commit: "workspace",
                blob_sha: "workspace-blob",
                text: "version=1\nlock=['work.stall_minutes']\n",
                trusted: true,
                fence: None,
            },
        )
        .await
        .unwrap();
        assert!(
            !store
                .apply_settings_pack(p, &changes, "human", now)
                .await
                .unwrap()
        );
        assert_eq!(store.list_settings(scope).await.unwrap(), rows);
        assert_eq!(store.setting_events(scope, 10).await.unwrap(), events);
    }
);
