//! Standing jobs' store (`store::standing_jobs`, step 1): create, edit, list, get and enable
//! round-trip; a name is unique per project; a folded project's jobs list under its
//! survivor; deleting a job clears the tasks and task sources that named it. Step 3 adds the
//! reads and the write the Standing jobs page, the task chip and Agents' "handles" use.

use crate::common;

use std::sync::Arc;

use axle::clock::TestClock;
use axle::domain::{Eligibility, ProjectId, SessionId, StandingJobId, TaskId};
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, NewTask, TaskService};
use axle::store::{StandingJob, StandingJobDraft, StandingJobWrite, Store, TaskSourceConfig};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-19 9:00 UTC);

async fn resolve(store: &Arc<dyn Store>, clock: &TestClock, key: &str) -> Resolved {
    IdentityService::resolve(
        &**store,
        clock,
        IdentityInput {
            project_key: Some(key.into()),
            folder: None,
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&**store).await,
        },
    )
    .await
    .unwrap()
}

async fn project(store: &Arc<dyn Store>, key: &str) -> ProjectId {
    let clock = TestClock::new(T0);
    resolve(store, &clock, key).await.project.unwrap().id
}

fn draft(project: ProjectId, name: &str) -> StandingJobDraft<'_> {
    StandingJobDraft {
        id: StandingJobId::new(),
        project,
        name,
        instructions: "Triage each new issue.",
        pin_host: Some("mac"),
        pin_harness: Some("claude-code"),
        sources: None,
        close_issue_on_cancel: false,
        now: T0,
    }
}

fn saved(w: StandingJobWrite) -> StandingJob {
    match w {
        StandingJobWrite::Saved(j) => j,
        other => panic!("not saved: {other:?}"),
    }
}

store_matrix!(
    standing_job_round_trip,
    |store: Arc<dyn Store>| async move {
        let p = project(&store, "github.com/acme/jobs").await;
        let job = saved(
            store
                .create_standing_job(&draft(p, "Issue intake"))
                .await
                .unwrap(),
        );
        assert_eq!(job.project_id, p);
        assert_eq!(job.name, "Issue intake");
        assert_eq!(job.instructions, "Triage each new issue.");
        assert_eq!(job.pin_host.as_deref(), Some("mac"));
        assert_eq!(job.pin_harness.as_deref(), Some("claude-code"));
        assert!(!job.close_issue_on_cancel);
        assert!(job.enabled);
        assert_eq!((job.created_at, job.updated_at), (T0, T0));
        assert_eq!(
            store.get_standing_job(job.id).await.unwrap(),
            Some(job.clone())
        );

        let later = T0 + Duration::minutes(5);
        let edited = saved(
            store
                .update_standing_job(&StandingJobDraft {
                    id: job.id,
                    name: "Release captain",
                    instructions: "",
                    pin_host: None,
                    pin_harness: None,
                    close_issue_on_cancel: true,
                    now: later,
                    ..draft(p, "")
                })
                .await
                .unwrap(),
        );
        assert_eq!(edited.id, job.id);
        assert_eq!(edited.name, "Release captain");
        assert_eq!((edited.pin_host, edited.pin_harness), (None, None));
        assert!(edited.close_issue_on_cancel);
        assert_eq!((edited.created_at, edited.updated_at), (T0, later));

        assert!(
            store
                .set_standing_job_enabled(job.id, false, later)
                .await
                .unwrap()
        );
        assert!(
            !store
                .get_standing_job(job.id)
                .await
                .unwrap()
                .unwrap()
                .enabled
        );
        assert!(
            store
                .set_standing_job_enabled(job.id, true, later)
                .await
                .unwrap()
        );
        assert!(
            store
                .get_standing_job(job.id)
                .await
                .unwrap()
                .unwrap()
                .enabled
        );

        let missing = StandingJobId::new();
        assert!(
            !store
                .set_standing_job_enabled(missing, false, later)
                .await
                .unwrap()
        );
        assert_eq!(store.get_standing_job(missing).await.unwrap(), None);
        assert_eq!(
            store
                .update_standing_job(&StandingJobDraft {
                    id: missing,
                    ..draft(p, "x")
                })
                .await
                .unwrap(),
            StandingJobWrite::NotFound
        );

        let second = saved(
            store
                .create_standing_job(&draft(p, "Dependency warden"))
                .await
                .unwrap(),
        );
        let other = project(&store, "github.com/acme/other").await;
        saved(
            store
                .create_standing_job(&draft(other, "Elsewhere"))
                .await
                .unwrap(),
        );
        let names: Vec<_> = store
            .list_standing_jobs(p)
            .await
            .unwrap()
            .into_iter()
            .map(|j| (j.id, j.name))
            .collect();
        assert_eq!(
            names,
            vec![
                (second.id, "Dependency warden".to_string()),
                (job.id, "Release captain".to_string()),
            ]
        );
    }
);

store_matrix!(standing_job_name_unique_per_project, |store: Arc<
    dyn Store,
>| async move {
    let p = project(&store, "github.com/acme/jobs").await;
    let q = project(&store, "github.com/acme/other").await;
    let job = saved(
        store
            .create_standing_job(&draft(p, "Issue intake"))
            .await
            .unwrap(),
    );
    assert_eq!(
        store
            .create_standing_job(&draft(p, "Issue intake"))
            .await
            .unwrap(),
        StandingJobWrite::NameTaken
    );
    // Another project may reuse the name.
    saved(
        store
            .create_standing_job(&draft(q, "Issue intake"))
            .await
            .unwrap(),
    );
    // Renaming onto a taken name is refused and changes nothing.
    let other = saved(
        store
            .create_standing_job(&draft(p, "Release captain"))
            .await
            .unwrap(),
    );
    assert_eq!(
        store
            .update_standing_job(&StandingJobDraft {
                id: other.id,
                ..draft(p, "Issue intake")
            })
            .await
            .unwrap(),
        StandingJobWrite::NameTaken
    );
    assert_eq!(
        store
            .get_standing_job(other.id)
            .await
            .unwrap()
            .unwrap()
            .name,
        "Release captain"
    );
    assert_eq!(store.list_standing_jobs(p).await.unwrap().len(), 2);
    assert_eq!(store.get_standing_job(job.id).await.unwrap(), Some(job));
});

store_matrix_raw!(
    standing_job_delete_clears_references,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        let me = resolve(&store, &clock, "github.com/acme/jobs").await;
        let p = me.project.as_ref().unwrap().id;
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let task: TaskId = tasks
            .create(
                Caller::Agent(&me),
                NewTask {
                    project_id: p,
                    title: "triage #42".into(),
                    eligibility: Eligibility::default(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
            .id;
        let job = saved(
            store
                .create_standing_job(&draft(p, "Issue intake"))
                .await
                .unwrap(),
        );
        raw.execute(&format!(
            "INSERT INTO project_task_sources (project_id, source, host, external_project_id, \
             enabled, trigger, config_json, updated_at, standing_job_id) VALUES ('{p}', \
             'github', 'github.com', '', TRUE, 'label:axle', '{{}}', '2026-12-19T09:00:00Z', \
             '{}')",
            job.id
        ))
        .await;
        raw.execute(&format!(
            "UPDATE tasks SET standing_job_id = '{}' WHERE id = '{task}'",
            job.id
        ))
        .await;
        let refs = |raw: common::RawDb| async move {
            (
                raw.text(&format!(
                    "SELECT COALESCE(CAST(standing_job_id AS TEXT), '-') FROM tasks \
                     WHERE id = '{task}'"
                ))
                .await,
                raw.text(&format!(
                    "SELECT COALESCE(CAST(standing_job_id AS TEXT), '-') \
                     FROM project_task_sources WHERE project_id = '{p}'"
                ))
                .await,
            )
        };
        let id = job.id.to_string();
        assert_eq!(refs(raw.clone()).await, (id.clone(), id));
        raw.execute(&format!(
            "DELETE FROM standing_jobs WHERE id = '{}'",
            job.id
        ))
        .await;
        assert_eq!(refs(raw.clone()).await, ("-".to_string(), "-".to_string()));
        // The rows themselves stay, with their scope.
        assert_eq!(store.get_standing_job(job.id).await.unwrap(), None);
        assert_eq!(
            store.get_task(task).await.unwrap().map(|t| t.id),
            Some(task)
        );
    }
);

store_matrix_raw!(
    standing_jobs_of_a_folded_project_list_under_its_survivor,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let survivor = project(&store, "github.com/acme/jobs").await;
        let folded = project(&store, "github.com/acme/old-jobs").await;
        let kept = saved(
            store
                .create_standing_job(&draft(survivor, "Issue intake"))
                .await
                .unwrap(),
        );
        let moved = saved(
            store
                .create_standing_job(&draft(folded, "Release captain"))
                .await
                .unwrap(),
        );
        raw.execute(&format!(
            "UPDATE projects SET merged_into = '{survivor}' WHERE id = '{folded}'"
        ))
        .await;
        for p in [survivor, folded] {
            let ids: Vec<_> = store
                .list_standing_jobs(p)
                .await
                .unwrap()
                .into_iter()
                .map(|j| j.id)
                .collect();
            assert_eq!(ids, vec![kept.id, moved.id]);
        }
        // A new job in the folded project lands in the survivor.
        let new = saved(
            store
                .create_standing_job(&draft(folded, "Dependency warden"))
                .await
                .unwrap(),
        );
        assert_eq!(new.project_id, survivor);
    }
);

store_matrix_raw!(
    standing_job_names_stay_unique_across_a_fold,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let survivor = project(&store, "github.com/acme/jobs").await;
        let folded = project(&store, "github.com/acme/old-jobs").await;
        saved(
            store
                .create_standing_job(&draft(folded, "Issue intake"))
                .await
                .unwrap(),
        );
        let other = saved(
            store
                .create_standing_job(&draft(survivor, "Release captain"))
                .await
                .unwrap(),
        );
        raw.execute(&format!(
            "UPDATE projects SET merged_into = '{survivor}' WHERE id = '{folded}'"
        ))
        .await;
        for p in [survivor, folded] {
            assert_eq!(
                store
                    .create_standing_job(&draft(p, "Issue intake"))
                    .await
                    .unwrap(),
                StandingJobWrite::NameTaken
            );
        }
        assert_eq!(
            store
                .update_standing_job(&StandingJobDraft {
                    id: other.id,
                    ..draft(survivor, "Issue intake")
                })
                .await
                .unwrap(),
            StandingJobWrite::NameTaken
        );
        assert_eq!(store.list_standing_jobs(survivor).await.unwrap().len(), 2);
        // A job keeps its own name on an edit.
        saved(
            store
                .update_standing_job(&StandingJobDraft {
                    id: other.id,
                    ..draft(survivor, "Release captain")
                })
                .await
                .unwrap(),
        );
    }
);

store_matrix_raw!(
    standing_job_sources_task_names_and_pins,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = Arc::new(TestClock::new(T0));
        let me = resolve(&store, &clock, "github.com/acme/jobs").await;
        let p = me.project.as_ref().unwrap().id;
        let intake = saved(
            store
                .create_standing_job(&draft(p, "Issue intake"))
                .await
                .unwrap(),
        );
        let unpinned = saved(
            store
                .create_standing_job(&StandingJobDraft {
                    pin_host: None,
                    pin_harness: None,
                    ..draft(p, "Release captain")
                })
                .await
                .unwrap(),
        );
        store
            .set_task_source_config(&TaskSourceConfig {
                project_id: p,
                source: "github".into(),
                host: "github.com".into(),
                external_project_id: String::new(),
                enabled: true,
                trigger: "label:axle".into(),
                config_json: "{}".into(),
                updated_at: T0,
                standing_job_id: None,
            })
            .await
            .unwrap();
        let routed = |store: Arc<dyn Store>| async move {
            store
                .list_standing_job_sources(p)
                .await
                .unwrap()
                .into_iter()
                .map(|s| (s.source, s.host, s.standing_job_id))
                .collect::<Vec<_>>()
        };
        let github = |job| vec![("github".to_string(), "github.com".to_string(), job)];
        assert_eq!(routed(store.clone()).await, github(None));
        let source = [("github".to_string(), "github.com".to_string())];
        assert!(
            store
                .set_standing_job_sources(intake.id, &source)
                .await
                .unwrap()
        );
        assert_eq!(routed(store.clone()).await, github(Some(intake.id)));
        // A source routes to one job: attaching it elsewhere moves it.
        assert!(
            store
                .set_standing_job_sources(unpinned.id, &source)
                .await
                .unwrap()
        );
        assert_eq!(routed(store.clone()).await, github(Some(unpinned.id)));
        assert!(
            store
                .set_standing_job_sources(unpinned.id, &[])
                .await
                .unwrap()
        );
        assert_eq!(routed(store.clone()).await, github(None));
        assert!(
            !store
                .set_standing_job_sources(StandingJobId::new(), &source)
                .await
                .unwrap()
        );
        store
            .set_standing_job_sources(intake.id, &source)
            .await
            .unwrap();

        // The task chip's batched read: only tasks that came through a job.
        let tasks = TaskService::new(
            store.clone(),
            clock.clone(),
            Duration::minutes(15),
            Duration::hours(2),
            Duration::seconds(90),
        );
        let mut ids = Vec::new();
        for title in ["triage #42", "plain"] {
            ids.push(
                tasks
                    .create(
                        Caller::Agent(&me),
                        NewTask {
                            project_id: p,
                            title: title.into(),
                            ..NewTask::default()
                        },
                    )
                    .await
                    .unwrap()
                    .id,
            );
        }
        raw.execute(&format!(
            "UPDATE tasks SET standing_job_id = '{}' WHERE id = '{}'",
            intake.id, ids[0]
        ))
        .await;
        let named = store.list_task_standing_jobs(&ids).await.unwrap();
        assert_eq!(named.len(), 1);
        assert_eq!(
            (
                named[0].task_id,
                named[0].job_id,
                named[0].project_id,
                named[0].name.as_str()
            ),
            (ids[0], intake.id, p, "Issue intake")
        );
        assert!(store.list_task_standing_jobs(&[]).await.unwrap().is_empty());

        // "handles": enabled jobs with a pin only.
        let pinned = |store: Arc<dyn Store>| async move {
            store
                .list_pinned_standing_jobs()
                .await
                .unwrap()
                .into_iter()
                .map(|j| j.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(pinned(store.clone()).await, vec!["Issue intake"]);
        store
            .set_standing_job_enabled(intake.id, false, T0)
            .await
            .unwrap();
        assert!(pinned(store.clone()).await.is_empty());
    }
);

store_matrix!(
    a_job_save_writes_its_sources_in_the_same_write,
    |store: Arc<dyn Store>| async move {
        let p = project(&store, "github.com/acme/jobs").await;
        store
            .set_task_source_config(&TaskSourceConfig {
                project_id: p,
                source: "github".into(),
                host: "github.com".into(),
                external_project_id: String::new(),
                enabled: true,
                trigger: "label:axle".into(),
                config_json: "{}".into(),
                updated_at: T0,
                standing_job_id: None,
            })
            .await
            .unwrap();
        let routed = |store: Arc<dyn Store>| async move {
            store.list_standing_job_sources(p).await.unwrap()[0].standing_job_id
        };
        let github = [("github".to_string(), "github.com".to_string())];
        let job = saved(
            store
                .create_standing_job(&StandingJobDraft {
                    sources: Some(&github),
                    ..draft(p, "Issue intake")
                })
                .await
                .unwrap(),
        );
        assert_eq!(routed(store.clone()).await, Some(job.id));
        // `None` leaves them; `Some(&[])` clears them.
        saved(
            store
                .update_standing_job(&StandingJobDraft {
                    id: job.id,
                    ..draft(p, "Intake")
                })
                .await
                .unwrap(),
        );
        assert_eq!(routed(store.clone()).await, Some(job.id));
        saved(
            store
                .update_standing_job(&StandingJobDraft {
                    id: job.id,
                    sources: Some(&[]),
                    ..draft(p, "Intake")
                })
                .await
                .unwrap(),
        );
        assert_eq!(routed(store.clone()).await, None);
        // A refused save (the name is taken) binds nothing.
        let other = saved(
            store
                .create_standing_job(&draft(p, "Release captain"))
                .await
                .unwrap(),
        );
        assert_eq!(
            store
                .update_standing_job(&StandingJobDraft {
                    id: other.id,
                    sources: Some(&github),
                    ..draft(p, "Intake")
                })
                .await
                .unwrap(),
            StandingJobWrite::NameTaken
        );
        assert_eq!(routed(store.clone()).await, None);
    }
);

store_matrix_raw!(
    a_folded_projects_pinned_job_reads_as_its_survivors,
    |store: Arc<dyn Store>, raw: common::RawDb| async move {
        let clock = TestClock::new(T0);
        // The pinned agent (mac / claude-code) lives in the survivor.
        let me = resolve(&store, &clock, "github.com/acme/jobs").await;
        let survivor = me.project.as_ref().unwrap().id;
        let folded = project(&store, "github.com/acme/old-jobs").await;
        let job = saved(
            store
                .create_standing_job(&draft(folded, "Issue intake"))
                .await
                .unwrap(),
        );
        raw.execute(&format!(
            "UPDATE projects SET merged_into = '{survivor}' WHERE id = '{folded}'"
        ))
        .await;
        let pinned = store.list_pinned_standing_jobs().await.unwrap();
        assert_eq!(
            pinned
                .iter()
                .map(|j| (j.id, j.project_id))
                .collect::<Vec<_>>(),
            vec![(job.id, survivor)]
        );
        // Home's "handles" matches on the agent's project and pin: it still lists the job.
        let handles: Vec<_> = pinned
            .iter()
            .filter(|j| {
                Some(j.project_id) == me.agent.project_id
                    && j.pin_host.as_deref() == Some(me.agent.host.as_str())
                    && j.pin_harness.as_deref() == Some(me.agent.harness.as_str())
            })
            .map(|j| j.name.as_str())
            .collect();
        assert_eq!(handles, ["Issue intake"]);
    }
);
