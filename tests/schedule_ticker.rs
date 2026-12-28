//! The recurring-task ticker (`service::schedules`) against a fake clock.

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::domain::{Eligibility, ProjectId, StandingJobId, TaskStatus};
use axle::service::schedules::{SOURCE, ScheduleService};
use axle::service::settings;
use axle::service::tasks::{Caller, TaskService};
use axle::settings::SettingScope;
use axle::store::{StandingJob, StandingJobDraft, StandingJobWrite, Store};

use crate::common;
use serde_json::json;
use time::macros::{datetime, offset};
use time::{Duration, OffsetDateTime};

/// 2026-12-14 08:55 at the server's local offset, -05:00.
const START: OffsetDateTime = datetime!(2026-12-14 13:55 UTC);

async fn setup(
    store: &Arc<dyn Store>,
    if_open: &str,
) -> (Arc<TestClock>, Arc<TaskService>, ScheduleService, ProjectId) {
    let clock = Arc::new(TestClock::new(START));
    clock.set_local_offset(offset!(-5));
    let project = store
        .upsert_project("example/schedules", "Schedules", START)
        .await
        .unwrap();
    store
        .put_setting(
            SettingScope::Project(project.id),
            "work.schedules",
            Some(&json!({"standup": {
                "title": "Standup notes", "body": "", "when": "daily 09:00",
                "if_open": if_open, "start_now": false, "priority": "normal",
            }})),
            "human",
            START,
        )
        .await
        .unwrap();
    let tasks = Arc::new(TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    ));
    let ticker = ScheduleService::new(store.clone(), clock.clone(), tasks.clone());
    (clock, tasks, ticker, project.id)
}

async fn ticks(ticker: &ScheduleService) -> usize {
    ticker.tick().await.unwrap().len()
}

store_matrix!(
    fires_once_per_slot_waits_while_open_and_catches_up_once,
    |store: Arc<dyn Store>| async move {
        let (clock, tasks, ticker, project) = setup(&store, "skip").await;
        let host = format!("{project}/standup");
        assert_eq!(ticks(&ticker).await, 0, "08:55: not due yet");

        clock.advance(Duration::minutes(6));
        let fired = ticker.tick().await.unwrap();
        assert_eq!(fired.len(), 1, "09:01 fires the 09:00 slot");
        let first = &fired[0];
        assert_eq!(first.title, "Standup notes");
        assert_eq!(first.status, TaskStatus::Open);
        let r = store
            .latest_external_ref(SOURCE, &host)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (r.external_id.as_str(), r.task_id),
            ("2026-12-14T09:00", first.id)
        );
        assert_eq!(ticks(&ticker).await, 0, "a second tick fires nothing");

        // The next day's slot comes while the first run is still open: it waits, then fires
        // once when the run closes.
        clock.advance(Duration::days(1));
        assert_eq!(ticks(&ticker).await, 0, "skipped while open");
        clock.advance(Duration::hours(1));
        assert_eq!(ticks(&ticker).await, 0, "still open");
        tasks.cancel(Caller::Human, first.id).await.unwrap();
        let caught_up = ticker.tick().await.unwrap();
        assert_eq!(caught_up.len(), 1, "one catch-up once the run closed");
        assert_eq!(ticks(&ticker).await, 0, "no duplicate on the next tick");
        let r = store
            .latest_external_ref(SOURCE, &host)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.external_id, "2026-12-15T09:00");
        tasks.cancel(Caller::Human, caught_up[0].id).await.unwrap();

        // Down from then until 12-18 09:30: three slots passed, one catch-up task.
        clock.advance(Duration::days(3) - Duration::minutes(31));
        assert_eq!(ticks(&ticker).await, 1, "one catch-up after a gap");
        assert_eq!(ticks(&ticker).await, 0);
        let r = store
            .latest_external_ref(SOURCE, &host)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.external_id, "2026-12-18T09:00");

        // A duplicate ref returns the task that already fired it: no second task.
        let again = tasks
            .create_from_source(
                axle::service::tasks::NewTask {
                    project_id: project,
                    title: "Standup notes".into(),
                    ..Default::default()
                },
                axle::store::ExternalRefDraft {
                    source: SOURCE.into(),
                    host: host.clone(),
                    external_id: r.external_id.clone(),
                    canonical_url: String::new(),
                    metadata_json: "{}".into(),
                    created_at: clock.now(),
                    standing_job_id: None,
                    cap: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(again.id, r.task_id);
    }
);

store_matrix!(stack_fires_while_the_last_run_is_open, |store: Arc<
    dyn Store,
>| async move {
    let (clock, _tasks, ticker, _) = setup(&store, "stack").await;
    clock.advance(Duration::minutes(6));
    assert_eq!(ticks(&ticker).await, 1);
    clock.advance(Duration::days(1));
    assert_eq!(
        ticks(&ticker).await,
        1,
        "stack fires with the first still open"
    );
});

async fn job(store: &Arc<dyn Store>, project: ProjectId, name: &str) -> StandingJob {
    let StandingJobWrite::Saved(job) = store
        .create_standing_job(&StandingJobDraft {
            id: StandingJobId::new(),
            project,
            name,
            instructions: "Post the notes in the channel.",
            pin_host: Some("mini"),
            pin_harness: Some("codex"),
            sources: None,
            close_issue_on_cancel: false,
            now: START,
        })
        .await
        .unwrap()
    else {
        panic!("job not saved");
    };
    job
}

/// Points the `standup` schedule at standing job `name`.
async fn own_by(store: &Arc<dyn Store>, project: ProjectId, name: &str) {
    settings::set(
        &**store,
        START,
        SettingScope::Project(project),
        "work.schedules",
        &json!({"standup": {"title": "Standup notes", "when": "daily 09:00", "if_open": "stack", "job": name}}),
    )
    .await
    .unwrap();
}

store_matrix_raw!(
    a_job_owned_schedule_routes_its_tasks_to_an_enabled_job,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let (clock, _tasks, ticker, project) = setup(&store, "stack").await;
        let job = job(&store, project, "Standup").await;
        own_by(&store, project, "Standup").await;
        let job_of = |raw: common::RawDb, task: axle::domain::TaskId| async move {
            raw.text(&format!(
                "SELECT COALESCE(CAST(standing_job_id AS TEXT), '-') FROM tasks WHERE id = '{task}'"
            ))
            .await
        };

        clock.advance(Duration::minutes(6));
        let routed = ticker.tick().await.unwrap().remove(0);
        assert_eq!(
            routed.eligibility,
            Eligibility {
                host: Some("mini".into()),
                harness: Some("codex".into()),
            }
        );
        assert_eq!(
            routed.body,
            "Standing job \"Standup\" instructions:\nPost the notes in the channel."
        );
        assert_eq!(job_of(raw.clone(), routed.id).await, job.id.to_string());

        // A disabled job routes nothing: default eligibility, no instructions, no job.
        assert!(
            store
                .set_standing_job_enabled(job.id, false, START)
                .await
                .unwrap()
        );
        clock.advance(Duration::days(1));
        let plain = ticker.tick().await.unwrap().remove(0);
        assert_eq!(plain.eligibility, Eligibility::default());
        assert_eq!(plain.body, "");
        assert_eq!(job_of(raw, plain.id).await, "-");
    }
);

store_matrix!(a_schedule_names_only_its_projects_jobs, |store: Arc<
    dyn Store,
>| async move {
    let (_clock, _tasks, _ticker, project) = setup(&store, "skip").await;
    let other = store
        .upsert_project("example/other", "Other", START)
        .await
        .unwrap();
    job(&store, other.id, "Standup").await;
    let schedules =
        json!({"standup": {"title": "Standup notes", "when": "daily 09:00", "job": "Standup"}});
    let refused = settings::set(
        &*store,
        START,
        SettingScope::Project(project),
        "work.schedules",
        &schedules,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(refused.contains("does not have"), "{refused}");
    let refused = settings::set(
        &*store,
        START,
        SettingScope::User,
        "work.schedules",
        &schedules,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(refused.contains("belongs to one project"), "{refused}");

    // The project's own job is accepted; a blank job is none and is left out.
    job(&store, project, "Standup").await;
    own_by(&store, project, "Standup").await;
    settings::set(
        &*store,
        START,
        SettingScope::Project(project),
        "work.schedules",
        &json!({"standup": {"title": "Standup notes", "when": "daily 09:00", "job": " "}}),
    )
    .await
    .unwrap();
    let stored = settings::effective(&*store, Some(project)).await.unwrap();
    assert_eq!(stored.schedules()[0].job, None);
});
