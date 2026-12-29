//! Stuck delivery (`service::delivery::stuck`): a delivering task whose every PR closed
//! unmerged gets one note and wake, and a project with Released on that records no
//! releases is found once its oldest merged task has waited `NO_RELEASE_AFTER`.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    DeliveryStage, DeliveryVersion, MessageKind, PrState, Project, ReleaseSource, SessionId, Task,
    TaskStatus, TurnState, WakeChannel, WakeKind, WakeOutcome, WakeTrigger,
};
use axle::service::delivery::DeliveryService;
use axle::service::delivery::stuck::no_release_projects;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, Completion, NewTask, TaskService};
use axle::service::wake::WakeService;
use axle::store::{AttemptQuery, PrSnapshot, Store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-09 9:00 UTC);

struct Fx {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: TaskService,
    delivery: DeliveryService,
    owner: Resolved,
    project: Project,
}

async fn fx(store: Arc<dyn Store>, start: OffsetDateTime) -> Fx {
    let clock = Arc::new(TestClock::new(start));
    let config = ServerConfig::from_lookup(|key| match key {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap();
    let tasks = TaskService::new(
        store.clone(),
        clock.clone(),
        Duration::minutes(15),
        Duration::hours(2),
        Duration::seconds(90),
    );
    let delivery = DeliveryService::new(store.clone(), clock.clone()).with_wake(Arc::new(
        WakeService::new(store.clone(), clock.clone(), &config).with_idle_check(false),
    ));
    let owner = IdentityService::resolve(
        &*store,
        &*clock,
        IdentityInput {
            project_key: Some("github.com/acme/web".into()),
            host: "mac".into(),
            harness: "claude-code".into(),
            session: SessionId::new(),
            token: common::token(&*store).await,
            folder: None,
        },
    )
    .await
    .unwrap();
    let project = owner.project.clone().unwrap();
    delivery
        .set_stages(
            &project,
            vec![
                DeliveryStage::InPr,
                DeliveryStage::Merged,
                DeliveryStage::Released,
            ],
        )
        .await
        .unwrap();
    Fx {
        store,
        clock,
        tasks,
        delivery,
        owner,
        project,
    }
}

impl Fx {
    /// A task of the owner's, delivering at In PR with PR `n` linked.
    async fn delivering(&self, title: &str, n: i64) -> Task {
        let t = self
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: self.project.id,
                    title: title.into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        self.tasks.claim(&self.owner, t.id).await.unwrap();
        self.delivery
            .link_pr(
                Caller::Agent(&self.owner),
                t.id,
                &format!("https://github.com/acme/web/pull/{n}"),
            )
            .await
            .unwrap();
        self.tasks
            .complete(
                &self.owner,
                t.id,
                Completion {
                    summary: "shipped".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        self.task(&t).await
    }

    async fn task(&self, t: &Task) -> Task {
        self.store.get_task(t.id).await.unwrap().unwrap()
    }

    /// GitHub reads PR `n` as `state` now.
    async fn read(&self, n: i64, state: PrState) {
        self.read_at(n, state, &format!("{n}aa")).await;
    }

    /// GitHub reads PR `n` as `state` at head `head` now.
    async fn read_at(&self, n: i64, state: PrState, head: &str) {
        let merged = state == PrState::Merged;
        self.store
            .update_pr_snapshot(
                &PrSnapshot {
                    repo: "acme/web".into(),
                    number: n,
                    state,
                    title: "t".into(),
                    head_ref: format!("feat/{n}"),
                    head_sha: head.into(),
                    base_ref: "main".into(),
                    default_branch: Some("main".into()),
                    merged_at: merged.then(|| self.clock.now()),
                    merge_commit_sha: merged.then(|| format!("m{n}")),
                    mergeable: None,
                    opened_at: None,
                },
                self.clock.now(),
            )
            .await
            .unwrap();
    }

    /// A delivering task moved to its own Merged stage now.
    async fn merged(&self, title: &str, n: i64) -> Task {
        let t = self.delivering(title, n).await;
        self.delivery.advance(t.id).await.unwrap();
        let t = self.task(&t).await;
        assert_eq!(t.delivery_stage, Some(DeliveryStage::Merged));
        t
    }
}

store_matrix!(
    closed_prs_wake_owner_once,
    |store: Arc<dyn Store>| async move {
        let f = fx(store, T0).await;
        let t = f.delivering("Ory prototype", 12).await;
        assert_eq!(t.status, TaskStatus::Delivering);
        f.read(12, PrState::Closed).await;
        // The owner's session is idle and wakeable, so the note's wake is sent.
        f.store
            .report_turn(
                f.owner.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::CodexAppServer),
                f.clock.now() - Duration::seconds(6),
            )
            .await
            .unwrap();
        // Inside the grace period nothing is said.
        f.clock.advance(Duration::minutes(59));
        f.store
            .touch_heartbeat(f.owner.session.id, f.clock.now())
            .await
            .unwrap();
        assert_eq!(f.delivery.closed_pr_pass().await.unwrap(), 0);

        f.clock.advance(Duration::minutes(2));
        f.store
            .touch_heartbeat(f.owner.session.id, f.clock.now())
            .await
            .unwrap();
        assert_eq!(f.delivery.closed_pr_pass().await.unwrap(), 1);
        assert_eq!(f.delivery.closed_pr_pass().await.unwrap(), 0);

        let notes = f
            .store
            .task_thread(t.id)
            .await
            .unwrap()
            .iter()
            .filter(|m| {
                m.kind == MessageKind::System
                    && m.subject.as_deref() == Some("PR #12 closed without merging at 12aa")
            })
            .count();
        assert_eq!(notes, 1);
        let wakes = f
            .store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: None,
                task: Some(t.id),
                from_agent: None,
                triggers: Some(vec![WakeTrigger::PrClosed]),
                since: T0,
                per_prompt: false,
            })
            .await
            .unwrap();
        assert_eq!(wakes, 1, "the owner receives one pr_closed wake");
        assert_eq!(f.task(&t).await.status, TaskStatus::Delivering);
    }
);

store_matrix!(closed_pr_pass_skips_a_task_with_an_open_pr, |store: Arc<
    dyn Store,
>| async move {
    let f = fx(store, T0).await;
    let t = f.delivering("Two PRs", 12).await;
    f.delivery
        .link_pr(
            Caller::Agent(&f.owner),
            t.id,
            "https://github.com/acme/web/pull/13",
        )
        .await
        .unwrap();
    f.read(12, PrState::Closed).await;
    f.read(13, PrState::Open).await;
    f.clock.advance(Duration::hours(2));
    assert_eq!(f.delivery.closed_pr_pass().await.unwrap(), 0);
});

store_matrix!(
    no_release_projects_triggers,
    |store: Arc<dyn Store>| async move {
        // Two tasks at Merged, 8 and 2 days ago.
        let f = fx(store, T0 - Duration::days(8)).await;
        let old = f.merged("Old", 20).await;
        // The oldest only 2 days old: does not fire. (This follows option C's 3-day
        // `NO_RELEASE_AFTER`; a 6-day-old merge would fire.)
        f.clock.advance(Duration::days(2));
        assert!(
            no_release_projects(&*f.store, f.clock.now())
                .await
                .unwrap()
                .is_empty()
        );
        f.clock.advance(Duration::days(4));
        let _new = f.merged("New", 21).await;
        f.clock.advance(Duration::days(2));
        let now = f.clock.now();

        // No version recorded: fires, with both tasks and the oldest first.
        let found = no_release_projects(&*f.store, now).await.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].project_id, f.project.id);
        assert_eq!(found[0].tasks.len(), 2);
        assert_eq!(found[0].oldest().0, old.id);

        // A version 3 days ago, after the oldest merge: does not fire.
        f.store
            .record_version(&DeliveryVersion {
                project_id: f.project.id,
                version: "v1.0.0".into(),
                commit_sha: None,
                url: None,
                released_at: now - Duration::days(3),
                task_ids: Vec::new(),
            })
            .await
            .unwrap();
        assert!(
            no_release_projects(&*f.store, now)
                .await
                .unwrap()
                .is_empty()
        );

        // Release source `none`, with a task merged today: fires at once.
        let mut d = f
            .store
            .get_project_delivery(f.project.id)
            .await
            .unwrap()
            .unwrap();
        d.release_source = ReleaseSource::None;
        f.store.set_project_delivery(&d, None, None).await.unwrap();
        let today = f.merged("Today", 22).await;
        let found = no_release_projects(&*f.store, f.clock.now()).await.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].tasks.len(), 3);
        assert!(found[0].tasks.iter().any(|(id, _)| *id == today.id));
        // One project's check (a single card's tag) agrees.
        let one = axle::service::delivery::stuck::no_release_project(
            &*f.store,
            f.project.id,
            f.clock.now(),
        )
        .await
        .unwrap();
        assert_eq!(one.as_ref(), found.first());
    }
);

store_matrix!(
    a_failed_closed_pr_note_is_sent_on_the_next_pass,
    |store: Arc<dyn Store>| async move {
        use common::pausing_store::PausingStore;
        let ps = PausingStore::new(store);
        let f = fx(ps.clone(), T0).await;
        let t = f.delivering("Ory prototype", 12).await;
        f.read(12, PrState::Closed).await;
        f.store
            .report_turn(
                f.owner.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::CodexAppServer),
                f.clock.now() - Duration::seconds(6),
            )
            .await
            .unwrap();
        f.clock.advance(Duration::minutes(61));
        f.store
            .touch_heartbeat(f.owner.session.id, f.clock.now())
            .await
            .unwrap();
        let notes = || async {
            f.store
                .task_thread(t.id)
                .await
                .unwrap()
                .iter()
                .filter(|m| m.subject.as_deref() == Some("PR #12 closed without merging at 12aa"))
                .count()
        };
        // The note fails: nothing is posted and nothing marks it sent.
        ps.fail_once("insert_message_once");
        assert_eq!(f.delivery.closed_pr_pass().await.unwrap(), 0);
        assert_eq!(notes().await, 0);
        // The next pass sends it, once.
        assert_eq!(f.delivery.closed_pr_pass().await.unwrap(), 1);
        assert_eq!(f.delivery.closed_pr_pass().await.unwrap(), 0);
        assert_eq!(notes().await, 1);
        let wakes = f
            .store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: None,
                task: Some(t.id),
                from_agent: None,
                triggers: Some(vec![WakeTrigger::PrClosed]),
                since: T0,
                per_prompt: false,
            })
            .await
            .unwrap();
        assert_eq!(wakes, 1);
    }
);

store_matrix!(
    a_merged_parent_with_a_child_in_pr_counts_for_no_releases,
    |store: Arc<dyn Store>| async move {
        let f = fx(store, T0).await;
        let mut d = f
            .store
            .get_project_delivery(f.project.id)
            .await
            .unwrap()
            .unwrap();
        d.release_source = ReleaseSource::None;
        f.store.set_project_delivery(&d, None, None).await.unwrap();
        let parent = f
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: f.project.id,
                    title: "Parent".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        let child = f
            .tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id: f.project.id,
                    parent_id: Some(parent.id),
                    title: "Child".into(),
                    ..NewTask::default()
                },
            )
            .await
            .unwrap();
        for (t, n) in [(&child, 31), (&parent, 30)] {
            f.tasks.claim(&f.owner, t.id).await.unwrap();
            f.delivery
                .link_pr(
                    Caller::Agent(&f.owner),
                    t.id,
                    &format!("https://github.com/acme/web/pull/{n}"),
                )
                .await
                .unwrap();
            f.tasks
                .complete(
                    &f.owner,
                    t.id,
                    Completion {
                        summary: "shipped".into(),
                        ..Completion::default()
                    },
                )
                .await
                .unwrap();
        }
        // The parent's own PR merges; its child is still in PR, so it shows In PR.
        f.delivery.advance(parent.id).await.unwrap();
        let shown = f.task(&parent).await;
        assert_eq!(shown.status, TaskStatus::Delivering);
        assert_eq!(shown.delivery_stage, Some(DeliveryStage::InPr));
        let found = no_release_projects(&*f.store, f.clock.now()).await.unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].tasks.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [parent.id],
            "the parent counts by its own stage; the child is still in PR"
        );
    }
);

store_matrix!(
    a_pr_closed_again_at_a_new_head_is_noted_again,
    |store: Arc<dyn Store>| async move {
        let f = fx(store, T0).await;
        let t = f.delivering("Ory prototype", 12).await;
        f.store
            .report_turn(
                f.owner.session.id,
                Some(TurnState::Idle),
                Some(WakeChannel::CodexAppServer),
                f.clock.now() - Duration::seconds(6),
            )
            .await
            .unwrap();
        let pass_after_an_hour = || async {
            f.clock.advance(Duration::minutes(61));
            f.store
                .touch_heartbeat(f.owner.session.id, f.clock.now())
                .await
                .unwrap();
            f.delivery.closed_pr_pass().await.unwrap()
        };
        f.read_at(12, PrState::Closed, "aaaaaaa1").await;
        assert_eq!(pass_after_an_hour().await, 1);
        // Reopened, pushed, closed again: a new note and a new wake.
        f.read_at(12, PrState::Open, "bbbbbbb2").await;
        f.read_at(12, PrState::Closed, "bbbbbbb2").await;
        assert_eq!(pass_after_an_hour().await, 1);
        assert_eq!(pass_after_an_hour().await, 0);
        let subjects: Vec<String> = f
            .store
            .task_thread(t.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.kind == MessageKind::System)
            .filter_map(|m| m.subject)
            .filter(|s| s.starts_with("PR #12 closed without merging"))
            .collect();
        assert_eq!(
            subjects,
            [
                "PR #12 closed without merging at aaaaaaa",
                "PR #12 closed without merging at bbbbbbb"
            ]
        );
        let wakes = f
            .store
            .count_wake_attempts(&AttemptQuery {
                kind: WakeKind::Wake,
                outcome: WakeOutcome::Sent,
                session: None,
                task: Some(t.id),
                from_agent: None,
                triggers: Some(vec![WakeTrigger::PrClosed]),
                since: T0,
                per_prompt: false,
            })
            .await
            .unwrap();
        assert_eq!(wakes, 2);
    }
);
