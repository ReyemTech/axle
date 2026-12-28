//! Dependencies wait for the delivery stage they name (`until`;
//! docs/superpowers/specs/2026-12-11-dependency-stages-design.md), on both backends: which
//! stage frees which link, once; the claim gate against `unsatisfied_blockers`; the default
//! for a cross-project dependency; a changed `until` re-arming the gate; waits on a task;
//! and the release detail the unblock note carries.

use crate::common;

use std::sync::Arc;

use axle::clock::{Clock, TestClock};
use axle::config::ServerConfig;
use axle::domain::{
    Actor, DeliveryStage, DependUntil, LinkKind, Project, SessionId, Task, TaskEventKind, TaskId,
    TaskStatus, WaitingOn,
};
use axle::service::delivery::DeliveryService;
use axle::service::identity::{IdentityInput, IdentityService, Resolved};
use axle::service::tasks::{
    BlockInput, Caller, ClaimOutcome, Completion, NewTask, TaskError, TaskService,
};
use axle::service::wake::WakeService;
use axle::store::{ReachedDetail, RelateRequest, Related, StageMove, Store, UnblockRule};
use common::pausing_store::PausingStore;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const T0: OffsetDateTime = datetime!(2026-12-11 9:00 UTC);
/// Publishes releases: its `released` stage is on, and a GitHub key has a release source.
const NIMBUS: &str = "github.com/acme/nimbus";
/// Merges only: no `released` stage.
const MERGES: &str = "github.com/acme/merges-only";
/// The dependent side.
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
        let tasks =
            Arc::new(TaskService::from_config(store.clone(), clock.clone(), &cfg).with_wake(wake));
        let delivery = DeliveryService::new(store.clone(), clock.clone());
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
        let merges = env.project(MERGES).await;
        env.delivery
            .set_stages(&merges, vec![DeliveryStage::InPr, DeliveryStage::Merged])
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

    /// A task the human creates in `key`, blocked by `blocked_by` until `until` (`None`: the
    /// default).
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

    /// The `until` of `task`'s `blocked-by` link to `blocker`.
    async fn link_until(&self, task: TaskId, blocker: TaskId) -> Option<DependUntil> {
        self.store
            .task_links(task)
            .await
            .unwrap()
            .into_iter()
            .find(|l| l.task_id == task && l.target_id == blocker)
            .and_then(|l| l.until)
    }

    /// `id`'s own stage moves to `to` (every earlier stage implied), with the release
    /// detail when `to` is `released`.
    async fn stage(&self, id: TaskId, to: DeliveryStage) {
        self.clock.advance(Duration::seconds(1));
        let detail = (to == DeliveryStage::Released)
            .then(|| serde_json::json!({ "version": "v3.32.0", "url": RELEASE_URL }));
        let moved = self
            .store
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
            .unwrap();
        assert!(moved.is_some(), "the stage moved to {to}");
    }

    /// `s` claims and completes `id` (no PR: it is done).
    async fn done(&self, s: &Resolved, id: TaskId) {
        self.clock.advance(Duration::seconds(1));
        assert!(matches!(
            self.tasks.claim(s, id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        let t = self
            .tasks
            .complete(
                s,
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

    async fn unblocked(&self, id: TaskId) -> Vec<(serde_json::Value, String)> {
        self.store
            .task_events(id)
            .await
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == TaskEventKind::Unblocked)
            .map(|e| (e.payload.unwrap_or_default(), e.note.unwrap_or_default()))
            .collect()
    }

    async fn unsatisfied(&self, id: TaskId) -> Vec<TaskId> {
        self.store
            .unsatisfied_blockers(id)
            .await
            .unwrap()
            .iter()
            .map(|b| b.id)
            .collect()
    }

    /// `owner` claims `id` and blocks it waiting on `on` until `until`.
    async fn wait_on(
        &self,
        owner: &Resolved,
        id: TaskId,
        on: TaskId,
        until: Option<DependUntil>,
    ) -> Result<Task, TaskError> {
        self.tasks
            .block_with(
                owner,
                id,
                BlockInput {
                    ask: None,
                    options: None,
                    reason: Some("waiting".into()),
                    waiting_on: Some(WaitingOn::Task(on)),
                    until,
                    ..BlockInput::default()
                },
            )
            .await
    }
}

store_matrix!(until_released_frees_at_released_once, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let blocker = env.task(NIMBUS, "publish the package").await;
    // Cross-project, and the blocker's project publishes releases: `released`.
    let dependent = env
        .task_until(IAC, "use the package", &[blocker.id], None)
        .await;
    assert_eq!(
        env.link_until(dependent.id, blocker.id).await,
        Some(DependUntil::Released)
    );

    env.stage(blocker.id, DeliveryStage::Merged).await;
    assert_eq!(env.unsatisfied(dependent.id).await, [blocker.id]);
    assert!(
        env.unblocked(dependent.id).await.is_empty(),
        "not at merged"
    );

    env.stage(blocker.id, DeliveryStage::Released).await;
    assert!(env.unsatisfied(dependent.id).await.is_empty());
    let events = env.unblocked(dependent.id).await;
    assert_eq!(events.len(), 1);
    let (payload, note) = &events[0];
    assert_eq!(payload["reached"], "released");
    assert_eq!(payload["stage"], "released");
    assert_eq!(payload["version"], "v3.32.0");
    assert_eq!(payload["url"], RELEASE_URL);
    assert!(
        note.starts_with(&format!(
            "unblocked: blocker {} ({NIMBUS}) is released as `v3.32.0` (`{RELEASE_URL}`)",
            axle::domain::short_id(blocker.id)
        )),
        "{note}"
    );
    assert!(
        !note.contains("publish the package"),
        "no peer title: {note}"
    );

    // Later stages and the blocker finishing release nothing more.
    env.stage(blocker.id, DeliveryStage::Deployed).await;
    let owner = env.session(NIMBUS).await;
    env.done(&owner, blocker.id).await;
    assert_eq!(env.unblocked(dependent.id).await.len(), 1);
});

store_matrix!(
    until_done_frees_only_at_done,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let blocker = env.task(NIMBUS, "a").await;
        let dependent = env
            .task_until(IAC, "b", &[blocker.id], Some(DependUntil::Done))
            .await;
        for stage in [
            DeliveryStage::Merged,
            DeliveryStage::Released,
            DeliveryStage::Deployed,
        ] {
            env.stage(blocker.id, stage).await;
            assert_eq!(env.unsatisfied(dependent.id).await, [blocker.id], "{stage}");
        }
        assert!(env.unblocked(dependent.id).await.is_empty());
        let owner = env.session(NIMBUS).await;
        env.done(&owner, blocker.id).await;
        assert!(env.unsatisfied(dependent.id).await.is_empty());
        let events = env.unblocked(dependent.id).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0["reached"], "done");
        assert!(
            events[0].1.contains("is done (its stage: deployed"),
            "{}",
            events[0].1
        );
    }
);

store_matrix!(
    a_blocker_without_a_released_stage_frees_released_at_done,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let blocker = env.task(MERGES, "merge only").await;
        // Cross-project, but its project has no released stage: the default is `merged`.
        let by_default = env.task_until(IAC, "default", &[blocker.id], None).await;
        assert_eq!(
            env.link_until(by_default.id, blocker.id).await,
            Some(DependUntil::Merged)
        );
        let asked = env
            .task_until(IAC, "asked", &[blocker.id], Some(DependUntil::Released))
            .await;
        env.stage(blocker.id, DeliveryStage::Merged).await;
        assert!(env.unsatisfied(by_default.id).await.is_empty());
        assert_eq!(env.unsatisfied(asked.id).await, [blocker.id]);
        // It never releases: done frees it.
        let owner = env.session(MERGES).await;
        env.done(&owner, blocker.id).await;
        assert!(env.unsatisfied(asked.id).await.is_empty());
        assert_eq!(env.unblocked(asked.id).await.len(), 1);
    }
);

store_matrix!(
    cancelled_frees_links_and_waits,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let blocker = env.task(NIMBUS, "a").await;
        let linked = env
            .task_until(IAC, "linked", &[blocker.id], Some(DependUntil::Released))
            .await;
        let waiter = env.task(IAC, "waits").await;
        let owner = env.session(IAC).await;
        assert!(matches!(
            env.tasks.claim(&owner, waiter.id).await.unwrap(),
            ClaimOutcome::Claimed(_)
        ));
        env.wait_on(&owner, waiter.id, blocker.id, Some(DependUntil::Released))
            .await
            .unwrap();
        env.clock.advance(Duration::seconds(1));
        env.tasks.cancel(Caller::Human, blocker.id).await.unwrap();
        assert!(env.unsatisfied(linked.id).await.is_empty());
        assert_eq!(env.unblocked(linked.id).await[0].0["reached"], "cancelled");
        let freed = env.store.get_task(waiter.id).await.unwrap().unwrap();
        assert_eq!(
            freed.status,
            TaskStatus::Claimed,
            "a cancel frees a wait for any stage"
        );
        assert_eq!(freed.block, None);
    }
);

store_matrix!(
    the_claim_gate_agrees_with_unsatisfied_blockers,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let finisher = env.session(NIMBUS).await;
        let claimer = env.session(IAC).await;
        // Where each blocker ends: no stage, a stage, done, cancelled.
        #[derive(Clone, Copy, Debug)]
        enum End {
            Stage(Option<DeliveryStage>),
            Done,
            Cancelled,
        }
        let ends = [
            End::Stage(None),
            End::Stage(Some(DeliveryStage::InPr)),
            End::Stage(Some(DeliveryStage::Merged)),
            End::Stage(Some(DeliveryStage::Released)),
            End::Stage(Some(DeliveryStage::Deployed)),
            End::Done,
            End::Cancelled,
        ];
        for until in DependUntil::ALL {
            for end in ends {
                let blocker = env.task(NIMBUS, "blocker").await;
                let dependent = env
                    .task_until(IAC, "dependent", &[blocker.id], Some(until))
                    .await;
                let (status, stage) = match end {
                    End::Stage(stage) => {
                        if let Some(s) = stage {
                            env.stage(blocker.id, s).await;
                        }
                        (TaskStatus::Open, stage)
                    }
                    End::Done => {
                        env.done(&finisher, blocker.id).await;
                        (TaskStatus::Done, None)
                    }
                    End::Cancelled => {
                        env.tasks.cancel(Caller::Human, blocker.id).await.unwrap();
                        (TaskStatus::Cancelled, None)
                    }
                };
                let expected = until.satisfied(status, stage);
                let listed = env.unsatisfied(dependent.id).await.is_empty();
                assert_eq!(listed, expected, "unsatisfied_blockers: {until} at {end:?}");
                let claimed = match env.tasks.claim(&claimer, dependent.id).await {
                    Ok(ClaimOutcome::Claimed(_)) => true,
                    Err(TaskError::Blocked { .. }) => false,
                    other => panic!("{until} at {end:?}: {other:?}"),
                };
                assert_eq!(claimed, expected, "claim gate: {until} at {end:?}");
            }
        }
    }
);

store_matrix!(
    the_default_is_released_only_across_projects_that_release,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let blocker = env.task(NIMBUS, "a").await;
        let same = env.task_until(NIMBUS, "same", &[blocker.id], None).await;
        assert_eq!(
            env.link_until(same.id, blocker.id).await,
            Some(DependUntil::Merged)
        );
        let other = env.task(IAC, "other").await;
        // A relate without `until` resolves it too, and says what it chose.
        env.clock.advance(Duration::seconds(1));
        let (_, chosen) = env
            .tasks
            .relate_with(
                Caller::Human,
                other.id,
                &[(blocker.id, LinkKind::BlockedBy)],
                &[],
                &[],
            )
            .await
            .unwrap();
        assert_eq!(chosen, [(blocker.id, DependUntil::Released)]);
        // `blocks` from the blocker's side: the dependent is the other task.
        let third = env.task(IAC, "third").await;
        env.clock.advance(Duration::seconds(1));
        let (_, chosen) = env
            .tasks
            .relate_with(
                Caller::Human,
                blocker.id,
                &[(third.id, LinkKind::Blocks)],
                &[],
                &[],
            )
            .await
            .unwrap();
        assert_eq!(chosen, [(third.id, DependUntil::Released)]);
        assert_eq!(
            env.link_until(third.id, blocker.id).await,
            Some(DependUntil::Released)
        );
        // `until` on a link that is not a dependency is refused, and writes nothing.
        let err = env
            .tasks
            .relate_with(
                Caller::Human,
                other.id,
                &[(third.id, LinkKind::Relates)],
                &[],
                &[(third.id, DependUntil::Done)],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, TaskError::UntilWithoutDependency), "{err:?}");
        assert_eq!(env.link_until(other.id, third.id).await, None);
    }
);

store_matrix!(
    a_changed_until_re_arms_the_gate,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let blocker = env.task(NIMBUS, "a").await;
        let dependent = env
            .task_until(IAC, "b", &[blocker.id], Some(DependUntil::Merged))
            .await;
        env.stage(blocker.id, DeliveryStage::Merged).await;
        assert_eq!(env.unblocked(dependent.id).await.len(), 1);

        // Re-adding it without `until` keeps the link as it is.
        env.clock.advance(Duration::seconds(1));
        let (_, chosen) = env
            .tasks
            .relate_with(
                Caller::Human,
                dependent.id,
                &[(blocker.id, LinkKind::BlockedBy)],
                &[],
                &[],
            )
            .await
            .unwrap();
        assert_eq!(chosen, [(blocker.id, DependUntil::Merged)]);
        assert!(env.unsatisfied(dependent.id).await.is_empty());

        // Asking for `released` gates it again, and records what it replaced.
        env.clock.advance(Duration::seconds(1));
        env.tasks
            .relate_with(
                Caller::Human,
                dependent.id,
                &[(blocker.id, LinkKind::BlockedBy)],
                &[],
                &[(blocker.id, DependUntil::Released)],
            )
            .await
            .unwrap();
        assert_eq!(env.unsatisfied(dependent.id).await, [blocker.id]);
        let related = env
            .store
            .task_events(dependent.id)
            .await
            .unwrap()
            .into_iter()
            .rfind(|e| e.kind == TaskEventKind::Related)
            .and_then(|e| e.payload)
            .unwrap();
        assert_eq!(related["added"][0]["until"], "released");
        assert_eq!(related["added"][0]["previous_until"], "merged");

        env.stage(blocker.id, DeliveryStage::Released).await;
        let events = env.unblocked(dependent.id).await;
        assert_eq!(events.len(), 2, "released again for the new gate");
        assert_eq!(events[1].0["reached"], "released");
    }
);

store_matrix!(an_omitted_until_keeps_the_stored_link, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    // Same project: the default would be `merged`.
    let blocker = env.task(NIMBUS, "a").await;
    let dependent = env
        .task_until(NIMBUS, "b", &[blocker.id], Some(DependUntil::Released))
        .await;
    let before = env.store.task_links(dependent.id).await.unwrap();

    // Re-adding it without `until` keeps `released` and writes nothing.
    env.clock.advance(Duration::seconds(1));
    let (_, held) = env
        .tasks
        .relate_with(
            Caller::Human,
            dependent.id,
            &[(blocker.id, LinkKind::BlockedBy)],
            &[],
            &[],
        )
        .await
        .unwrap();
    assert_eq!(held, [(blocker.id, DependUntil::Released)]);
    assert_eq!(env.store.task_links(dependent.id).await.unwrap(), before);
    env.stage(blocker.id, DeliveryStage::Merged).await;
    assert_eq!(env.unsatisfied(dependent.id).await, [blocker.id]);

    // An explicit value still overrides it.
    env.clock.advance(Duration::seconds(1));
    let (_, held) = env
        .tasks
        .relate_with(
            Caller::Human,
            dependent.id,
            &[(blocker.id, LinkKind::BlockedBy)],
            &[],
            &[(blocker.id, DependUntil::Merged)],
        )
        .await
        .unwrap();
    assert_eq!(held, [(blocker.id, DependUntil::Merged)]);
    assert_eq!(
        env.link_until(dependent.id, blocker.id).await,
        Some(DependUntil::Merged)
    );
    assert!(env.unsatisfied(dependent.id).await.is_empty());
});

store_matrix!(
    the_store_keeps_an_existing_link_over_a_stale_default,
    |store: Arc<dyn Store>| async move {
        let env = Env::new(store).await;
        let blocker = env.task(NIMBUS, "a").await;
        let dependent = env
            .task_until(NIMBUS, "b", &[blocker.id], Some(DependUntil::Released))
            .await;
        let fresh = env.task(NIMBUS, "c").await;
        // A caller's default (`merged`) applies only to the new link, never to the stored one.
        let add = [
            (blocker.id, LinkKind::BlockedBy),
            (fresh.id, LinkKind::BlockedBy),
        ];
        let defaults = [
            (blocker.id, DependUntil::Merged),
            (fresh.id, DependUntil::Deployed),
        ];
        env.clock.advance(Duration::seconds(1));
        let related = env
            .store
            .relate_tasks(&RelateRequest {
                task: dependent.id,
                add: &add,
                remove: &[],
                editor: None,
                token: None,
                max_links: 20,
                until: &[],
                default_until: &defaults,
                cancel: None,
                event: axle::domain::TaskEvent {
                    id: uuid::Uuid::now_v7(),
                    task_id: dependent.id,
                    at: env.now(),
                    actor: Actor::Human,
                    kind: TaskEventKind::Related,
                    note: None,
                    payload: None,
                },
            })
            .await
            .unwrap();
        let Related::Applied {
            added,
            previous_until,
            until,
            ..
        } = related
        else {
            panic!("{related:?}");
        };
        assert_eq!(added.len(), 1, "only the new link is written");
        assert_eq!(added[0].target_id, fresh.id);
        assert!(previous_until.is_empty());
        assert_eq!(
            until,
            [
                (blocker.id, DependUntil::Released),
                (fresh.id, DependUntil::Deployed)
            ]
        );
        assert_eq!(
            env.link_until(dependent.id, blocker.id).await,
            Some(DependUntil::Released)
        );
    }
);

store_matrix!(
    a_concurrent_until_change_survives_an_omitted_re_add,
    |store: Arc<dyn Store>| async move {
        let paused = PausingStore::new(store);
        let env = Env::new(paused.clone()).await;
        let blocker = env.task(NIMBUS, "a").await;
        let dependent = env
            .task_until(NIMBUS, "b", &[blocker.id], Some(DependUntil::Merged))
            .await;

        // A re-adds the link without `until` and is held after its reads, before the store
        // write; B asks for `released` meanwhile; then A's write lands.
        let mut hold = paused.pause_at("relate_tasks");
        let add = [(blocker.id, LinkKind::BlockedBy)];
        let a = env
            .tasks
            .relate_with(Caller::Human, dependent.id, &add, &[], &[]);
        let b = async {
            hold.reached().await;
            env.clock.advance(Duration::seconds(1));
            env.tasks
                .relate_with(
                    Caller::Human,
                    dependent.id,
                    &add,
                    &[],
                    &[(blocker.id, DependUntil::Released)],
                )
                .await
                .unwrap();
            hold.resume();
        };
        let (a, ()) = tokio::join!(a, b);
        let (_, held) = a.unwrap();
        assert_eq!(held, [(blocker.id, DependUntil::Released)]);
        assert_eq!(
            env.link_until(dependent.id, blocker.id).await,
            Some(DependUntil::Released)
        );
        env.stage(blocker.id, DeliveryStage::Merged).await;
        assert_eq!(
            env.unsatisfied(dependent.id).await,
            [blocker.id],
            "not claimable before the release"
        );
    }
);

store_matrix!(a_wait_on_a_task_waits_for_its_until, |store: Arc<
    dyn Store,
>| async move {
    let env = Env::new(store).await;
    let owner = env.session(IAC).await;
    let blocker = env.task(NIMBUS, "a").await;
    let waiter = env.task(IAC, "b").await;
    assert!(matches!(
        env.tasks.claim(&owner, waiter.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    // Default across projects that release: `released`.
    let t = env
        .wait_on(&owner, waiter.id, blocker.id, None)
        .await
        .unwrap();
    assert_eq!(t.block.unwrap().until, Some(DependUntil::Released));

    env.stage(blocker.id, DeliveryStage::Merged).await;
    let t = env.store.get_task(waiter.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Blocked, "not at merged");

    env.stage(blocker.id, DeliveryStage::Released).await;
    let t = env.store.get_task(waiter.id).await.unwrap().unwrap();
    assert_eq!(t.status, TaskStatus::Claimed, "unblocked at released");
    let events = env.unblocked(waiter.id).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0["until"], "released");
    assert_eq!(events[0].0["version"], "v3.32.0");
    assert!(
        events[0].1.contains("is released as `v3.32.0`"),
        "{}",
        events[0].1
    );

    // A target already at the stage is refused; a later stage is still allowed.
    let again = env.task(IAC, "c").await;
    assert!(matches!(
        env.tasks.claim(&owner, again.id).await.unwrap(),
        ClaimOutcome::Claimed(_)
    ));
    let err = env
        .wait_on(&owner, again.id, blocker.id, Some(DependUntil::Released))
        .await
        .unwrap_err();
    assert!(
        matches!(err, TaskError::WaitAlreadySatisfied(t, DependUntil::Released) if t == blocker.id),
        "{err:?}"
    );
    let t = env
        .wait_on(&owner, again.id, blocker.id, Some(DependUntil::Deployed))
        .await
        .unwrap();
    assert_eq!(t.block.unwrap().until, Some(DependUntil::Deployed));
    // `until` without a task to wait on is refused.
    let err = env
        .tasks
        .block_with(
            &owner,
            again.id,
            BlockInput {
                ask: None,
                options: None,
                reason: Some("x".into()),
                waiting_on: Some(WaitingOn::Human),
                until: Some(DependUntil::Done),
                ..BlockInput::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, TaskError::UntilWithoutDependency), "{err:?}");
});

#[test]
fn reached_detail_caps_and_cleans_signal_text() {
    let long = "v".repeat(200);
    let detail = serde_json::json!({
        "version": format!("1.0`\n{long}"),
        "url": format!("https://example.com/{}", "a".repeat(500)),
    });
    let d = ReachedDetail::new(
        Some(DeliveryStage::Released),
        Some(&detail),
        "github.com/acme/nimbus".into(),
    );
    let version = d.version.unwrap();
    assert_eq!(version.chars().count(), 64);
    assert!(!version.contains('`') && !version.contains('\n'));
    assert_eq!(d.url.unwrap().chars().count(), 300);
    // A URL that is not http(s) is dropped.
    let odd = serde_json::json!({ "version": "v1", "url": "javascript:alert(1)" });
    let d = ReachedDetail::new(Some(DeliveryStage::Released), Some(&odd), String::new());
    assert_eq!(d.url, None);
}
