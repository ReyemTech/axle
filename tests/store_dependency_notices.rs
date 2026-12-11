//! The dependency notice ledger (`dependency_notices`; PR 3 of
//! docs/superpowers/plans/2026-12-11-dependency-stages.md), on both backends: each
//! (dependent, blocker, stage, kind) notice is issued exactly once, across stages and replayed
//! stage moves; FYI notes to `relates` and `follow-up` tasks in both directions, never for a
//! done or cancelled task and never waking anyone; and the wake outcome recorded after commit.

#[macro_use]
mod common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, DeliveryStage, DependUntil, LinkKind, Project, SessionId, Task, TaskEventKind, TaskId,
    TaskStatus,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{Caller, ClaimOutcome, Completion, NewTask, TaskService};
use axle::service::wake::WakeService;
use axle::store::{
    DependencyNotice, NoticeKind, NoticeWoke, RelateRequest, Related, StageMove, StageMoved, Store,
    UnblockRule,
};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-11 9:00 UTC);
const NIMBUS: &str = "github.com/acme/nimbus";
const IAC: &str = "github.com/acme/iac";
const RELEASE_URL: &str = "https://github.com/acme/nimbus/releases/tag/v3.32.0";

struct Env {
    store: Arc<dyn Store>,
    clock: Arc<TestClock>,
    tasks: Arc<TaskService>,
    delivery: DeliveryService,
}

fn config() -> ServerConfig {
    ServerConfig::from_lookup(|k| match k {
        "DATABASE_URL" => Some("sqlite::memory:".into()),
        "AXL_ADMIN_SECRET" => Some("test-secret-0123456789".into()),
        _ => None,
    })
    .unwrap()
}

impl Env {
    async fn new(store: Arc<dyn Store>) -> Self {
        let clock = Arc::new(TestClock::new(T0));
        let cfg = config();
        let wake = Arc::new(WakeService::new(store.clone(), clock.clone(), &cfg));
        let tasks = Arc::new(
            TaskService::from_config(store.clone(), clock.clone(), &cfg).with_wake(wake.clone()),
        );
        let delivery = DeliveryService::new(store.clone(), clock.clone()).with_wake(wake);
        let env = Self {
            store,
            clock,
            tasks,
            delivery,
        };
        let nimbus = env.project(NIMBUS).await;
        env.delivery
            .set_stages(&nimbus, DeliveryStage::ALL.to_vec())
            .await
            .unwrap();
        env
    }

    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    async fn project(&self, key: &str) -> Project {
        self.store
            .upsert_project(key, key, self.now())
            .await
            .unwrap()
    }

    async fn task_until(
        &self,
        key: &str,
        title: &str,
        blocked_by: &[TaskId],
        until: Option<DependUntil>,
    ) -> Task {
        self.clock.advance(Duration::seconds(1));
        let project_id = self.project(key).await.id;
        self.tasks
            .create(
                Caller::Human,
                NewTask {
                    project_id,
                    title: title.into(),
                    body: "details".into(),
                    blocked_by: blocked_by.to_vec(),
                    blocked_until: until,
                    ..NewTask::default()
                },
            )
            .await
            .unwrap()
    }

    async fn task(&self, key: &str, title: &str) -> Task {
        self.task_until(key, title, &[], None).await
    }

    /// Links `task` to `target` with `kind`.
    async fn link(&self, task: TaskId, target: TaskId, kind: LinkKind) {
        self.clock.advance(Duration::seconds(1));
        let add = [(target, kind)];
        let related = self
            .store
            .relate_tasks(&RelateRequest {
                task,
                add: &add,
                remove: &[],
                editor: None,
                token: None,
                max_links: 20,
                until: &[],
                default_until: &[],
                cancel: None,
                event: axle::domain::TaskEvent {
                    id: uuid::Uuid::now_v7(),
                    task_id: task,
                    at: self.now(),
                    actor: Actor::Human,
                    kind: TaskEventKind::Related,
                    note: None,
                    payload: None,
                },
            })
            .await
            .unwrap();
        assert!(matches!(related, Related::Applied { .. }), "{related:?}");
    }

    /// Moves `id`'s own stage to `to` in the store (release detail at `released`); `None`
    /// when the move changed nothing.
    async fn stage(&self, id: TaskId, to: DeliveryStage) -> Option<StageMoved> {
        self.clock.advance(Duration::seconds(1));
        let detail = (to == DeliveryStage::Released)
            .then(|| serde_json::json!({ "version": "v3.32.0", "url": RELEASE_URL }));
        self.store
            .advance_stage(&StageMove {
                task: id,
                to,
                implied: DeliveryStage::ALL.into_iter().filter(|s| *s < to).collect(),
                signal_id: None,
                detail,
                actor: Actor::Human,
                token: None,
                now: self.now(),
                unblock: Some(UnblockRule {
                    live_since: self.now() - Duration::seconds(90),
                    default_ttl: Duration::minutes(15),
                }),
            })
            .await
            .unwrap()
    }

    async fn notices(&self, task: TaskId, kind: NoticeKind) -> Vec<DependencyNotice> {
        self.store
            .task_notices(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|n| n.dependent == task && n.kind == kind)
            .collect()
    }

    /// The thread notes of `task` with `subject`.
    async fn notes(&self, task: TaskId, subject: &str) -> Vec<String> {
        self.store
            .task_thread(task)
            .await
            .unwrap()
            .into_iter()
            .filter(|m| m.subject.as_deref() == Some(subject))
            .map(|m| m.body)
            .collect()
    }

    async fn session(&self, key: &str) -> Resolved {
        IdentityService::resolve(
            &*self.store,
            &*self.clock,
            IdentityInput {
                project_key: Some(key.to_string()),
                folder: None,
                host: "mac".into(),
                harness: "claude-code".into(),
                session: SessionId::new(),
                token: common::token(&*self.store).await,
            },
        )
        .await
        .unwrap()
    }

    /// A session claims and completes `id` (no PR: it is done), through the service.
    async fn done(&self, key: &str, id: TaskId) {
        let s = self.session(key).await;
        self.clock.advance(Duration::seconds(1));
        assert!(matches!(
            self.tasks.claim(&s, id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        let t = self
            .tasks
            .complete(
                &s,
                id,
                Completion {
                    summary: "done".into(),
                    ..Completion::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(t.status, TaskStatus::Done);
    }

    async fn cancel(&self, id: TaskId) {
        self.clock.advance(Duration::seconds(1));
        self.tasks.cancel(Caller::Human, id).await.unwrap();
    }
}

fn stages(notices: &[DependencyNotice]) -> Vec<&str> {
    notices.iter().map(|n| n.stage.as_str()).collect()
}

store_matrix!(
    notices_exactly_once_across_stages_and_replays,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let blocker = env.task(NIMBUS, "publish the package").await;
        let dependent = env
            .task_until(
                IAC,
                "use the package",
                &[blocker.id],
                Some(DependUntil::Released),
            )
            .await;
        // Related one way (it relates to the blocker) and follow-up the other (the blocker's).
        let related = env.task(IAC, "docs").await;
        env.link(related.id, blocker.id, LinkKind::Relates).await;
        let follow = env.task(NIMBUS, "follow-up work").await;
        env.link(blocker.id, follow.id, LinkKind::FollowUp).await;

        env.stage(blocker.id, DeliveryStage::Merged).await.unwrap();
        let moved = env
            .stage(blocker.id, DeliveryStage::Released)
            .await
            .unwrap();
        let unblocks: Vec<_> = moved
            .unblocked
            .iter()
            .filter(|u| u.kind == NoticeKind::Unblock)
            .collect();
        assert_eq!(unblocks.len(), 1);
        assert!(unblocks[0].noticed);
        assert_eq!(unblocks[0].task.id, dependent.id);
        // Replaying the same move issues nothing new.
        if let Some(again) = env.stage(blocker.id, DeliveryStage::Released).await {
            assert!(
                again.unblocked.iter().all(|u| !u.noticed),
                "{:?}",
                again.unblocked
            );
        }
        env.stage(blocker.id, DeliveryStage::Deployed)
            .await
            .unwrap();
        env.stage(blocker.id, DeliveryStage::Deployed).await;
        env.done(NIMBUS, blocker.id).await;

        let unblock = env.notices(dependent.id, NoticeKind::Unblock).await;
        assert_eq!(stages(&unblock), ["released"]);
        assert_eq!(unblock[0].blocker, blocker.id);
        assert_eq!(unblock[0].version.as_deref(), Some("v3.32.0"));
        assert_eq!(unblock[0].url.as_deref(), Some(RELEASE_URL));
        assert_eq!(env.notes(dependent.id, "unblocked").await.len(), 1);
        assert!(env.notices(dependent.id, NoticeKind::Fyi).await.is_empty());

        for task in [related.id, follow.id] {
            let fyi = env.notices(task, NoticeKind::Fyi).await;
            assert_eq!(
                stages(&fyi),
                ["merged", "released", "deployed", "done"],
                "{fyi:?}"
            );
            assert!(fyi.iter().all(|n| n.woke.is_none() && n.reason.is_none()));
            let notes = env.notes(task, "fyi").await;
            assert_eq!(notes.len(), 4, "{notes:?}");
            let released = format!(
                "FYI: {} ({NIMBUS}) is released as `v3.32.0` (`{RELEASE_URL}`)",
                axle::domain::short_id(blocker.id)
            );
            assert!(notes.iter().any(|n| n.starts_with(&released)), "{notes:?}");
            assert!(
                notes.iter().all(|n| !n.contains("publish the package")),
                "no peer title: {notes:?}"
            );
        }
        let recent = env.store.recent_notices(100).await.unwrap();
        assert_eq!(recent.len(), 1 + 4 + 4);
        assert!(
            recent
                .windows(2)
                .all(|w| w[0].created_at >= w[1].created_at)
        );
        // The blocker's own listing holds every notice its stages issued.
        assert_eq!(env.store.task_notices(blocker.id).await.unwrap().len(), 9);
    }
);

store_matrix!(fyi_never_wakes_and_skips_closed_tasks, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let blocker = env.task(NIMBUS, "a").await;
    let open = env.task(IAC, "open").await;
    env.link(blocker.id, open.id, LinkKind::Relates).await;
    let cancelled = env.task(IAC, "cancelled").await;
    env.link(cancelled.id, blocker.id, LinkKind::FollowUp).await;
    env.cancel(cancelled.id).await;
    let before = env.store.get_task(open.id).await.unwrap().unwrap();

    let moved = env.stage(blocker.id, DeliveryStage::Merged).await.unwrap();
    assert_eq!(moved.unblocked.len(), 1);
    let fyi = &moved.unblocked[0];
    assert_eq!(fyi.kind, NoticeKind::Fyi);
    assert_eq!(fyi.task.id, open.id);

    // The FYI changes nothing on the task and wakes nobody.
    let after = env.store.get_task(open.id).await.unwrap().unwrap();
    assert_eq!(after.version, before.version);
    assert_eq!(after.status, TaskStatus::Open);
    assert!(env.store.pending_wakes(None).await.unwrap().is_empty());
    assert!(env.notices(cancelled.id, NoticeKind::Fyi).await.is_empty());
    assert!(env.notes(cancelled.id, "fyi").await.is_empty());
    assert_eq!(env.notes(open.id, "fyi").await.len(), 1);

    // A related task done since is skipped at the next stage.
    env.done(IAC, open.id).await;
    env.stage(blocker.id, DeliveryStage::Released)
        .await
        .unwrap();
    assert_eq!(
        stages(&env.notices(open.id, NoticeKind::Fyi).await),
        ["merged"]
    );
});

store_matrix!(
    unblock_wake_outcome_is_recorded,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let blocker = env.task(NIMBUS, "a").await;
        let dependent = env
            .task_until(NIMBUS, "b", &[blocker.id], Some(DependUntil::Merged))
            .await;
        // Through the service, which publishes the release and records its wake.
        env.done(NIMBUS, blocker.id).await;
        let notices = env.notices(dependent.id, NoticeKind::Unblock).await;
        assert_eq!(stages(&notices), ["done"]);
        // Nobody is online: announced to nobody, so the outcome is `none`, with a reason.
        assert_eq!(notices[0].woke, Some(NoticeWoke::None), "{notices:?}");
        assert!(notices[0].reason.as_deref().is_some_and(|r| !r.is_empty()));

        // Only the first outcome is kept.
        let key = axle::store::NoticeKey {
            dependent: dependent.id,
            blocker: blocker.id,
            stage: "done",
            kind: NoticeKind::Unblock,
        };
        assert!(
            !env.store
                .record_notice_wake(&key, NoticeWoke::Sent, "late")
                .await
                .unwrap()
        );
        assert_eq!(
            env.notices(dependent.id, NoticeKind::Unblock).await[0].woke,
            Some(NoticeWoke::None)
        );
    }
);
