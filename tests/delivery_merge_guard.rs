//! The auto-merge follow-up guard (`service::delivery::merge_guard`): over the threshold it
//! pauses auto-merge and notes it once, under it or on too few merges it does nothing, and
//! after the owner resumes it waits for a new follow-up before pausing again.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::delivery::followups::{RevertMarks, revert_marks};
use axle::domain::{Importance, ProjectDelivery, ProjectId, SessionId};
use axle::service::delivery::DeliveryService;
use axle::service::delivery::merge_guard::STATE_KEY;
use axle::service::identity::{IdentityInput, IdentityService};
use axle::settings::{Effective, SettingScope};
use axle::store::{AttentionThresholds, DeliveryMergeWrite, Store};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime, macros::datetime};

const T0: OffsetDateTime = datetime!(2026-12-01 12:00 UTC);
const REPO: &str = "o/r";

/// Records a merge; a `fix: N` names #N in its description, so it is a linked fix-forward.
async fn record(store: &dyn Store, number: i64, at: OffsetDateTime, title: &str, file: &str) {
    let body = title.strip_prefix("fix: ").map(|n| format!("Fixes #{n}"));
    let revert: RevertMarks = revert_marks(title, body.as_deref(), REPO);
    let files = vec![file.to_string()];
    let sha = format!("{number:0>8}deadbeef");
    store
        .record_delivery_merge(&DeliveryMergeWrite {
            repo: REPO,
            number,
            title,
            merge_sha: Some(&sha),
            merged_at: at,
            merged_by: None,
            is_release: false,
            revert: &revert,
            body_read: body.is_some(),
            files: &files,
            hunks: None,
            base_hunks: None,
            observed_at: None,
            additions: None,
            deletions: None,
            opened_at: None,
        })
        .await
        .unwrap();
}

/// A fix whose files overlap but whose body has no task or PR link.
async fn record_file_only_fix(store: &dyn Store, number: i64, target: i64, at: OffsetDateTime) {
    let title = format!("fix: {target}");
    let revert: RevertMarks = revert_marks(&title, None, REPO);
    let files = vec![format!("f{target}.rs")];
    let sha = format!("{number:0>8}deadbeef");
    store
        .record_delivery_merge(&DeliveryMergeWrite {
            repo: REPO,
            number,
            title: &title,
            merge_sha: Some(&sha),
            merged_at: at,
            merged_by: None,
            is_release: false,
            revert: &revert,
            body_read: false,
            files: &files,
            hunks: None,
            base_hunks: None,
            observed_at: None,
            additions: None,
            deletions: None,
            opened_at: None,
        })
        .await
        .unwrap();
}

async fn record_revert(store: &dyn Store, number: i64, target: i64, at: OffsetDateTime) {
    let title = format!("Revert \"feat: {target}\"");
    let body = format!("Reverts {REPO}#{target}");
    let revert: RevertMarks = revert_marks(&title, Some(&body), REPO);
    let files = vec![format!("f{target}.rs")];
    let sha = format!("{number:0>8}deadbeef");
    store
        .record_delivery_merge(&DeliveryMergeWrite {
            repo: REPO,
            number,
            title: &title,
            merge_sha: Some(&sha),
            merged_at: at,
            merged_by: None,
            is_release: false,
            revert: &revert,
            body_read: true,
            files: &files,
            hunks: None,
            base_hunks: None,
            observed_at: None,
            additions: None,
            deletions: None,
            opened_at: None,
        })
        .await
        .unwrap();
}

/// A project on `o/r` with auto-merge on and `guard`, and 20 merges in the last 30 days of
/// which 5 were fixed forward (250 per 1,000).
async fn setup(store: &Arc<dyn Store>, guard: &[(&str, Value)]) -> (DeliveryService, ProjectId) {
    let clock = Arc::new(TestClock::new(T0));
    let owner = IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some(format!("github.com/{REPO}")),
            host: "mac".into(),
            harness: "codex".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.unwrap();
    let mut d = ProjectDelivery::defaults(&project, T0);
    d.repo = Some(REPO.into());
    store.set_project_delivery(&d, None, None).await.unwrap();
    let scope = SettingScope::Project(project.id);
    for (key, value) in [("delivery.auto_merge", json!("on"))].iter().chain(
        guard
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect::<Vec<_>>()
            .iter(),
    ) {
        store
            .put_setting(scope, key, Some(value), "human", T0)
            .await
            .unwrap();
    }
    for n in 1..=15 {
        let at = T0 - Duration::days(20) + Duration::hours(n);
        record(&**store, n, at, &format!("feat: {n}"), &format!("f{n}.rs")).await;
    }
    for n in 1..=5 {
        let at = T0 - Duration::days(18) + Duration::hours(n);
        record(
            &**store,
            100 + n,
            at,
            &format!("fix: {n}"),
            &format!("f{n}.rs"),
        )
        .await;
    }
    (DeliveryService::new(store.clone(), clock), project.id)
}

async fn paused(store: &dyn Store) -> bool {
    let user = store.list_settings(SettingScope::User).await.unwrap();
    Effective::resolve(&user, None).auto_merge_paused()
}

async fn notes(store: &dyn Store) -> Vec<String> {
    store
        .human_attention(100, &AttentionThresholds::all(Importance::High))
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| m.subject)
        .collect()
}

store_matrix!(over_threshold_pauses_and_notes_once, |store: Arc<
    dyn Store,
>| async move {
    let (delivery, project) = setup(&store, &[("delivery.auto_merge_guard", json!("pause"))]).await;
    assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
    assert!(paused(&*store).await);
    let n = notes(&*store).await;
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].starts_with("Auto-merge paused: follow-up rate 250"),
        "{n:?}"
    );
    // The next pass on the same data acts on nothing.
    assert!(delivery.auto_merge_guard().await.unwrap().is_empty());
    assert_eq!(notes(&*store).await.len(), 1);
});

store_matrix!(the_guard_pauses_with_auto_merge_locked, |store: Arc<
    dyn Store,
>| async move {
    // The project's own rows turn auto-merge and the guard off; the workspace locks both on.
    let (delivery, project) = setup(&store, &[("delivery.auto_merge_guard", json!("off"))]).await;
    store
        .put_setting(
            SettingScope::Project(project),
            "delivery.auto_merge",
            Some(&json!("off")),
            "human",
            T0,
        )
        .await
        .unwrap();
    let file = "version = 1\nlock = [\"delivery.auto_merge\", \"delivery.auto_merge_guard\"]\n\
                [settings]\ndelivery.auto_merge = \"on\"\ndelivery.auto_merge_guard = \"pause\"\n";
    let applied = axle::service::config_files::apply(
        &*store,
        T0,
        &axle::service::config_files::FetchedFile {
            project: None,
            commit: "c1",
            blob_sha: "c1",
            text: file,
            trusted: true,
            fence: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        applied,
        axle::service::config_files::Applied::Applied { pending: 0 }
    );
    assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
    assert!(paused(&*store).await);
});

store_matrix!(guard_counts_only_linked_fixes_and_reverts, |store: Arc<
    dyn Store,
>| async move {
    let (delivery, project) = setup(
        &store,
        &[
            ("delivery.auto_merge_guard", json!("warn")),
            ("delivery.auto_merge_guard_rate", json!(270)),
        ],
    )
    .await;
    // Five linked fixes from `setup` count. This unlinked file-only match does not.
    record_file_only_fix(
        &*store,
        201,
        6,
        T0 - Duration::days(19) + Duration::hours(6),
    )
    .await;
    // A revert counts alongside the five linked fixes.
    record_revert(
        &*store,
        202,
        6,
        T0 - Duration::days(19) + Duration::hours(7),
    )
    .await;
    assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
    let n = notes(&*store).await;
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].contains("follow-up rate 273 per 1,000 merges"),
        "{n:?}"
    );
});

store_matrix!(
    warn_notes_without_pausing,
    |store: Arc<dyn Store>| async move {
        // The default mode.
        let (delivery, project) = setup(&store, &[]).await;
        assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
        assert!(!paused(&*store).await);
        let n = notes(&*store).await;
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(n[0].starts_with("Auto-merge guard: "), "{n:?}");
    }
);

store_matrix!(
    under_threshold_does_nothing,
    |store: Arc<dyn Store>| async move {
        let (delivery, _) = setup(
            &store,
            &[
                ("delivery.auto_merge_guard", json!("pause")),
                ("delivery.auto_merge_guard_rate", json!(250)),
            ],
        )
        .await;
        assert!(delivery.auto_merge_guard().await.unwrap().is_empty());
        assert!(!paused(&*store).await);
        assert!(notes(&*store).await.is_empty());
    }
);

store_matrix!(
    too_few_merges_does_nothing,
    |store: Arc<dyn Store>| async move {
        let (delivery, _) = setup(
            &store,
            &[
                ("delivery.auto_merge_guard", json!("pause")),
                ("delivery.auto_merge_guard_min_merges", json!(21)),
            ],
        )
        .await;
        assert!(delivery.auto_merge_guard().await.unwrap().is_empty());
        assert!(!paused(&*store).await);
        assert!(notes(&*store).await.is_empty());
    }
);

store_matrix!(owner_resume_waits_for_a_new_followup, |store: Arc<
    dyn Store,
>| async move {
    let (delivery, project) = setup(&store, &[("delivery.auto_merge_guard", json!("pause"))]).await;
    assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
    // The owner resumes: the same window does not pause it again.
    store
        .put_setting(
            SettingScope::User,
            "delivery.auto_merge_paused",
            Some(&json!(false)),
            "human",
            T0,
        )
        .await
        .unwrap();
    assert!(delivery.auto_merge_guard().await.unwrap().is_empty());
    assert!(!paused(&*store).await);
    // A plain merge (rate down, still over) is no reason either.
    record(&*store, 16, T0 - Duration::days(10), "feat: 16", "f16.rs").await;
    assert!(delivery.auto_merge_guard().await.unwrap().is_empty());
    assert!(!paused(&*store).await);
    // A new follow-up is.
    record(&*store, 116, T0 - Duration::days(9), "fix: 16", "f16.rs").await;
    assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
    assert!(paused(&*store).await);
    assert_eq!(notes(&*store).await.len(), 2);
});

store_matrix!(a_warned_project_pauses_once_set_to_pause, |store: Arc<
    dyn Store,
>| async move {
    let (delivery, project) = setup(&store, &[]).await;
    assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
    assert!(!paused(&*store).await);
    store
        .put_setting(
            SettingScope::Project(project),
            "delivery.auto_merge_guard",
            Some(&json!("pause")),
            "human",
            T0,
        )
        .await
        .unwrap();
    assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
    assert!(paused(&*store).await);
    assert_eq!(notes(&*store).await.len(), 2);
    assert!(delivery.auto_merge_guard().await.unwrap().is_empty());
});

store_matrix!(
    switching_the_guard_off_forgets_what_it_acted_on,
    |store: Arc<dyn Store>| async move {
        let (delivery, project) = setup(&store, &[]).await;
        assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
        let scope = SettingScope::Project(project);
        let guard = |mode: &'static str| {
            let store = store.clone();
            async move {
                store
                    .put_setting(
                        scope,
                        "delivery.auto_merge_guard",
                        Some(&json!(mode)),
                        "human",
                        T0,
                    )
                    .await
                    .unwrap();
            }
        };
        guard("off").await;
        assert!(delivery.auto_merge_guard().await.unwrap().is_empty());
        let rows = store.list_settings(scope).await.unwrap();
        assert!(!rows.iter().any(|r| r.key == STATE_KEY), "{rows:?}");
        // Back on, the same window is a fresh rise: it warns again.
        guard("warn").await;
        assert_eq!(delivery.auto_merge_guard().await.unwrap(), vec![project]);
        assert_eq!(notes(&*store).await.len(), 2);
    }
);
