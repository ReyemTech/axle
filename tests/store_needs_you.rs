//! Needs you hides (`needs_you_hides`): snoozed and dismissed cards, on both backends.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{Actor, SessionId, TaskEvent, TaskEventKind, TaskId};
use axle::service::identity::{IdentityInput, IdentityService};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{NeedsYouHide, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-04 9:00 UTC);
const PROJECT: &str = "github.com/acme/platform-infra";

fn hide(key: &str, fp: &str, until: Option<OffsetDateTime>, at: OffsetDateTime) -> NeedsYouHide {
    NeedsYouHide {
        card_key: key.into(),
        fingerprint: fp.into(),
        until,
        created_at: at,
    }
}

async fn task(store: &Arc<dyn Store>) -> TaskId {
    let clock = Arc::new(TestClock::new(T0));
    IdentityService::resolve(
        &**store,
        &*clock,
        IdentityInput {
            project_key: Some(PROJECT.to_string()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
        },
    )
    .await
    .unwrap();
    let project = store.get_project_by_key(PROJECT).await.unwrap().unwrap().id;
    TaskService::new(
        store.clone(),
        clock,
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    )
    .create(
        Caller::Human,
        NewTask {
            project_id: project,
            title: "ship it".into(),
            body: "b".into(),
            ..NewTask::default()
        },
    )
    .await
    .unwrap()
    .id
}

fn event(task: TaskId, kind: TaskEventKind) -> TaskEvent {
    TaskEvent {
        id: uuid::Uuid::now_v7(),
        task_id: task,
        at: T0,
        actor: Actor::Human,
        kind,
        note: Some("Snoozed".into()),
        payload: Some(serde_json::json!({ "card": "plan:x" })),
    }
}

store_matrix!(set_list_and_replace, |store: Arc<dyn Store>| async move {
    assert!(store.needs_you_hides().await.unwrap().is_empty());
    let snooze = hide("reply:b", "f1", Some(T0 + Duration::hours(1)), T0);
    store.set_needs_you_hide(&snooze, None).await.unwrap();
    store
        .set_needs_you_hide(&hide("ci-failing:a", "f2", None, T0), None)
        .await
        .unwrap();
    assert_eq!(
        store.needs_you_hides().await.unwrap(),
        vec![hide("ci-failing:a", "f2", None, T0), snooze.clone()],
        "by key"
    );
    // A later hide of the same card replaces it: a dismissal after a snooze.
    let later = hide("reply:b", "f3", None, T0 + Duration::minutes(5));
    store.set_needs_you_hide(&later, None).await.unwrap();
    let got = store.needs_you_hides().await.unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[1], later);
    assert!(
        got[1].live_at(T0 + Duration::weeks(9)),
        "a dismissal does not end"
    );
    assert!(snooze.live_at(T0 + Duration::minutes(59)));
    assert!(
        !snooze.live_at(T0 + Duration::hours(1)),
        "a snooze ends at `until`"
    );
});

store_matrix!(
    clear_says_whether_one_was_there,
    |store: Arc<dyn Store>| async move {
        store
            .set_needs_you_hide(&hide("plan:a", "f", None, T0), None)
            .await
            .unwrap();
        assert!(store.clear_needs_you_hide("plan:a", None).await.unwrap());
        assert!(!store.clear_needs_you_hide("plan:a", None).await.unwrap());
        assert!(store.needs_you_hides().await.unwrap().is_empty());
    }
);

store_matrix!(
    prune_keeps_a_hide_set_meanwhile,
    |store: Arc<dyn Store>| async move {
        let old = hide("plan:a", "f", None, T0);
        let gone = hide("reply:b", "f", Some(T0 + Duration::hours(1)), T0);
        store.set_needs_you_hide(&old, None).await.unwrap();
        store.set_needs_you_hide(&gone, None).await.unwrap();
        let read = store.needs_you_hides().await.unwrap();
        // Between the read and the prune, the human hides `plan:a` again.
        let again = hide("plan:a", "g", None, T0 + Duration::minutes(1));
        store.set_needs_you_hide(&again, None).await.unwrap();
        assert_eq!(store.prune_needs_you_hides(&read).await.unwrap(), 1);
        assert_eq!(store.needs_you_hides().await.unwrap(), vec![again]);
        assert_eq!(store.prune_needs_you_hides(&[]).await.unwrap(), 0);
    }
);

store_matrix!(
    hide_and_unhide_record_history,
    |store: Arc<dyn Store>| async move {
        let t = task(&store).await;
        let before = store.task_events(t).await.unwrap().len();
        store
            .set_needs_you_hide(
                &hide(&format!("plan:{t}"), "f", None, T0),
                Some(&event(t, TaskEventKind::NeedsYouHidden)),
            )
            .await
            .unwrap();
        // Unhiding records only when there was a hide.
        for _ in 0..2 {
            store
                .clear_needs_you_hide(
                    &format!("plan:{t}"),
                    Some(&event(t, TaskEventKind::NeedsYouRestored)),
                )
                .await
                .unwrap();
        }
        let kinds: Vec<_> = store.task_events(t).await.unwrap()[before..]
            .iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                TaskEventKind::NeedsYouHidden,
                TaskEventKind::NeedsYouRestored
            ]
        );
    }
);

store_matrix!(task_titles_reads_many_in_one_call, |store: Arc<
    dyn Store,
>| async move {
    assert!(store.task_titles(&[]).await.unwrap().is_empty());
    let a = task(&store).await;
    let b = task(&store).await;
    let missing = TaskId::from(uuid::Uuid::now_v7());
    let mut got = store.task_titles(&[a, missing, b, a]).await.unwrap();
    got.sort();
    let mut want = vec![(a, "ship it".to_string()), (b, "ship it".to_string())];
    want.sort();
    assert_eq!(
        got, want,
        "each existing task once; an unknown id is skipped"
    );
    assert_eq!(
        store.task_titles(&[missing]).await.unwrap(),
        Vec::<(TaskId, String)>::new()
    );
});
