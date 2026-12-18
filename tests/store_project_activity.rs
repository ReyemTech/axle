//! Per-project activity summaries used by the UI's recent-project scope switches.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{Actor, Address, Importance, PrLinkedBy, PrState};
use axle::service::messages::{MessageService, NewMessage};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{LinkPrRequest, NewTaskPr, PrSnapshot, Store};
use time::Duration;
use time::macros::datetime;

store_matrix!(
    activity_aggregates_and_orders_task_message_and_pr_timestamps,
    |store: Arc<dyn Store>| async move {
        let base = datetime!(2026-12-12 12:00 UTC);
        let clock = Arc::new(TestClock::new(base));
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let messages = MessageService::new(store.clone(), clock.clone());
        let alpha = store
            .upsert_project("github.com/acme/alpha", "alpha", base)
            .await
            .unwrap();
        let bravo = store
            .upsert_project("github.com/acme/bravo", "bravo", base)
            .await
            .unwrap();
        let charlie = store
            .upsert_project("github.com/acme/charlie", "charlie", base)
            .await
            .unwrap();
        let zulu = store
            .upsert_project("github.com/acme/zulu", "zulu", base)
            .await
            .unwrap();
        let _empty = store
            .upsert_project("github.com/acme/empty", "empty", base)
            .await
            .unwrap();

        clock.advance(Duration::seconds(1));
        let alpha_task = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: alpha.id,
                    title: "alpha work".into(),
                    body: "body".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let _zulu_task = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: zulu.id,
                    title: "zulu work".into(),
                    body: "body".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let charlie_task = tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: charlie.id,
                    title: "charlie work".into(),
                    body: "body".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        store
            .link_pr(&LinkPrRequest {
                task: charlie_task.id,
                pr: NewTaskPr {
                    repo: "acme/charlie".into(),
                    number: Some(7),
                    url: "https://github.com/acme/charlie/pull/7".into(),
                    linked_by: PrLinkedBy::Human,
                    project_id: None,
                },
                actor: Actor::Human,
                token: None,
                now: clock.now(),
            })
            .await
            .unwrap();

        clock.advance(Duration::seconds(1));
        messages
            .send_as_human(NewMessage {
                to: Address::Project(bravo.id),
                subject: Some("activity".into()),
                body: "message activity".into(),
                importance: Importance::Normal,
                reply_to: None,
            })
            .await
            .unwrap();

        clock.advance(Duration::seconds(1));
        tasks
            .set_priority(Caller::Human, alpha_task.id, axle::domain::Priority::High)
            .await
            .unwrap();
        store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/charlie".into(),
                    number: 7,
                    state: PrState::Open,
                    title: "charlie PR".into(),
                    head_ref: "feature".into(),
                    head_sha: "abc123".into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: None,
                    merge_commit_sha: None,
                    mergeable: None,
                    opened_at: None,
                },
                clock.now(),
            )
            .await
            .unwrap()
            .unwrap();

        let activity = store.project_activity().await.unwrap();
        assert_eq!(
            activity
                .iter()
                .map(|a| a.project_name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "charlie", "bravo", "zulu", "empty"]
        );
        assert_eq!(activity[0].latest_at, Some(base + Duration::seconds(3)));
        assert_eq!(activity[1].latest_at, Some(base + Duration::seconds(3)));
        assert_eq!(activity[2].latest_at, Some(base + Duration::seconds(2)));
        assert_eq!(activity[3].latest_at, Some(base + Duration::seconds(1)));
        assert_eq!(activity[4].latest_at, None);
        assert_eq!(activity[0].project_key, "github.com/acme/alpha");
    }
);

pg_scope_matrix!(
    activity_is_isolated_between_scopes,
    |a: Arc<dyn Store>, b: Arc<dyn Store>| async move {
        let base = datetime!(2026-12-12 12:00 UTC);
        let a_project = a
            .upsert_project("github.com/acme/alpha", "alpha", base)
            .await
            .unwrap();
        let b_project = b
            .upsert_project("github.com/acme/bravo", "bravo", base)
            .await
            .unwrap();
        let clock = Arc::new(TestClock::new(base));
        let tasks_a = TaskService::new(
            a.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let tasks_b = TaskService::new(
            b.clone(),
            clock,
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        for (tasks, project, title) in [
            (&tasks_a, a_project.id, "alpha work"),
            (&tasks_b, b_project.id, "bravo work"),
        ] {
            tasks
                .create(
                    Caller::Human,
                    NewTask {
                        project_id: project,
                        title: title.into(),
                        body: "body".into(),
                        ..NewTask::default()
                    },
                )
                .await
                .unwrap();
        }

        assert_eq!(
            a.project_activity()
                .await
                .unwrap()
                .iter()
                .map(|activity| activity.project_name.as_str())
                .collect::<Vec<_>>(),
            ["alpha"]
        );
        assert_eq!(
            b.project_activity()
                .await
                .unwrap()
                .iter()
                .map(|activity| activity.project_name.as_str())
                .collect::<Vec<_>>(),
            ["bravo"]
        );
    }
);
