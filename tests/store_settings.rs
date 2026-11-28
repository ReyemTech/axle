//! Settings in both stores: set, reset, the append-only change log, and a project fold
//! carrying the folded project's overrides to the survivor.

#[macro_use]
mod common;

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
